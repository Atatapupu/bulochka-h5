use crate::dto::{
    build_query_filter, resolve_subject_global, strip_nul, strip_windows_unc_prefix_str, FilterSpec,
    SubjectSpec,
};
use crate::error::{ApiError, ApiResult};
use crate::handlers_players::{consolidate_h2n_alias_entries, get_or_scan_h2n_catalog};
use crate::state::{sanitize_imported_popup, AppState, CachedPopup, CachedPopupListMeta, CancelOnDrop};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use pd_h2n::{
    apply_stat_to_popup, default_metric_for_stat, evaluate_derived_cell, export_popup_xlsx_bytes,
    h2n_expr_stat_id, h2n_filter_stat_id, import_hud_from_config, import_popup_from_config,
    import_popupstudio_project, load_popupstudio_project, new_empty_custom_popup,
    normalize_and_validate_custom_popup, popup_eval_context_from_results, starter_stat,
    starter_text, HandStage, ImportedCell, ImportedCellKind, ImportedPage, ImportedPageLayout,
    ImportedPopup, MetricKind, Popup, PopupEvalContext, ResolvedCellStyle, ResolvedColorBand,
    StatEvalValue, StatPageItemContent, TextCellKind,
};
use pd_stats::{StatDef, StatEngine, StatRegistry, StatResult};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

// ============================================================================
// H2N3 Config Scanner (`GET/POST /api/h2n/scan`)
// ============================================================================

#[derive(Deserialize, Default)]
pub struct H2nScanRequest {
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Serialize)]
pub struct H2nScanStatsDto {
    pub total_files_seen: usize,
    pub popup_profiles: usize,
    pub hud_profiles: usize,
    pub filter_files: usize,
    pub unique_filters: usize,
    pub expression_files: usize,
    pub unique_expressions: usize,
    pub aliases: usize,
    pub failures: usize,
}

#[derive(Serialize)]
pub struct H2nProfileEntryDto {
    pub id: i32,
    pub name: String,
    pub is_hud: bool,
    pub was_encrypted: bool,
    pub page_count: usize,
    pub pack_name: Option<String>,
}

#[derive(Serialize)]
pub struct H2nAliasSummaryDto {
    pub id: i32,
    pub name: String,
    pub player_count: usize,
}

#[derive(Serialize)]
pub struct H2nSizingPresetDto {
    pub id_short: i32,
    pub description: String,
    pub hand_stage: &'static str,
    pub to_pot: bool,
    pub in_bb: bool,
    pub to_prev_action: bool,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

#[derive(Serialize)]
pub struct H2nScanResponse {
    pub config_path: String,
    pub scan_ms: f64,
    pub stats: H2nScanStatsDto,
    pub popups: Vec<H2nProfileEntryDto>,
    pub huds: Vec<H2nProfileEntryDto>,
    pub aliases: Vec<H2nAliasSummaryDto>,
    pub sizing_presets: Vec<H2nSizingPresetDto>,
}

fn count_popup_tables(popup: &Popup) -> usize {
    let mut n = 0usize;
    for page in &popup.stat_pages {
        let mut has_table = false;
        let mut nested_count = 0usize;
        for item in &page.items {
            match &item.content {
                StatPageItemContent::StatsTable(_) => {
                    has_table = true;
                }
                StatPageItemContent::NestedPopup(nested) => {
                    nested_count += count_popup_tables(nested);
                }
                _ => {}
            }
        }
        if has_table {
            n += 1;
        }
        n += nested_count;
    }
    n.max(1)
}

async fn run_h2n_scan(state: Arc<AppState>, path_opt: Option<String>) -> ApiResult<Json<H2nScanResponse>> {
    let cfg_path = path_opt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.effective_h2n_config_dir());

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<H2nScanResponse> {
        let t0 = Instant::now();
        let catalog = get_or_scan_h2n_catalog(&state, &cfg_path)?;
        let scan_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let popups: Vec<H2nProfileEntryDto> = catalog
            .popups
            .iter()
            .map(|e| H2nProfileEntryDto {
                id: e.profile.header.id,
                name: strip_nul(&e.profile.header.name),
                is_hud: false,
                was_encrypted: e.profile.was_encrypted,
                page_count: count_popup_tables(&e.profile.popup),
                pack_name: e.profile.header.pack_name.as_deref().map(strip_nul),
            })
            .collect();

        let huds: Vec<H2nProfileEntryDto> = catalog
            .huds
            .iter()
            .map(|e| H2nProfileEntryDto {
                id: e.profile.header.id,
                name: strip_nul(&e.profile.header.name),
                is_hud: true,
                was_encrypted: e.profile.was_encrypted,
                page_count: count_popup_tables(&e.profile.popup),
                pack_name: e.profile.header.pack_name.as_deref().map(strip_nul),
            })
            .collect();

        let consolidated_aliases = consolidate_h2n_alias_entries(&catalog.alias_entries);
        let aliases: Vec<H2nAliasSummaryDto> = consolidated_aliases
            .into_iter()
            .map(|a| H2nAliasSummaryDto {
                id: a.id,
                name: a.name,
                player_count: a.players.len(),
            })
            .collect();

        let sizing_presets: Vec<H2nSizingPresetDto> = catalog
            .bet_sizing
            .as_ref()
            .map(|bs| {
                bs.options
                    .iter()
                    .map(|o| H2nSizingPresetDto {
                        id_short: o.id_short,
                        description: strip_nul(&o.description),
                        hand_stage: match o.hand_stage {
                            HandStage::Preflop => "preflop",
                            HandStage::Postflop => "postflop",
                        },
                        to_pot: o.to_pot,
                        in_bb: o.in_bb,
                        to_prev_action: o.to_prev_action,
                        min: o.amount_range.left,
                        max: o.amount_range.right,
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(H2nScanResponse {
            config_path: strip_windows_unc_prefix_str(&catalog.root_dir.display().to_string()),
            scan_ms,
            stats: H2nScanStatsDto {
                total_files_seen: catalog.stats.total_files_seen,
                popup_profiles: catalog.stats.popup_profiles,
                hud_profiles: catalog.stats.hud_profiles,
                filter_files: catalog.stats.filter_files,
                unique_filters: catalog.filter_index.len(),
                expression_files: catalog.stats.expression_files,
                unique_expressions: catalog.expression_index.len(),
                aliases: catalog.stats.aliases,
                failures: catalog.stats.failures,
            },
            popups,
            huds,
            aliases,
            sizing_presets,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn h2n_scan_get(
    State(state): State<Arc<AppState>>,
    Query(q): Query<H2nScanRequest>,
) -> ApiResult<Json<H2nScanResponse>> {
    run_h2n_scan(state, q.path).await
}

pub async fn h2n_scan_post(
    State(state): State<Arc<AppState>>,
    body: Option<Json<H2nScanRequest>>,
) -> ApiResult<Json<H2nScanResponse>> {
    let path = body.and_then(|Json(r)| r.path);
    run_h2n_scan(state, path).await
}

// ============================================================================
// H2N3 & PopupStudio Importer (`POST /api/h2n/import`)
// ============================================================================

#[derive(Deserialize)]
pub struct H2nImportRequest {
    #[serde(default)]
    pub config_path: Option<String>,
    #[serde(default)]
    pub names: Vec<String>,
    #[serde(default)]
    pub include_huds: bool,
    #[serde(default)]
    pub popupstudio_project_path: Option<String>,
    #[serde(default)]
    pub popup_conflict_policy: crate::handlers_db::PopupConflictPolicy,
}

#[derive(Serialize)]
pub struct ImportedPopupReceiptDto {
    pub popup_id: i64,
    pub name: String,
    pub source: String,
    pub action: &'static str,
    pub page_count: usize,
    pub cell_count: usize,
    pub filters_resolved: usize,
    pub expressions_resolved: usize,
    pub missing_filters: usize,
    pub was_encrypted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compilation_report: Option<pd_h2n::CompilationReport>,
}

#[derive(Serialize)]
pub struct H2nImportResponse {
    pub imported: Vec<ImportedPopupReceiptDto>,
    pub skipped: Vec<String>,
    pub errors: Vec<String>,
}

pub async fn h2n_import(
    State(state): State<Arc<AppState>>,
    Json(req): Json<H2nImportRequest>,
) -> ApiResult<Json<H2nImportResponse>> {
    let state_cl = state.clone();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<H2nImportResponse> {
        let mut imported_popups: Vec<(String, ImportedPopup)> = Vec::new();
        let mut errors: Vec<String> = Vec::new();

        // Optional PopupStudio project.json import
        if let Some(ref ps_path_str) = req.popupstudio_project_path {
            let trimmed = ps_path_str.trim();
            if !trimmed.is_empty() {
                let ps_path = PathBuf::from(trimmed);
                match load_popupstudio_project(&ps_path) {
                    Ok(proj) => {
                        let p = import_popupstudio_project(&proj);
                        imported_popups.push(("popupstudio".to_string(), p));
                    }
                    Err(e) => errors.push(format!("PopupStudio import '{}': {e}", trimmed)),
                }
            }
        }

        // H2N3 Config import
        if !req.names.is_empty() || req.popupstudio_project_path.is_none() {
            let cfg_path = req
                .config_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| state_cl.effective_h2n_config_dir());

            let catalog = get_or_scan_h2n_catalog(&state_cl, &cfg_path)?;
            let target_names: Vec<String> = if req.names.is_empty() {
                let mut all: Vec<String> = catalog
                    .popups
                    .iter()
                    .map(|p| p.profile.header.name.clone())
                    .collect();
                if req.include_huds {
                    all.extend(catalog.huds.iter().map(|h| h.profile.header.name.clone()));
                }
                all
            } else {
                req.names
            };

            for name in target_names {
                let res = if req.include_huds && catalog.find_popup(&name).is_none() {
                    import_hud_from_config(&catalog, &name)
                } else {
                    import_popup_from_config(&catalog, &name)
                };
                match res {
                    Ok(p) => imported_popups.push(("h2n3".to_string(), p)),
                    Err(e) => errors.push(format!("{name}: {e}")),
                }
            }
        }

        let mut cfg = state_cl
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        let mut receipts = Vec::with_capacity(imported_popups.len());
        let mut skipped = Vec::new();

        for (source, mut popup) in imported_popups {
            sanitize_imported_popup(&mut popup);
            let page_count = popup.pages.len();
            let cell_count: usize = popup.pages.iter().map(|p| p.cells.len()).sum();
            let filters_resolved = popup.filters.len();
            let expressions_resolved = popup.expressions.len();
            let missing_filters = popup.missing_filter_ids.len();
            let was_encrypted = popup.was_encrypted;
            let compilation_report =
                if !popup.filters.is_empty() || !popup.expressions.is_empty() {
                    Some(pd_h2n::compile_h2n_popup(&popup).report)
                } else {
                    None
                };
            let theme_json = popup
                .pages
                .iter()
                .find_map(|p| p.theme.as_ref())
                .and_then(|t| serde_json::to_string(t).ok())
                .unwrap_or_else(|| "{}".to_string());
            let base_name = popup.name.clone();
            match crate::handlers_db::save_imported_popup_with_policy(
                &mut cfg,
                &base_name,
                &source,
                &mut popup,
                &theme_json,
                req.popup_conflict_policy,
            )? {
                crate::handlers_db::PopupImportOutcome::Created(rec) => {
                    receipts.push(ImportedPopupReceiptDto {
                        popup_id: rec.popup_id,
                        name: strip_nul(&rec.name),
                        source: rec.source,
                        action: "created",
                        page_count,
                        cell_count,
                        filters_resolved,
                        expressions_resolved,
                        missing_filters,
                        was_encrypted,
                        compilation_report: compilation_report.clone(),
                    });
                }
                crate::handlers_db::PopupImportOutcome::Updated(rec) => {
                    receipts.push(ImportedPopupReceiptDto {
                        popup_id: rec.popup_id,
                        name: strip_nul(&rec.name),
                        source: rec.source,
                        action: "updated",
                        page_count,
                        cell_count,
                        filters_resolved,
                        expressions_resolved,
                        missing_filters,
                        was_encrypted,
                        compilation_report: compilation_report.clone(),
                    });
                }
                crate::handlers_db::PopupImportOutcome::Renamed(rec) => {
                    receipts.push(ImportedPopupReceiptDto {
                        popup_id: rec.popup_id,
                        name: strip_nul(&rec.name),
                        source: rec.source,
                        action: "renamed",
                        page_count,
                        cell_count,
                        filters_resolved,
                        expressions_resolved,
                        missing_filters,
                        was_encrypted,
                        compilation_report,
                    });
                }
                crate::handlers_db::PopupImportOutcome::Skipped(name) => {
                    skipped.push(name);
                }
            }
        }
        drop(cfg);
        if !receipts.is_empty() {
            state_cl.invalidate_popup_caches();
        }

        Ok(H2nImportResponse {
            imported: receipts,
            skipped,
            errors,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// Popups List, Detail & Delete (`GET /api/popups`, `GET/DELETE /api/popups/{id}`)
// ============================================================================

#[derive(Serialize)]
pub struct PopupListItemDto {
    pub popup_id: i64,
    pub name: String,
    pub source: String,
    pub page_count: usize,
    pub is_hud: bool,
    pub was_encrypted: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Serialize)]
pub struct ListPopupsResponse {
    pub popups: Vec<PopupListItemDto>,
}

pub async fn list_popups(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<ListPopupsResponse>> {
    let state_cl = state.clone();

    let popups = tokio::task::spawn_blocking(move || -> ApiResult<Vec<PopupListItemDto>> {
        state_cl.sync_external_config_changes();
        // Popups live in global `config.sqlite`; legacy DB migration runs once in `open_or_create_db`.
        let summaries = {
            let cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.list_popup_summaries()?
        };

        let mut out = Vec::with_capacity(summaries.len());
        for sum in summaries {
            let key = (sum.popup_id, sum.updated_at);
            if let Ok(mcache) = state_cl.popup_meta_cache.lock() {
                if let Some(meta) = mcache.get(&key) {
                    out.push(PopupListItemDto {
                        popup_id: meta.popup_id,
                        name: meta.name.clone(),
                        source: meta.source.clone(),
                        page_count: meta.page_count,
                        is_hud: meta.is_hud,
                        was_encrypted: meta.was_encrypted,
                        created_at: meta.created_at,
                        updated_at: meta.updated_at,
                    });
                    continue;
                }
            }

            let rec_opt = {
                let mut cfg = state_cl
                    .global_config
                    .lock()
                    .map_err(|_| ApiError::internal("global config lock poisoned"))?;
                match cfg.get_popup(sum.popup_id)? {
                    Some(rec) => Some(maybe_upgrade_legacy_starter_popup_record(&mut cfg, rec)?),
                    None => None,
                }
            };
            let Some((rec, upgraded)) = rec_opt else {
                continue;
            };
            if upgraded {
                state_cl.invalidate_popup_caches();
            }

            #[derive(Deserialize)]
            struct MiniPopup {
                #[serde(default)]
                is_hud: bool,
                #[serde(default)]
                was_encrypted: bool,
                #[serde(default)]
                pages: Vec<serde_json::Value>,
            }
            let mini: MiniPopup = serde_json::from_str(&rec.layout_json).unwrap_or(MiniPopup {
                is_hud: false,
                was_encrypted: false,
                pages: vec![],
            });
            let clean_name = strip_nul(&rec.name);
            let cache_key = (rec.popup_id, rec.updated_at);
            let meta = CachedPopupListMeta {
                popup_id: rec.popup_id,
                name: clean_name.clone(),
                source: rec.source.clone(),
                page_count: mini.pages.len(),
                is_hud: mini.is_hud,
                was_encrypted: mini.was_encrypted,
                created_at: rec.created_at,
                updated_at: rec.updated_at,
            };
            state_cl.cache_popup_meta(cache_key, meta);
            out.push(PopupListItemDto {
                popup_id: rec.popup_id,
                name: clean_name,
                source: rec.source,
                page_count: mini.pages.len(),
                is_hud: mini.is_hud,
                was_encrypted: mini.was_encrypted,
                created_at: rec.created_at,
                updated_at: rec.updated_at,
            });
        }
        Ok(out)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(ListPopupsResponse { popups }))
}

#[derive(Serialize)]
pub struct DeletePopupResponse {
    pub deleted: bool,
    pub popup_id: i64,
}

pub async fn delete_popup(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_id): AxumPath<i64>,
) -> ApiResult<Json<DeletePopupResponse>> {
    let state_cl = state.clone();
    let deleted = tokio::task::spawn_blocking(move || -> ApiResult<bool> {
        let mut cfg = state_cl
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        let d = cfg.delete_popup(popup_id)?;
        drop(cfg);
        if d {
            state_cl.invalidate_popup_caches();
        }
        Ok(d)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(DeletePopupResponse { deleted, popup_id }))
}

// ============================================================================
// Opt-in Starter Demo Popup (`POST /api/popups/starter`)
// Built strictly from the 48 canonical built-in stats — NEVER auto-seeded!
// ============================================================================

fn is_legacy_unedited_starter_popup(popup: &ImportedPopup) -> bool {
    if popup.source_format != "starter_oss" {
        return false;
    }
    if popup.pages.len() == 2 {
        let p0 = &popup.pages[0];
        let p1 = &popup.pages[1];
        if p0.id == "starter_preflop" && p1.id == "starter_postflop" {
            if p0.cells.len() == 59 && p1.cells.len() == 46 {
                return true;
            }
            if p0.cells.len() == 63 && p1.cells.len() == 48 {
                // Auto-upgrade unmodified Starter Demo once if it still uses legacy `RFI_UTG` / `RFI_UTG+1` / `RFI_UTG+2`
                // OR old `BB_PER_100` naming (`UTG` instead of `EP1`).
                return p0.cells.iter().any(|c| {
                    matches!(
                        c.content,
                        ImportedCellKind::BoundStat { ref stat_key, .. }
                            if matches!(stat_key.as_str(), "RFI_UTG" | "RFI_UTG+1" | "RFI_UTG+2")
                    )
                });
            }
        }
        return false;
    }
    if popup.pages.len() == 1 {
        let p0 = &popup.pages[0];
        return p0.id == "starter_overview" && p0.cells.len() == 36;
    }
    false
}

pub(crate) fn maybe_upgrade_legacy_starter_popup_record(
    cfg: &mut pd_storage::GlobalConfigStore,
    rec: pd_storage::PopupRecord,
) -> ApiResult<(pd_storage::PopupRecord, bool)> {
    if rec.source != "starter" {
        return Ok((rec, false));
    }
    let Ok(parsed) = serde_json::from_str::<ImportedPopup>(&rec.layout_json) else {
        return Ok((rec, false));
    };
    if !is_legacy_unedited_starter_popup(&parsed) {
        return Ok((rec, false));
    }
    let upgraded_popup = build_open_source_starter_popup();
    let layout_json = serde_json::to_string(&upgraded_popup)?;
    let updated = cfg
        .update_popup_by_id(
            rec.popup_id,
            &upgraded_popup.name,
            "starter",
            &layout_json,
            &rec.theme_json,
        )?
        .unwrap_or(rec);
    Ok((updated, true))
}

pub(crate) fn build_open_source_starter_popup() -> ImportedPopup {
    // Clean 2-page Starter Demo built strictly from all 48 CORE_BUILTIN_STAT_IDS.
    let mut p1_cells = vec![
        starter_text(0, 0, 2, "Summary", true),
        starter_text(0, 3, 2, "RFI by Position", true),
        starter_text(0, 6, 2, "Preflop Spots", true),
        starter_text(0, 9, 2, "Blind Defense", true),
    ];

    let summary_rows = [
        ("Hands", "HANDS", Some("count")),
        ("VPIP", "VPIP", None),
        ("PFR", "PFR", None),
        ("bb/100", "BB_PER_100", Some("bb_per_100")),
        ("EV bb/100", "EV_BB_PER_100", Some("ev_bb_per_100")),
        ("WWSF", "WWSF", None),
        ("WTSD", "WTSD", None),
        ("W$SD", "WSD", None),
        ("AFq", "AFQ", None),
    ];
    for (idx, (lbl, sid, metric)) in summary_rows.iter().enumerate() {
        let r = (idx + 1) as u32;
        p1_cells.push(starter_text(r, 0, 1, lbl, false));
        p1_cells.push(starter_stat(r, 1, sid, *metric));
    }

    let rfi_rows = [
        ("RFI Total", "RFI"),
        ("EP (10m)", "RFI_EP_10M"),
        ("EP1 (9m)", "RFI_EP1"),
        ("EP2 (8m)", "RFI_EP2"),
        ("MP (7m)", "RFI_MP"),
        ("LJ (6m)", "RFI_LJ"),
        ("HJ", "RFI_HJ"),
        ("CO", "RFI_CO"),
        ("BTN", "RFI_BTN"),
        ("SB", "RFI_SB"),
        ("HU (2m)", "RFI_HU"),
    ];
    for (idx, (lbl, sid)) in rfi_rows.iter().enumerate() {
        let r = (idx + 1) as u32;
        p1_cells.push(starter_text(r, 3, 1, lbl, false));
        p1_cells.push(starter_stat(r, 4, sid, None));
    }

    let preflop_spots = [
        ("Limp", "LIMP"),
        ("Iso Raise", "ISO_RAISE"),
        ("Cold Call", "COLD_CALL"),
        ("3-Bet", "THREEBET"),
        ("Squeeze", "SQUEEZE"),
        ("Fold to 3B", "FOLD_TO_3BET"),
        ("Call 3-Bet", "CALL_3BET"),
        ("4-Bet", "FOURBET"),
    ];
    for (idx, (lbl, sid)) in preflop_spots.iter().enumerate() {
        let r = (idx + 1) as u32;
        p1_cells.push(starter_text(r, 6, 1, lbl, false));
        p1_cells.push(starter_stat(r, 7, sid, None));
    }

    let blind_defense = [
        ("BB Fold vs Open", "BB_FOLD_VS_OPEN"),
        ("BB Call vs Open", "BB_CALL_VS_OPEN"),
        ("BB 3B vs Open", "BB_3BET_VS_OPEN"),
        ("SB Fold vs Open", "SB_FOLD_VS_OPEN"),
        ("SB Call vs Open", "SB_CALL_VS_OPEN"),
        ("SB 3B vs Open", "SB_3BET_VS_OPEN"),
    ];
    for (idx, (lbl, sid)) in blind_defense.iter().enumerate() {
        let r = (idx + 1) as u32;
        p1_cells.push(starter_text(r, 9, 1, lbl, false));
        p1_cells.push(starter_stat(r, 10, sid, None));
    }

    let mut p2_cells = vec![
        starter_text(0, 0, 2, "Aggressor", true),
        starter_text(0, 3, 2, "vs C-Bet", true),
        starter_text(0, 6, 2, "Lead / Probe / Float / XR", true),
    ];

    let aggr_rows = [
        ("CBet Flop", "CBET_FLOP"),
        ("CBet Turn", "CBET_TURN"),
        ("CBet River", "CBET_RIVER"),
        ("Delayed CBet Turn", "DELAYED_CBET_TURN"),
    ];
    for (idx, (lbl, sid)) in aggr_rows.iter().enumerate() {
        let r = (idx + 1) as u32;
        p2_cells.push(starter_text(r, 0, 1, lbl, false));
        p2_cells.push(starter_stat(r, 1, sid, None));
    }

    let vs_cbet_rows = [
        ("Fold vs CBet F", "FOLD_TO_CBET_FLOP"),
        ("Call vs CBet F", "CALL_CBET_FLOP"),
        ("Raise vs CBet F", "RAISE_CBET_FLOP"),
        ("Fold vs CBet T", "FOLD_TO_CBET_TURN"),
        ("Fold vs CBet R", "FOLD_TO_CBET_RIVER"),
    ];
    for (idx, (lbl, sid)) in vs_cbet_rows.iter().enumerate() {
        let r = (idx + 1) as u32;
        p2_cells.push(starter_text(r, 3, 1, lbl, false));
        p2_cells.push(starter_stat(r, 4, sid, None));
    }

    let line_rows = [
        ("Donk Flop", "DONK_FLOP"),
        ("Probe Turn", "PROBE_TURN"),
        ("Probe River", "PROBE_RIVER"),
        ("Float Turn", "FLOAT_TURN"),
        ("Float River", "FLOAT_RIVER"),
        ("Check-Raise Flop", "CHECK_RAISE_FLOP"),
    ];
    for (idx, (lbl, sid)) in line_rows.iter().enumerate() {
        let r = (idx + 1) as u32;
        p2_cells.push(starter_text(r, 6, 1, lbl, false));
        p2_cells.push(starter_stat(r, 7, sid, None));
    }

    ImportedPopup {
        source_format: "starter_oss".to_string(),
        id: "starter-nlh".to_string(),
        source_id: None,
        name: "Starter Demo (NLH)".to_string(),
        description: Some(
            "Clean 2-page starter popup built from all 48 canonical core stats (Overview & Preflop + Postflop Lines). Import H2N3 Config, install a popup from the Community Catalog, or build custom stats in StatBuilder."
                .to_string(),
        ),
        is_hud: false,
        was_encrypted: false,
        layout_version: pd_h2n::CURRENT_POPUP_LAYOUT_VERSION,
        tabs_placement: pd_h2n::PopupTabsPlacement::TopLeft,
        group_tabs_placement: BTreeMap::new(),
        tab_dividers_before: Vec::new(),
        pages: vec![
            ImportedPage {
                id: "starter_preflop".to_string(),
                title: "Overview & Preflop".to_string(),
                path: "Overview & Preflop".to_string(),
                tab_id: 1,
                rows: 12,
                cols: 11,
                background: None,
                theme: None,
                layout: None,
                panels: Vec::new(),
                cells: p1_cells,
            },
            ImportedPage {
                id: "starter_postflop".to_string(),
                title: "Postflop Lines".to_string(),
                path: "Postflop Lines".to_string(),
                tab_id: 2,
                rows: 7,
                cols: 8,
                background: None,
                theme: None,
                layout: None,
                panels: Vec::new(),
                cells: p2_cells,
            },
        ],
        filters: BTreeMap::new(),
        expressions: BTreeMap::new(),
        sub_popups: BTreeMap::new(),
        missing_filter_ids: Vec::new(),
        missing_expression_ids: Vec::new(),
        missing_template_ids: Vec::new(),
    }
}

pub(crate) fn build_starter_spin_popup() -> ImportedPopup {
    let mut p1_cells = vec![
        starter_text(0, 0, 2, "Summary", true),
        starter_text(0, 3, 2, "Spin Open / Limp", true),
        starter_text(0, 6, 2, "3-Bet / Iso", true),
        starter_text(0, 9, 2, "Blind Defense (3m)", true),
    ];

    let summary_rows = [
        ("Hands", "HANDS", Some("count")),
        ("VPIP", "VPIP", None),
        ("PFR", "PFR", None),
        ("bb/100", "BB_PER_100", Some("bb_per_100")),
        ("EV bb/100", "EV_BB_PER_100", Some("ev_bb_per_100")),
        ("WWSF", "WWSF", None),
        ("WTSD", "WTSD", None),
        ("W$SD", "WSD", None),
        ("AFq", "AFQ", None),
    ];
    for (idx, (lbl, sid, metric)) in summary_rows.iter().enumerate() {
        let r = (idx + 1) as u32;
        p1_cells.push(starter_text(r, 0, 1, lbl, false));
        p1_cells.push(starter_stat(r, 1, sid, *metric));
    }

    let spin_preflop_rows = [
        ("RFI Total", "RFI"),
        ("RFI BTN (3m)", "RFI_BTN"),
        ("RFI SB (3m)", "RFI_SB"),
        ("RFI HU (2m)", "RFI_HU"),
        ("Open Shove", "OPEN_SHOVE"),
        ("Limp", "LIMP"),
        ("Limp-Fold", "LIMP_FOLD"),
        ("Limp-Call", "LIMP_CALL"),
        ("Limp-Raise", "LIMP_RAISE"),
    ];
    for (idx, (lbl, sid)) in spin_preflop_rows.iter().enumerate() {
        let r = (idx + 1) as u32;
        p1_cells.push(starter_text(r, 3, 1, lbl, false));
        p1_cells.push(starter_stat(r, 4, sid, None));
    }

    let spots_rows = [
        ("Iso Raise", "ISO_RAISE"),
        ("Cold Call", "COLD_CALL"),
        ("3-Bet", "THREEBET"),
        ("Squeeze", "SQUEEZE"),
        ("Fold to 3B", "FOLD_TO_3BET"),
        ("Call 3-Bet", "CALL_3BET"),
        ("4-Bet", "FOURBET"),
    ];
    for (idx, (lbl, sid)) in spots_rows.iter().enumerate() {
        let r = (idx + 1) as u32;
        p1_cells.push(starter_text(r, 6, 1, lbl, false));
        p1_cells.push(starter_stat(r, 7, sid, None));
    }

    let blind_defense = [
        ("BB Fold vs Open", "BB_FOLD_VS_OPEN"),
        ("BB Call vs Open", "BB_CALL_VS_OPEN"),
        ("BB 3B vs Open", "BB_3BET_VS_OPEN"),
        ("SB Fold vs Open", "SB_FOLD_VS_OPEN"),
        ("SB Call vs Open", "SB_CALL_VS_OPEN"),
        ("SB 3B vs Open", "SB_3BET_VS_OPEN"),
    ];
    for (idx, (lbl, sid)) in blind_defense.iter().enumerate() {
        let r = (idx + 1) as u32;
        p1_cells.push(starter_text(r, 9, 1, lbl, false));
        p1_cells.push(starter_stat(r, 10, sid, None));
    }

    let mut p2_cells = vec![
        starter_text(0, 0, 2, "Aggressor", true),
        starter_text(0, 3, 2, "vs C-Bet", true),
        starter_text(0, 6, 2, "Lead / Probe / Float / XR", true),
    ];

    let aggr_rows = [
        ("CBet Flop", "CBET_FLOP"),
        ("CBet Turn", "CBET_TURN"),
        ("CBet River", "CBET_RIVER"),
        ("Delayed CBet Turn", "DELAYED_CBET_TURN"),
    ];
    for (idx, (lbl, sid)) in aggr_rows.iter().enumerate() {
        let r = (idx + 1) as u32;
        p2_cells.push(starter_text(r, 0, 1, lbl, false));
        p2_cells.push(starter_stat(r, 1, sid, None));
    }

    let vs_cbet_rows = [
        ("Fold vs CBet F", "FOLD_TO_CBET_FLOP"),
        ("Call vs CBet F", "CALL_CBET_FLOP"),
        ("Raise vs CBet F", "RAISE_CBET_FLOP"),
        ("Fold vs CBet T", "FOLD_TO_CBET_TURN"),
        ("Fold vs CBet R", "FOLD_TO_CBET_RIVER"),
    ];
    for (idx, (lbl, sid)) in vs_cbet_rows.iter().enumerate() {
        let r = (idx + 1) as u32;
        p2_cells.push(starter_text(r, 3, 1, lbl, false));
        p2_cells.push(starter_stat(r, 4, sid, None));
    }

    let line_rows = [
        ("Donk Flop", "DONK_FLOP"),
        ("Probe Turn", "PROBE_TURN"),
        ("Probe River", "PROBE_RIVER"),
        ("Float Turn", "FLOAT_TURN"),
        ("Float River", "FLOAT_RIVER"),
        ("Check-Raise Flop", "CHECK_RAISE_FLOP"),
    ];
    for (idx, (lbl, sid)) in line_rows.iter().enumerate() {
        let r = (idx + 1) as u32;
        p2_cells.push(starter_text(r, 6, 1, lbl, false));
        p2_cells.push(starter_stat(r, 7, sid, None));
    }

    ImportedPopup {
        source_format: "starter_oss".to_string(),
        id: "starter-spin".to_string(),
        source_id: None,
        name: "Starter Spin (3-max & HU)".to_string(),
        description: Some(
            "Clean 2-page starter popup tailored for 3-max & HU Spin/BLAST (Open Shove, Limp-Fold/Call/Raise, 3-max vs HU RFI, Postflop Lines)."
                .to_string(),
        ),
        is_hud: false,
        was_encrypted: false,
        layout_version: pd_h2n::CURRENT_POPUP_LAYOUT_VERSION,
        tabs_placement: pd_h2n::PopupTabsPlacement::TopLeft,
        group_tabs_placement: BTreeMap::new(),
        tab_dividers_before: Vec::new(),
        pages: vec![
            ImportedPage {
                id: "starter_spin_preflop".to_string(),
                title: "Preflop (3-max & HU)".to_string(),
                path: "Preflop (3-max & HU)".to_string(),
                tab_id: 1,
                rows: 10,
                cols: 11,
                background: None,
                theme: None,
                layout: None,
                panels: Vec::new(),
                cells: p1_cells,
            },
            ImportedPage {
                id: "starter_spin_postflop".to_string(),
                title: "Postflop".to_string(),
                path: "Postflop".to_string(),
                tab_id: 2,
                rows: 7,
                cols: 8,
                background: None,
                theme: None,
                layout: None,
                panels: Vec::new(),
                cells: p2_cells,
            },
        ],
        filters: BTreeMap::new(),
        expressions: BTreeMap::new(),
        sub_popups: BTreeMap::new(),
        missing_filter_ids: Vec::new(),
        missing_expression_ids: Vec::new(),
        missing_template_ids: Vec::new(),
    }
}

async fn install_starter_popup(
    state: Arc<AppState>,
    popup: ImportedPopup,
) -> ApiResult<Json<PopupListItemDto>> {
    let dto = tokio::task::spawn_blocking(move || -> ApiResult<PopupListItemDto> {
        let page_count = popup.pages.len();
        let layout_json = serde_json::to_string(&popup)?;
        let rec = {
            let mut cfg = state
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            // Keep a popup the user has edited (source no longer "starter").
            if let Some(existing) = cfg.get_popup_by_name(&popup.name)? {
                if existing.source != "starter" {
                    return Err(ApiError::conflict(format!(
                        "Попап с именем '{}' уже существует и был изменён — переименуйте или удалите его, чтобы установить стартовый попап заново.",
                        popup.name
                    )));
                }
            }
            cfg.upsert_popup(&popup.name, "starter", &layout_json, "{}")?
        };
        state.invalidate_popup_caches();
        Ok(PopupListItemDto {
            popup_id: rec.popup_id,
            name: rec.name,
            source: rec.source,
            page_count,
            is_hud: false,
            was_encrypted: false,
            created_at: rec.created_at,
            updated_at: rec.updated_at,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(dto))
}

pub async fn create_starter_popup(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<PopupListItemDto>> {
    install_starter_popup(state, build_open_source_starter_popup()).await
}

pub async fn create_starter_spin_popup(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<PopupListItemDto>> {
    install_starter_popup(state, build_starter_spin_popup()).await
}

// ============================================================================
// Open Custom Popup CRUD (`POST /api/popups`, `PUT /api/popups/{id}`)
// ============================================================================

fn parse_upsert_popup_payload(
    mut val: serde_json::Value,
) -> ApiResult<(
    ImportedPopup,
    Option<String>,
    Option<String>,
    Option<serde_json::Value>,
    Vec<i64>,
)> {
    if let Some(obj) = val.as_object_mut() {
        if let Some(popup_val) = obj.remove("popup") {
            let name = obj
                .remove("name")
                .and_then(|v| v.as_str().map(str::to_string));
            let source = obj
                .remove("source")
                .and_then(|v| v.as_str().map(str::to_string));
            let theme = obj.remove("theme").filter(|v| !v.is_null());
            let source_ids: Vec<i64> = obj
                .remove("h2n_source_popup_ids")
                .and_then(|v| serde_json::from_value::<Vec<i64>>(v).ok())
                .unwrap_or_default();
            let popup = serde_json::from_value::<ImportedPopup>(popup_val)
                .map_err(|e| ApiError::bad_request(format!("некорректный JSON попапа: {e}")))?;
            return Ok((popup, name, source, theme, source_ids));
        }
    }
    let popup = serde_json::from_value::<ImportedPopup>(val)
        .map_err(|e| ApiError::bad_request(format!("некорректный JSON попапа: {e}")))?;
    Ok((popup, None, None, None, Vec::new()))
}

fn parse_h2n_prefixed_stat_id(raw: &str) -> Option<(Option<bool>, i32)> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("h2n_f_") {
        return rest.parse::<i32>().ok().map(|id| (Some(true), id));
    }
    if let Some(rest) = lower.strip_prefix("h2n_e_") {
        return rest.parse::<i32>().ok().map(|id| (Some(false), id));
    }
    if let Some(rest) = lower.strip_prefix("h2n:f:") {
        return rest.parse::<i32>().ok().map(|id| (Some(true), id));
    }
    if let Some(rest) = lower.strip_prefix("h2n:e:") {
        return rest.parse::<i32>().ok().map(|id| (Some(false), id));
    }
    if let Some(rest) = lower.strip_prefix("h2n:") {
        return rest.parse::<i32>().ok().map(|id| (None, id));
    }
    None
}

fn merge_h2n_bundle_into_registry(
    reg: &mut StatRegistry,
    bundle: &pd_h2n::CompiledPopupBundle,
) {
    for sid in bundle.registry.all_ids() {
        if let Some(def) = bundle.registry.get(sid) {
            match def {
                pd_stats::StatDef::Plain(p) => {
                    if p.group == "h2n3_missing" && reg.get(&p.id).is_some() {
                        continue;
                    }
                    reg.register_plain(p.clone());
                }
                pd_stats::StatDef::Expression(ex) => {
                    reg.register_expression(ex.clone());
                }
            }
        }
    }
}

fn enqueue_h2n_refs_from_formula_ids(
    formula_ids: Vec<i32>,
    exclude_filter_ids: Option<&[i32]>,
    popup: &ImportedPopup,
    ambiguous_ids: &mut std::collections::BTreeSet<i32>,
) {
    for dep_id in formula_ids {
        if exclude_filter_ids.is_some_and(|fids| fids.contains(&dep_id)) {
            continue;
        }
        if !popup.filters.contains_key(&dep_id) && !popup.expressions.contains_key(&dep_id) {
            ambiguous_ids.insert(dep_id);
        }
    }
}

fn enqueue_h2n_stat_key(
    raw_key: &str,
    needed_filters: &mut std::collections::BTreeSet<i32>,
    needed_exprs: &mut std::collections::BTreeSet<i32>,
    ambiguous_ids: &mut std::collections::BTreeSet<i32>,
    seen_custom_keys: &mut HashSet<String>,
    custom_stat_keys: &mut std::collections::VecDeque<String>,
) {
    if let Some((kind, id)) = parse_h2n_prefixed_stat_id(raw_key) {
        match kind {
            Some(true) => {
                needed_filters.insert(id);
            }
            Some(false) => {
                needed_exprs.insert(id);
            }
            None => {
                ambiguous_ids.insert(id);
            }
        }
    } else {
        let trimmed = raw_key.trim();
        if !trimmed.is_empty() && seen_custom_keys.insert(trimmed.to_ascii_lowercase()) {
            custom_stat_keys.push_back(trimmed.to_string());
        }
    }
}

fn hydrate_missing_h2n_defs(
    state: &AppState,
    popup: &mut ImportedPopup,
    preferred_source_ids: &[i64],
) -> ApiResult<()> {
    let mut needed_filters: std::collections::BTreeSet<i32> = std::collections::BTreeSet::new();
    let mut needed_exprs: std::collections::BTreeSet<i32> = std::collections::BTreeSet::new();
    let mut ambiguous_ids: std::collections::BTreeSet<i32> = std::collections::BTreeSet::new();
    let mut needed_sub_popups: std::collections::BTreeSet<i32> = std::collections::BTreeSet::new();
    let mut custom_stat_keys: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let mut seen_custom_keys: HashSet<String> = HashSet::new();

    for page in &popup.pages {
        for cell in &page.cells {
            match &cell.content {
                ImportedCellKind::FilterStat { filter_id, .. } => {
                    needed_filters.insert(*filter_id);
                }
                ImportedCellKind::PostflopDiagram { filter_id, .. }
                | ImportedCellKind::PreflopDiagram { filter_id, .. }
                    if *filter_id != 0 =>
                {
                    needed_filters.insert(*filter_id);
                }
                ImportedCellKind::HandsCounter { filter_id } if *filter_id != 0 => {
                    needed_filters.insert(*filter_id);
                }
                ImportedCellKind::ExpressionStat { expression_id, .. } => {
                    needed_exprs.insert(*expression_id);
                }
                ImportedCellKind::BoundStat { stat_key, .. } => enqueue_h2n_stat_key(
                    stat_key,
                    &mut needed_filters,
                    &mut needed_exprs,
                    &mut ambiguous_ids,
                    &mut seen_custom_keys,
                    &mut custom_stat_keys,
                ),
                ImportedCellKind::Badge {
                    formula: Some(formula),
                    ..
                } => {
                    for dep_id in pd_h2n::extract_h2n_formula_stat_ids(formula) {
                        ambiguous_ids.insert(dep_id);
                    }
                }
                ImportedCellKind::Derived { spec } => match spec {
                    pd_h2n::DerivedCellSpec::Argmin { binds, .. }
                    | pd_h2n::DerivedCellSpec::Sum { binds } => {
                        for b in binds {
                            enqueue_h2n_stat_key(
                                b,
                                &mut needed_filters,
                                &mut needed_exprs,
                                &mut ambiguous_ids,
                                &mut seen_custom_keys,
                                &mut custom_stat_keys,
                            );
                        }
                    }
                    pd_h2n::DerivedCellSpec::Score { terms, .. } => {
                        for t in terms {
                            for b in &t.binds {
                                enqueue_h2n_stat_key(
                                    b,
                                    &mut needed_filters,
                                    &mut needed_exprs,
                                    &mut ambiguous_ids,
                                    &mut seen_custom_keys,
                                    &mut custom_stat_keys,
                                );
                            }
                            if let Some(ref p) = t.presence {
                                enqueue_h2n_stat_key(
                                    p,
                                    &mut needed_filters,
                                    &mut needed_exprs,
                                    &mut ambiguous_ids,
                                    &mut seen_custom_keys,
                                    &mut custom_stat_keys,
                                );
                            }
                        }
                    }
                },
                _ => {}
            }
            if let Some(dep_id) = cell.color_ranges_dependency_id {
                ambiguous_ids.insert(dep_id);
            }
            if let Some(sp_id) = cell.assigned_popup_id {
                needed_sub_popups.insert(sp_id);
            }
        }
    }

    for expr in popup.expressions.values() {
        for &fid in &expr.expression.filter_ids {
            needed_filters.insert(fid);
        }
        for dep_id in pd_h2n::extract_h2n_formula_stat_ids(&expr.expression.formula) {
            if !expr.expression.filter_ids.contains(&dep_id) {
                ambiguous_ids.insert(dep_id);
            }
        }
    }

    if !custom_stat_keys.is_empty() {
        let mut custom_expr_formulas: Vec<String> = Vec::new();
        let mut by_lower: HashMap<String, String> = HashMap::new();
        if let Ok(cfg) = state.global_config.lock() {
            if let Ok(customs) = cfg.list_custom_stats(None) {
                by_lower = customs
                    .into_iter()
                    .map(|r| (r.stat_id.to_ascii_lowercase(), r.spec_json))
                    .collect();
            }
        }
        // BFS fixpoint over chained custom stats (e.g. CUSTOM_A -> CUSTOM_B -> h2n_f_123)
        while let Some(ck) = custom_stat_keys.pop_front() {
            if let Some(spec_json) = by_lower.get(&ck.to_ascii_lowercase()) {
                if let Ok(spec) = serde_json::from_str::<pd_stats::CustomStatStoredSpec>(spec_json) {
                    if let Some(es) = spec.expression {
                        if let Ok(def) = pd_stats::ExpressionStatDef::parse("_tmp", &es.formula) {
                            if let Ok(deps) = def.referenced_stat_ids() {
                                for dep in deps {
                                    if parse_h2n_prefixed_stat_id(&dep).is_none() {
                                        let dep_low = dep.to_ascii_lowercase();
                                        if by_lower.contains_key(&dep_low)
                                            && seen_custom_keys.insert(dep_low)
                                        {
                                            custom_stat_keys.push_back(dep);
                                        }
                                    }
                                }
                            }
                        }
                        custom_expr_formulas.push(es.formula);
                    }
                }
            }
        }
        for formula in custom_expr_formulas {
            if let Ok(def) = pd_stats::ExpressionStatDef::parse("_tmp", &formula) {
                if let Ok(deps) = def.referenced_stat_ids() {
                    for dep in deps {
                        if let Some((kind, id)) = parse_h2n_prefixed_stat_id(&dep) {
                            match kind {
                                Some(true) => {
                                    needed_filters.insert(id);
                                }
                                Some(false) => {
                                    needed_exprs.insert(id);
                                }
                                None => {
                                    ambiguous_ids.insert(id);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    needed_filters.retain(|id| !popup.filters.contains_key(id));
    needed_exprs.retain(|id| !popup.expressions.contains_key(id));
    ambiguous_ids.retain(|id| {
        !needed_filters.contains(id)
            && !needed_exprs.contains(id)
            && !popup.filters.contains_key(id)
            && !popup.expressions.contains_key(id)
    });
    needed_sub_popups.retain(|id| !popup.sub_popups.contains_key(id));

    if needed_filters.is_empty()
        && needed_exprs.is_empty()
        && ambiguous_ids.is_empty()
        && needed_sub_popups.is_empty()
    {
        return Ok(());
    }

    let mut candidate_ids: Vec<i64> = Vec::new();
    let mut seen_cand: HashSet<i64> = HashSet::new();
    for &pid in preferred_source_ids {
        if pid > 0 && seen_cand.insert(pid) {
            candidate_ids.push(pid);
        }
    }
    let all_summaries = {
        let cfg = state
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        cfg.list_popup_summaries()?
    };
    for s in all_summaries {
        if seen_cand.insert(s.popup_id) {
            candidate_ids.push(s.popup_id);
        }
    }

    let mut loaded_popups: HashMap<i64, Arc<CachedPopup>> = HashMap::new();
    loop {
        if needed_filters.is_empty()
            && needed_exprs.is_empty()
            && ambiguous_ids.is_empty()
            && needed_sub_popups.is_empty()
        {
            break;
        }
        let mut progress = false;
        for &src_id in &candidate_ids {
            if needed_filters.is_empty()
                && needed_exprs.is_empty()
                && ambiguous_ids.is_empty()
                && needed_sub_popups.is_empty()
            {
                break;
            }
            let cached = if let Some(hit) = loaded_popups.get(&src_id) {
                hit.clone()
            } else {
                let Ok(cp) = state.load_popup_without_eviction(src_id) else {
                    continue;
                };
                loaded_popups.insert(src_id, cp.clone());
                cp
            };

            if !needed_filters.is_empty() {
                let want: Vec<i32> = needed_filters.iter().copied().collect();
                for fid in want {
                    if let Some(f) = cached.popup.filters.get(&fid) {
                        popup.filters.insert(fid, f.clone());
                        needed_filters.remove(&fid);
                        progress = true;
                    }
                }
            }

            if !needed_exprs.is_empty() {
                let want: Vec<i32> = needed_exprs.iter().copied().collect();
                for eid in want {
                    if let Some(ex) = cached.popup.expressions.get(&eid) {
                        let deps_filter = ex.expression.filter_ids.clone();
                        let deps_formula = pd_h2n::extract_h2n_formula_stat_ids(&ex.expression.formula);
                        popup.expressions.insert(eid, ex.clone());
                        needed_exprs.remove(&eid);
                        for &df in &deps_filter {
                            if !popup.filters.contains_key(&df) {
                                needed_filters.insert(df);
                            }
                        }
                        enqueue_h2n_refs_from_formula_ids(
                            deps_formula,
                            Some(&deps_filter),
                            popup,
                            &mut ambiguous_ids,
                        );
                        progress = true;
                    }
                }
            }

            if !ambiguous_ids.is_empty() {
                let want: Vec<i32> = ambiguous_ids.iter().copied().collect();
                for aid in want {
                    if let Some(f) = cached.popup.filters.get(&aid) {
                        popup.filters.insert(aid, f.clone());
                        ambiguous_ids.remove(&aid);
                        progress = true;
                    } else if let Some(ex) = cached.popup.expressions.get(&aid) {
                        let deps_filter = ex.expression.filter_ids.clone();
                        let deps_formula = pd_h2n::extract_h2n_formula_stat_ids(&ex.expression.formula);
                        popup.expressions.insert(aid, ex.clone());
                        ambiguous_ids.remove(&aid);
                        for &df in &deps_filter {
                            if !popup.filters.contains_key(&df) {
                                needed_filters.insert(df);
                            }
                        }
                        enqueue_h2n_refs_from_formula_ids(
                            deps_formula,
                            Some(&deps_filter),
                            popup,
                            &mut ambiguous_ids,
                        );
                        progress = true;
                    }
                }
            }

            if !needed_sub_popups.is_empty() {
                let want: Vec<i32> = needed_sub_popups.iter().copied().collect();
                for spid in want {
                    if let Some(sub) = cached.popup.sub_popups.get(&spid) {
                        popup.sub_popups.insert(spid, sub.clone());
                        needed_sub_popups.remove(&spid);
                        progress = true;
                    } else if cached.popup.source_id == Some(spid) {
                        popup.sub_popups.insert(
                            spid,
                            pd_h2n::ImportedSubPopupRef {
                                popup_id: spid,
                                name: cached.name.clone(),
                                page_count: cached.popup.pages.len(),
                            },
                        );
                        needed_sub_popups.remove(&spid);
                        progress = true;
                    }
                }
            }

            needed_filters.retain(|id| !popup.filters.contains_key(id));
            needed_exprs.retain(|id| !popup.expressions.contains_key(id));
            ambiguous_ids.retain(|id| {
                !needed_filters.contains(id)
                    && !needed_exprs.contains(id)
                    && !popup.filters.contains_key(id)
                    && !popup.expressions.contains_key(id)
            });
            needed_sub_popups.retain(|id| !popup.sub_popups.contains_key(id));
        }
        if !progress {
            break;
        }
    }

    for page in &mut popup.pages {
        for cell in &mut page.cells {
            match &mut cell.content {
                ImportedCellKind::FilterStat {
                    filter_id,
                    resolved,
                    ..
                } if !*resolved && popup.filters.contains_key(filter_id) => {
                    *resolved = true;
                }
                ImportedCellKind::ExpressionStat {
                    expression_id,
                    resolved,
                    ..
                } if !*resolved && popup.expressions.contains_key(expression_id) => {
                    *resolved = true;
                }
                _ => {}
            }
        }
    }
    popup
        .missing_filter_ids
        .retain(|id| !popup.filters.contains_key(id));
    popup
        .missing_expression_ids
        .retain(|id| !popup.expressions.contains_key(id));
    Ok(())
}

#[derive(Serialize)]
pub struct UpsertCustomPopupResponse {
    pub popup: PopupListItemDto,
    pub warnings: Vec<String>,
}

pub async fn create_custom_popup(
    State(state): State<Arc<AppState>>,
    Json(raw_val): Json<serde_json::Value>,
) -> ApiResult<Json<UpsertCustomPopupResponse>> {
    let (mut popup, name_override, source_override, theme_val, source_ids) =
        parse_upsert_popup_payload(raw_val)?;
    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<UpsertCustomPopupResponse> {
        hydrate_missing_h2n_defs(&state_cl, &mut popup, &source_ids)?;
        let mut reg = state_cl.build_registry_with_custom_stats();
        if !popup.filters.is_empty() || !popup.expressions.is_empty() {
            let bundle = pd_h2n::compile_h2n_popup(&popup);
            merge_h2n_bundle_into_registry(&mut reg, &bundle);
        }
        let warnings = normalize_and_validate_custom_popup(
            &mut popup,
            name_override.as_deref(),
            &reg,
        )
        .map_err(ApiError::bad_request)?;
        let page_count = popup.pages.len();
        let is_hud = popup.is_hud;
        let was_encrypted = popup.was_encrypted;
        let source = source_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("custom")
            .to_string();
        let theme_json = match theme_val {
            Some(v) => serde_json::to_string(&v)?,
            None => "{}".to_string(),
        };
        let layout_json = serde_json::to_string(&popup)?;
        let rec = {
            let mut cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            if cfg.get_popup_by_name(&popup.name)?.is_some() {
                return Err(ApiError::conflict(format!(
                    "Попап с именем '{}' уже существует — выберите другое имя или обновите его через PUT /api/popups/{{id}}.",
                    popup.name
                )));
            }
            cfg.create_popup(&popup.name, &source, &layout_json, &theme_json)?
        };
        state_cl.invalidate_popup_caches();
        Ok(UpsertCustomPopupResponse {
            popup: PopupListItemDto {
                popup_id: rec.popup_id,
                name: rec.name,
                source: rec.source,
                page_count,
                is_hud,
                was_encrypted,
                created_at: rec.created_at,
                updated_at: rec.updated_at,
            },
            warnings,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Deserialize)]
pub struct AddStatToPopupRequest {
    #[serde(default)]
    pub popup_id: Option<i64>,
    #[serde(default)]
    pub new_popup_name: Option<String>,
    #[serde(default)]
    pub page_id: Option<String>,
    #[serde(default)]
    pub new_page_title: Option<String>,
    pub stat_id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub metric: Option<String>,
}

#[derive(Serialize)]
pub struct AddStatToPopupResponse {
    pub popup_id: i64,
    pub popup_name: String,
    pub page_id: String,
    pub page_title: String,
    pub row: u32,
    pub stat_id: String,
    pub already_present: bool,
}

pub async fn add_stat_to_popup(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AddStatToPopupRequest>,
) -> ApiResult<Json<AddStatToPopupResponse>> {
    let raw_stat_id = req.stat_id.trim().to_string();
    if raw_stat_id.is_empty() {
        return Err(ApiError::bad_request("stat_id cannot be empty"));
    }

    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<AddStatToPopupResponse> {
        let mut reg = state_cl.build_registry_with_custom_stats();
        let mut preferred_sources: Vec<i64> = Vec::new();
        let canonical_id = match crate::handlers_stats::resolve_stat_id_in_registry(&reg, &raw_stat_id) {
            Some(id) => id,
            None if crate::handlers_stats::looks_like_h2n_stat_id(&raw_stat_id) => {
                if let Some(src_cached) = state_cl.find_popup_for_stat(&raw_stat_id)? {
                    preferred_sources.push(src_cached.popup_id);
                    crate::state::copy_stat_tree_into(
                        &src_cached.registry,
                        &mut reg,
                        &raw_stat_id,
                        &mut HashSet::new(),
                    );
                    crate::handlers_stats::resolve_stat_id_in_registry(&reg, &raw_stat_id)
                        .ok_or_else(|| ApiError::bad_request(format!("unknown stat '{raw_stat_id}'")))?
                } else {
                    return Err(ApiError::bad_request(format!("unknown stat '{raw_stat_id}'")));
                }
            }
            None => return Err(ApiError::bad_request(format!("unknown stat '{raw_stat_id}'"))),
        };

        let (default_metric, custom_label) = {
            let cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            let custom_rec = cfg.get_custom_stat(&canonical_id)?;
            (default_metric_for_stat(&reg, &canonical_id), custom_rec.map(|r| r.name))
        };
        let metric_opt: Option<String> = req
            .metric
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| default_metric.map(String::from));

        let label = req
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or(custom_label)
            .unwrap_or_else(|| canonical_id.clone());

        let (mut existing_rec, mut popup) = {
            let cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            if let Some(pid) = req.popup_id {
                let rec = cfg
                    .get_popup(pid)?
                    .ok_or_else(|| ApiError::not_found(format!("popup {pid} not found")))?;
                let pop: ImportedPopup = serde_json::from_str(&rec.layout_json)?;
                (Some(rec), pop)
            } else {
                let pop_name = req
                    .new_popup_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Мои статы");
                if let Some(rec) = cfg.get_popup_by_name(pop_name)? {
                    let pop: ImportedPopup = serde_json::from_str(&rec.layout_json)?;
                    (Some(rec), pop)
                } else {
                    (None, new_empty_custom_popup(pop_name))
                }
            }
        };

        if let Some(pid) = existing_rec.as_ref().map(|r| r.popup_id) {
            preferred_sources.push(pid);
        }
        let (out_page_id, out_page_title, row, already_present) = apply_stat_to_popup(
            &mut popup,
            existing_rec.is_none(),
            req.page_id.as_deref(),
            req.new_page_title.as_deref(),
            &canonical_id,
            &label,
            metric_opt.as_deref(),
            &reg,
        )
        .map_err(ApiError::bad_request)?;
        hydrate_missing_h2n_defs(&state_cl, &mut popup, &preferred_sources)?;
        if !popup.filters.is_empty() || !popup.expressions.is_empty() {
            let bundle = pd_h2n::compile_h2n_popup(&popup);
            merge_h2n_bundle_into_registry(&mut reg, &bundle);
        }
        let layout_json = serde_json::to_string(&popup)?;

        let saved_rec = {
            let mut cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            if let Some(old_rec) = existing_rec.take() {
                let next_source = if old_rec.source == "starter" {
                    "custom"
                } else {
                    old_rec.source.as_str()
                };
                cfg.update_popup_by_id(
                    old_rec.popup_id,
                    &popup.name,
                    next_source,
                    &layout_json,
                    &old_rec.theme_json,
                )?
                .ok_or_else(|| ApiError::internal("failed updating popup"))?
            } else {
                cfg.create_popup(&popup.name, "custom", &layout_json, "{}")?
            }
        };
        state_cl.invalidate_popup_caches();

        Ok(AddStatToPopupResponse {
            popup_id: saved_rec.popup_id,
            popup_name: saved_rec.name,
            page_id: out_page_id,
            page_title: out_page_title,
            row,
            stat_id: canonical_id,
            already_present,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn update_custom_popup(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_id): AxumPath<i64>,
    Json(raw_val): Json<serde_json::Value>,
) -> ApiResult<Json<UpsertCustomPopupResponse>> {
    let (mut popup, name_override, source_override, theme_val, mut source_ids) =
        parse_upsert_popup_payload(raw_val)?;
    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<UpsertCustomPopupResponse> {
        let existing = {
            let cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.get_popup(popup_id)?
                .ok_or_else(|| ApiError::not_found(format!("popup {popup_id} not found")))?
        };
        if let Ok(ep) = serde_json::from_str::<ImportedPopup>(&existing.layout_json) {
            if popup.filters.is_empty() && !ep.filters.is_empty() {
                popup.filters = ep.filters;
            }
            if popup.expressions.is_empty() && !ep.expressions.is_empty() {
                popup.expressions = ep.expressions;
            }
            if popup.sub_popups.is_empty() && !ep.sub_popups.is_empty() {
                popup.sub_popups = ep.sub_popups;
            }
            if popup.source_id.is_none() {
                popup.source_id = ep.source_id;
            }
        }

        if !source_ids.contains(&popup_id) {
            source_ids.insert(0, popup_id);
        }
        hydrate_missing_h2n_defs(&state_cl, &mut popup, &source_ids)?;
        let mut reg = state_cl.build_registry_with_custom_stats();
        if !popup.filters.is_empty() || !popup.expressions.is_empty() {
            let bundle = pd_h2n::compile_h2n_popup(&popup);
            merge_h2n_bundle_into_registry(&mut reg, &bundle);
        }
        let warnings = normalize_and_validate_custom_popup(
            &mut popup,
            name_override.as_deref(),
            &reg,
        )
        .map_err(ApiError::bad_request)?;
        let page_count = popup.pages.len();
        let is_hud = popup.is_hud;
        let was_encrypted = popup.was_encrypted;
        let layout_json = serde_json::to_string(&popup)?;

        let rec = {
            let mut cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            if let Some(conflict) = cfg.get_popup_by_name(&popup.name)? {
                if conflict.popup_id != popup_id {
                    return Err(ApiError::conflict(format!(
                        "Попап с именем '{}' уже существует — выберите другое имя.",
                        popup.name
                    )));
                }
            }
            let source = source_override
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if existing.source == "starter" {
                        "custom"
                    } else {
                        existing.source.as_str()
                    }
                })
                .to_string();
            let theme_json = match theme_val {
                Some(v) => serde_json::to_string(&v)?,
                None => existing.theme_json,
            };
            cfg.update_popup_by_id(popup_id, &popup.name, &source, &layout_json, &theme_json)?
                .ok_or_else(|| ApiError::not_found(format!("popup {popup_id} not found")))?
        };
        state_cl.invalidate_popup_caches();
        Ok(UpsertCustomPopupResponse {
            popup: PopupListItemDto {
                popup_id: rec.popup_id,
                name: rec.name,
                source: rec.source,
                page_count,
                is_hud,
                was_encrypted,
                created_at: rec.created_at,
                updated_at: rec.updated_at,
            },
            warnings,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Deserialize, Default)]
pub struct DuplicatePopupRequest {
    #[serde(default)]
    pub name: Option<String>,
}

pub async fn duplicate_popup(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_id): AxumPath<i64>,
    body: Option<Json<DuplicatePopupRequest>>,
) -> ApiResult<Json<PopupListItemDto>> {
    let requested_name = body
        .and_then(|Json(b)| b.name)
        .map(|s| strip_nul(s.trim()))
        .filter(|s| !s.is_empty());
    let state_cl = state.clone();
    let dto = tokio::task::spawn_blocking(move || -> ApiResult<PopupListItemDto> {
        let (existing, target_name) = {
            let cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            let existing = cfg
                .get_popup(popup_id)?
                .ok_or_else(|| ApiError::not_found(format!("popup {popup_id} not found")))?;
            let target_name = if let Some(req_name) = requested_name {
                if cfg.get_popup_by_name(&req_name)?.is_some() {
                    return Err(ApiError::conflict(format!(
                        "Попап с именем '{}' уже существует — выберите другое имя.",
                        req_name
                    )));
                }
                req_name
            } else {
                let base = strip_nul(existing.name.trim());
                let base = if base.is_empty() {
                    "Попап".to_string()
                } else {
                    base
                };
                let first = format!("{base} (копия)");
                if cfg.get_popup_by_name(&first)?.is_none() {
                    first
                } else {
                    let mut n = 2u32;
                    loop {
                        let cand = format!("{base} (копия {n})");
                        if cfg.get_popup_by_name(&cand)?.is_none() {
                            break cand;
                        }
                        n += 1;
                    }
                }
            };
            (existing, target_name)
        };

        let mut popup: ImportedPopup = serde_json::from_str(&existing.layout_json)?;
        popup.name = target_name;
        popup.id = String::new();
        popup.source_format = "custom".to_string();

        let mut reg = state_cl.build_registry_with_custom_stats();
        if !popup.filters.is_empty() || !popup.expressions.is_empty() {
            let bundle = pd_h2n::compile_h2n_popup(&popup);
            merge_h2n_bundle_into_registry(&mut reg, &bundle);
        }
        let _ = normalize_and_validate_custom_popup(&mut popup, None, &reg)
            .map_err(ApiError::bad_request)?;
        let page_count = popup.pages.len();
        let is_hud = popup.is_hud;
        let was_encrypted = popup.was_encrypted;
        let layout_json = serde_json::to_string(&popup)?;

        let rec = {
            let mut cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            if cfg.get_popup_by_name(&popup.name)?.is_some() {
                return Err(ApiError::conflict(format!(
                    "Попап с именем '{}' уже существует — выберите другое имя.",
                    popup.name
                )));
            }
            cfg.create_popup(&popup.name, "custom", &layout_json, &existing.theme_json)?
        };
        state_cl.invalidate_popup_caches();
        Ok(PopupListItemDto {
            popup_id: rec.popup_id,
            name: rec.name,
            source: rec.source,
            page_count,
            is_hud,
            was_encrypted,
            created_at: rec.created_at,
            updated_at: rec.updated_at,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(dto))
}

#[derive(Serialize)]
pub struct PopupCellDto {
    pub cell_id: String,
    #[serde(skip_serializing_if = "is_zero_u16")]
    pub panel_idx: u16,
    pub row: u32,
    pub col: u32,
    pub row_span: u32,
    pub col_span: u32,
    pub kind: &'static str,
    pub label: Option<String>,
    pub text: Option<String>,
    pub stat_id: Option<String>,
    pub filter_id: Option<i32>,
    pub expression_id: Option<i32>,
    pub metric: &'static str,
    pub style: ResolvedCellStyle,
    pub assigned_popup_id: Option<i32>,
    pub inspectable: bool,
}

fn is_zero_u16(v: &u16) -> bool {
    *v == 0
}

#[derive(Serialize)]
pub struct PopupPageDto {
    pub id: String,
    pub title: String,
    pub path: String,
    pub tab_id: i32,
    pub rows: u32,
    pub cols: u32,
    pub background: Option<String>,
    pub layout: Option<ImportedPageLayout>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub panels: Vec<pd_h2n::ImportedPanelMeta>,
    pub cells: Vec<PopupCellDto>,
}

#[derive(Serialize)]
pub struct PopupDetailResponse {
    pub popup_id: i64,
    pub name: String,
    pub source: String,
    pub is_hud: bool,
    pub was_encrypted: bool,
    pub tabs_placement: pd_h2n::PopupTabsPlacement,
    pub group_tabs_placement: BTreeMap<String, pd_h2n::PopupTabsPlacement>,
    pub tab_dividers_before: Vec<String>,
    pub theme: serde_json::Value,
    pub pages: Vec<PopupPageDto>,
}

fn page_cell_ids(page: &ImportedPage) -> Vec<String> {
    let mut seen: HashMap<(u16, u32, u32), usize> = HashMap::new();
    let mut out = Vec::with_capacity(page.cells.len());
    for cell in &page.cells {
        let count = seen.entry((cell.panel_idx, cell.row, cell.col)).or_insert(0);
        let base = if cell.panel_idx == 0 {
            format!("{}:{}:{}", page.id, cell.row, cell.col)
        } else {
            format!("{}:p{}:{}:{}", page.id, cell.panel_idx, cell.row, cell.col)
        };
        let cid = if *count == 0 {
            base
        } else {
            format!("{}#{}", base, *count)
        };
        *count += 1;
        out.push(cid);
    }
    out
}

fn cell_metric_str(cell: &ImportedCell, registry: &StatRegistry) -> &'static str {
    match &cell.content {
        ImportedCellKind::BoundStat {
            stat_key,
            display_metric,
            ..
        } => match display_metric.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some("count") => "count",
            Some("bb_per_100") => "bb_per_100",
            Some("ev_bb_per_100") => "ev_bb_per_100",
            Some("ev_bb_per_case") => "ev_bb_per_case",
            Some("raw_number") => "raw_number",
            Some("frequency_pct") => "frequency_pct",
            Some(_) => "frequency_pct",
            None => default_metric_for_stat(registry, stat_key).unwrap_or("frequency_pct"),
        },
        ImportedCellKind::FilterStat { .. } => "frequency_pct",
        ImportedCellKind::ExpressionStat { .. } => "raw_number",
        ImportedCellKind::HandsCounter { .. } => "count",
        ImportedCellKind::Derived { .. } => "raw_number",
        _ => "frequency_pct",
    }
}

fn convert_cell_dto(
    cell_id: String,
    cell: &ImportedCell,
    registry: &StatRegistry,
) -> PopupCellDto {
    let metric = cell_metric_str(cell, registry);
    let mut dto = match &cell.content {
        ImportedCellKind::Empty => PopupCellDto {
            cell_id,
            panel_idx: cell.panel_idx,
            row: cell.row,
            col: cell.col,
            row_span: cell.row_span.max(1),
            col_span: cell.col_span.max(1),
            kind: "empty",
            label: cell.label.clone(),
            text: None,
            stat_id: None,
            filter_id: None,
            expression_id: None,
            metric,
            style: cell.style.clone(),
            assigned_popup_id: cell.assigned_popup_id,
            inspectable: false,
        },
        ImportedCellKind::Text { text, text_kind } => {
            let (kind, stat_id) = match text_kind {
                TextCellKind::CashWinRate => ("stat", Some("BB_PER_100".to_string())),
                TextCellKind::Nickname => ("text", None),
                TextCellKind::Plain => ("text", None),
            };
            PopupCellDto {
                cell_id,
                panel_idx: cell.panel_idx,
                row: cell.row,
                col: cell.col,
                row_span: cell.row_span.max(1),
                col_span: cell.col_span.max(1),
                kind,
                label: cell.label.clone().or_else(|| Some(text.clone())),
                text: Some(text.clone()),
                stat_id,
                filter_id: None,
                expression_id: None,
                metric: if matches!(text_kind, TextCellKind::CashWinRate) {
                    "bb_per_100"
                } else {
                    metric
                },
                style: cell.style.clone(),
                assigned_popup_id: cell.assigned_popup_id,
                inspectable: matches!(text_kind, TextCellKind::CashWinRate)
                    && registry.get("BB_PER_100").is_some(),
            }
        }
        ImportedCellKind::FilterStat {
            filter_id,
            filter_name,
            resolved,
        } => {
            let sid = h2n_filter_stat_id(*filter_id);
            let inspectable = *resolved && registry.get(&sid).is_some();
            PopupCellDto {
                cell_id,
                panel_idx: cell.panel_idx,
                row: cell.row,
                col: cell.col,
                row_span: cell.row_span.max(1),
                col_span: cell.col_span.max(1),
                kind: "stat",
                label: cell.label.clone().or_else(|| filter_name.clone()),
                text: None,
                stat_id: Some(sid),
                filter_id: Some(*filter_id),
                expression_id: None,
                metric,
                style: cell.style.clone(),
                assigned_popup_id: cell.assigned_popup_id,
                inspectable,
            }
        }
        ImportedCellKind::ExpressionStat {
            expression_id,
            expression_name,
            resolved,
            ..
        } => {
            let sid = h2n_expr_stat_id(*expression_id);
            let inspectable = *resolved && registry.get(&sid).is_some();
            PopupCellDto {
                cell_id,
                panel_idx: cell.panel_idx,
                row: cell.row,
                col: cell.col,
                row_span: cell.row_span.max(1),
                col_span: cell.col_span.max(1),
                kind: "stat",
                label: cell.label.clone().or_else(|| expression_name.clone()),
                text: None,
                stat_id: Some(sid),
                filter_id: None,
                expression_id: Some(*expression_id),
                metric,
                style: cell.style.clone(),
                assigned_popup_id: cell.assigned_popup_id,
                inspectable,
            }
        }
        ImportedCellKind::BoundStat {
            stat_key, display, ..
        } => PopupCellDto {
            cell_id,
            panel_idx: cell.panel_idx,
            row: cell.row,
            col: cell.col,
            row_span: cell.row_span.max(1),
            col_span: cell.col_span.max(1),
            kind: "stat",
            label: cell
                .label
                .clone()
                .or_else(|| display.clone())
                .or_else(|| Some(stat_key.clone())),
            text: None,
            stat_id: Some(stat_key.clone()),
            filter_id: None,
            expression_id: None,
            metric,
            style: cell.style.clone(),
            assigned_popup_id: cell.assigned_popup_id,
            inspectable: registry.get(stat_key).is_some(),
        },
        ImportedCellKind::Derived { .. } => PopupCellDto {
            cell_id,
            panel_idx: cell.panel_idx,
            row: cell.row,
            col: cell.col,
            row_span: cell.row_span.max(1),
            col_span: cell.col_span.max(1),
            kind: "derived",
            label: cell.label.clone(),
            text: None,
            stat_id: None,
            filter_id: None,
            expression_id: None,
            metric,
            style: cell.style.clone(),
            assigned_popup_id: cell.assigned_popup_id,
            inspectable: false,
        },
        ImportedCellKind::PostflopDiagram { filter_id, .. } => {
            let sid = h2n_filter_stat_id(*filter_id);
            let inspectable = registry.get(&sid).is_some();
            PopupCellDto {
                cell_id,
                panel_idx: cell.panel_idx,
                row: cell.row,
                col: cell.col,
                row_span: cell.row_span.max(1),
                col_span: cell.col_span.max(1),
                kind: "diagram_postflop",
                label: cell.label.clone(),
                text: None,
                stat_id: Some(sid),
                filter_id: Some(*filter_id),
                expression_id: None,
                metric,
                style: cell.style.clone(),
                assigned_popup_id: cell.assigned_popup_id,
                inspectable,
            }
        }
        ImportedCellKind::PreflopDiagram { filter_id, .. } => {
            let sid = h2n_filter_stat_id(*filter_id);
            let inspectable = registry.get(&sid).is_some();
            PopupCellDto {
                cell_id,
                panel_idx: cell.panel_idx,
                row: cell.row,
                col: cell.col,
                row_span: cell.row_span.max(1),
                col_span: cell.col_span.max(1),
                kind: "diagram_preflop",
                label: cell.label.clone(),
                text: None,
                stat_id: Some(sid),
                filter_id: Some(*filter_id),
                expression_id: None,
                metric,
                style: cell.style.clone(),
                assigned_popup_id: cell.assigned_popup_id,
                inspectable,
            }
        }
        ImportedCellKind::Badge { name, text, .. } => PopupCellDto {
            cell_id,
            panel_idx: cell.panel_idx,
            row: cell.row,
            col: cell.col,
            row_span: cell.row_span.max(1),
            col_span: cell.col_span.max(1),
            kind: "badge",
            label: Some(name.clone()),
            text: text.clone().or_else(|| Some(name.clone())),
            stat_id: None,
            filter_id: None,
            expression_id: None,
            metric,
            style: cell.style.clone(),
            assigned_popup_id: cell.assigned_popup_id,
            inspectable: false,
        },
        ImportedCellKind::HandsCounter { filter_id } => {
            let sid = if *filter_id == 0 {
                "HANDS".to_string()
            } else {
                h2n_filter_stat_id(*filter_id)
            };
            let inspectable = registry.get(&sid).is_some();
            PopupCellDto {
                cell_id,
                panel_idx: cell.panel_idx,
                row: cell.row,
                col: cell.col,
                row_span: cell.row_span.max(1),
                col_span: cell.col_span.max(1),
                kind: "hands_counter",
                label: cell.label.clone().or_else(|| Some("Hands".into())),
                text: None,
                stat_id: Some(sid),
                filter_id: if *filter_id == 0 { None } else { Some(*filter_id) },
                expression_id: None,
                metric: "count",
                style: cell.style.clone(),
                assigned_popup_id: cell.assigned_popup_id,
                inspectable,
            }
        }
        ImportedCellKind::SystemStat { system_kind } => PopupCellDto {
            cell_id,
            panel_idx: cell.panel_idx,
            row: cell.row,
            col: cell.col,
            row_span: cell.row_span.max(1),
            col_span: cell.col_span.max(1),
            kind: "system",
            label: cell.label.clone().or_else(|| Some(format!("{system_kind:?}"))),
            text: Some(format!("{system_kind:?}")),
            stat_id: None,
            filter_id: None,
            expression_id: None,
            metric,
            style: cell.style.clone(),
            assigned_popup_id: cell.assigned_popup_id,
            inspectable: false,
        },
        ImportedCellKind::NotesIcon => PopupCellDto {
            cell_id,
            panel_idx: cell.panel_idx,
            row: cell.row,
            col: cell.col,
            row_span: cell.row_span.max(1),
            col_span: cell.col_span.max(1),
            kind: "notes",
            label: Some("Notes".into()),
            text: None,
            stat_id: None,
            filter_id: None,
            expression_id: None,
            metric,
            style: cell.style.clone(),
            assigned_popup_id: cell.assigned_popup_id,
            inspectable: false,
        },
    };
    dto.panel_idx = cell.panel_idx;
    dto
}

pub async fn get_popup(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_id): AxumPath<i64>,
) -> ApiResult<Json<PopupDetailResponse>> {
    let state_cl = state.clone();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<PopupDetailResponse> {
        let cached = state_cl.load_cached_popup(popup_id)?;
        let theme: serde_json::Value =
            serde_json::from_str(&cached.theme_json).unwrap_or_else(|_| serde_json::json!({}));
        let pages: Vec<PopupPageDto> = cached
            .popup
            .pages
            .iter()
            .map(|p| {
                let ids = page_cell_ids(p);
                let cells = p
                    .cells
                    .iter()
                    .zip(ids.into_iter())
                    .map(|(c, cid)| convert_cell_dto(cid, c, &cached.registry))
                    .collect();
                PopupPageDto {
                    id: strip_nul(&p.id),
                    title: strip_nul(&p.title),
                    path: strip_nul(&p.path),
                    tab_id: p.tab_id,
                    rows: p.rows,
                    cols: p.cols,
                    background: p.background.as_deref().map(strip_nul),
                    layout: p.layout.clone(),
                    panels: p.panels.clone(),
                    cells,
                }
            })
            .collect();

        Ok(PopupDetailResponse {
            popup_id: cached.popup_id,
            name: strip_nul(&cached.name),
            source: cached.source.clone(),
            is_hud: cached.popup.is_hud,
            was_encrypted: cached.popup.was_encrypted,
            tabs_placement: cached.popup.tabs_placement,
            group_tabs_placement: cached
                .popup
                .group_tabs_placement
                .iter()
                .map(|(k, v)| (strip_nul(k), *v))
                .collect(),
            tab_dividers_before: cached
                .popup
                .tab_dividers_before
                .iter()
                .map(|s| strip_nul(s))
                .collect(),
            theme,
            pages,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Deserialize, Default)]
pub struct RawPopupQuery {
    #[serde(default)]
    pub slim: Option<String>,
}

#[derive(Serialize)]
pub struct RawPopupResponse {
    pub popup_id: i64,
    pub name: String,
    pub source: String,
    pub theme: serde_json::Value,
    pub popup: ImportedPopup,
    pub has_embedded_h2n_defs: bool,
}

pub async fn get_popup_raw(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_id): AxumPath<i64>,
    Query(q): Query<RawPopupQuery>,
) -> ApiResult<Json<RawPopupResponse>> {
    let state_cl = state.clone();
    let slim = !matches!(
        q.slim
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("0" | "false" | "no" | "off")
    );
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<RawPopupResponse> {
        state_cl.sync_external_config_changes();
        let rec = {
            let cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.get_popup(popup_id)?
                .ok_or_else(|| ApiError::not_found(format!("popup {popup_id} not found")))?
        };
        let mut popup: ImportedPopup = serde_json::from_str(&rec.layout_json)?;
        sanitize_imported_popup(&mut popup);
        let has_embedded_h2n_defs = !popup.filters.is_empty()
            || !popup.expressions.is_empty()
            || !popup.sub_popups.is_empty();
        if slim {
            popup.filters.clear();
            popup.expressions.clear();
            popup.sub_popups.clear();
        }
        let theme: serde_json::Value =
            serde_json::from_str(&rec.theme_json).unwrap_or_else(|_| serde_json::json!({}));
        Ok(RawPopupResponse {
            popup_id: rec.popup_id,
            name: strip_nul(&rec.name),
            source: rec.source,
            theme,
            popup,
            has_embedded_h2n_defs,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// Popup Stats Directory & Fast Search (`GET /api/popups/{id}/stats`)
// Designed for 7k–100k+ stat popups (Compare Matrix custom stat picker & agents).
// ============================================================================

#[derive(Deserialize, Default)]
pub struct ListPopupStatsQuery {
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub page_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
}

#[derive(Serialize)]
pub struct PopupStatPageDto {
    pub id: String,
    pub title: String,
    pub path: String,
    pub stat_count: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct PopupStatItemDto {
    pub stat_id: String,
    pub label: String,
    pub raw_label: String,
    pub kind: &'static str,
    pub page_id: String,
    pub page_title: String,
    pub cell_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_popup_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_popup_name: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CachedPopupSearchItem {
    pub item: PopupStatItemDto,
    pub page_path: String,
}

#[derive(Serialize)]
pub struct PopupStatsSearchResponse {
    pub popup_id: i64,
    pub popup_name: String,
    pub total_stats: usize,
    pub total_matching: usize,
    pub pages: Vec<PopupStatPageDto>,
    pub stats: Vec<PopupStatItemDto>,
}

#[derive(Deserialize, Default)]
pub struct GlobalPopupStatsSearchQuery {
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub exclude_popup_id: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
}

#[derive(Serialize)]
pub struct GlobalPopupStatsSearchResponse {
    pub total_matching: usize,
    pub stats: Vec<PopupStatItemDto>,
}

fn infer_popup_cell_stat_info(
    cell: &ImportedCell,
    registry: &StatRegistry,
) -> Option<(String, String, &'static str)> {
    match &cell.content {
        ImportedCellKind::FilterStat {
            filter_id,
            filter_name,
            resolved,
        } => {
            if !*resolved {
                return None;
            }
            let sid = h2n_filter_stat_id(*filter_id);
            if registry.get(&sid).is_none() {
                return None;
            }
            let raw = cell
                .label
                .as_deref()
                .or(filter_name.as_deref())
                .map(strip_nul)
                .unwrap_or_else(|| sid.clone());
            Some((sid, raw, "plain"))
        }
        ImportedCellKind::PostflopDiagram { filter_id, .. }
        | ImportedCellKind::PreflopDiagram { filter_id, .. } => {
            if *filter_id == 0 {
                return None;
            }
            let sid = h2n_filter_stat_id(*filter_id);
            let def = registry.get(&sid)?;
            if matches!(def, pd_stats::StatDef::Plain(p) if p.group == "h2n3_missing") {
                return None;
            }
            let reg_label = match def {
                pd_stats::StatDef::Plain(p) => p.label.as_str(),
                pd_stats::StatDef::Expression(e) => e.label.as_str(),
            };
            let raw = cell
                .label
                .as_deref()
                .map(strip_nul)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    if !reg_label.trim().is_empty() {
                        strip_nul(reg_label)
                    } else {
                        sid.clone()
                    }
                });
            Some((sid, raw, "plain"))
        }
        ImportedCellKind::ExpressionStat {
            expression_id,
            expression_name,
            resolved,
            ..
        } => {
            if !*resolved {
                return None;
            }
            let sid = h2n_expr_stat_id(*expression_id);
            if registry.get(&sid).is_none() {
                return None;
            }
            let raw = cell
                .label
                .as_deref()
                .or(expression_name.as_deref())
                .map(strip_nul)
                .unwrap_or_else(|| sid.clone());
            Some((sid, raw, "expression"))
        }
        ImportedCellKind::BoundStat {
            stat_key, display, ..
        } => {
            if registry.get(stat_key).is_none() {
                return None;
            }
            let raw = cell
                .label
                .as_deref()
                .or(display.as_deref())
                .map(strip_nul)
                .unwrap_or_else(|| stat_key.clone());
            let kind = match registry.get(stat_key) {
                Some(pd_stats::StatDef::Expression(_)) => "expression",
                _ => "plain",
            };
            Some((stat_key.clone(), raw, kind))
        }
        ImportedCellKind::HandsCounter { filter_id } => {
            let sid = if *filter_id == 0 {
                "HANDS".to_string()
            } else {
                h2n_filter_stat_id(*filter_id)
            };
            if registry.get(&sid).is_none() {
                return None;
            }
            let raw = cell
                .label
                .as_deref()
                .map(strip_nul)
                .unwrap_or_else(|| "Hands".to_string());
            Some((sid, raw, "plain"))
        }
        _ => None,
    }
}

fn build_human_popup_stat_label(
    page: &ImportedPage,
    cell: &ImportedCell,
    raw_label: &str,
    text_cells: &[(u32, u32, u32, String)],
) -> String {
    let mut best_left: Option<(u32, &str)> = None;
    let mut best_up: Option<(u32, &str)> = None;

    for (r, c, cspan, txt) in text_cells {
        if *r == cell.row && *c < cell.col {
            let dist = cell.col - (*c + (*cspan).saturating_sub(1)).min(cell.col);
            if dist <= 10 && best_left.is_none_or(|(bd, _)| dist < bd) {
                best_left = Some((dist, txt.as_str()));
            }
        }
        if *r < cell.row && *c <= cell.col && cell.col < *c + (*cspan).max(1) {
            let dist = cell.row - *r;
            if dist <= 16 && best_up.is_none_or(|(bd, _)| dist < bd) {
                best_up = Some((dist, txt.as_str()));
            }
        }
    }

    let clean_raw = raw_label.trim();
    let is_noisy_raw = clean_raw.is_empty()
        || clean_raw.starts_with('^')
        || clean_raw.starts_with("h2n_")
        || clean_raw.len() <= 2;

    match (best_left, best_up) {
        (Some((_, l)), Some((_, u))) if !l.eq_ignore_ascii_case(u) => format!("{l} · {u}"),
        (Some((_, l)), _) => {
            if !is_noisy_raw && !clean_raw.eq_ignore_ascii_case(l) {
                format!("{l} ({clean_raw})")
            } else {
                l.to_string()
            }
        }
        (None, Some((_, u))) => {
            if !is_noisy_raw && !clean_raw.eq_ignore_ascii_case(u) {
                format!("{u} · {clean_raw}")
            } else {
                u.to_string()
            }
        }
        (None, None) => {
            if !clean_raw.is_empty() {
                clean_raw.to_string()
            } else {
                strip_nul(&page.title)
            }
        }
    }
}

const H2N_DEFS_PAGE_ID: &str = "__h2n_defs__";
const H2N_DEFS_PAGE_TITLE: &str = "H2N3 формулы и фильтры";

fn popup_stat_formula(cached: &CachedPopup, stat_id: &str) -> Option<String> {
    if let Some((_, eid)) = parse_h2n_prefixed_stat_id(stat_id).filter(|(is_f, _)| !matches!(*is_f, Some(true))) {
        if let Some(ex) = cached.popup.expressions.get(&eid) {
            let f = strip_nul(&ex.expression.formula);
            if !f.trim().is_empty() {
                return Some(f);
            }
        }
    }
    if let Some(pd_stats::StatDef::Expression(ex)) = cached.registry.get(stat_id) {
        if !ex.formula.trim().is_empty() {
            return Some(ex.formula.clone());
        }
    }
    None
}

fn h2n_numeric_id_str(stat_id: &str) -> Option<String> {
    parse_h2n_prefixed_stat_id(stat_id).map(|(_, id)| id.to_string())
}

fn strip_numeric_hash_prefix(tok: &str) -> &str {
    let trimmed = tok.trim();
    if let Some(rest) = trimmed.strip_prefix('#') {
        let digits = rest.strip_prefix('-').unwrap_or(rest);
        if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
            return rest;
        }
    }
    trimmed
}

fn normalize_popup_search_query(raw: &str) -> String {
    raw.split_whitespace()
        .map(|tok| strip_numeric_hash_prefix(tok))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn matches_popup_stat_query(
    tokens: Option<&[String]>,
    human_label: &str,
    raw_label: &str,
    stat_id: &str,
    formula: Option<&str>,
    page_title: &str,
    page_path: &str,
    popup_name: Option<&str>,
) -> bool {
    let Some(toks) = tokens else {
        return true;
    };
    let mut hay = format!(
        "{} {} {} {} {} {}",
        human_label.to_lowercase(),
        raw_label.to_lowercase(),
        stat_id.to_lowercase(),
        h2n_numeric_id_str(stat_id).unwrap_or_default(),
        page_title.to_lowercase(),
        page_path.to_lowercase(),
    );
    if let Some(f) = formula {
        hay.push(' ');
        hay.push_str(&f.to_lowercase());
    }
    if let Some(pn) = popup_name {
        hay.push(' ');
        hay.push_str(&pn.to_lowercase());
    }
    toks.iter()
        .map(|tok| strip_numeric_hash_prefix(tok))
        .all(|tok| hay.contains(tok))
}

fn popup_stat_relevance_tier(item: &PopupStatItemDto, q_norm: &str) -> u8 {
    let q_clean = normalize_popup_search_query(q_norm);
    let q_eff = q_clean.as_str();
    let sid_low = item.stat_id.to_lowercase();
    let num_id = h2n_numeric_id_str(&item.stat_id).unwrap_or_default();
    let lbl_low = item.label.to_lowercase();
    let raw_low = item.raw_label.to_lowercase();
    let is_placed = !item.cell_id.is_empty();

    if sid_low == q_eff || (!num_id.is_empty() && num_id == q_eff) {
        return 0;
    }
    if sid_low.starts_with(q_eff)
        || sid_low.contains(q_eff)
        || (!num_id.is_empty() && num_id.contains(q_eff))
    {
        return 1;
    }
    if lbl_low == q_eff || raw_low == q_eff {
        return 2;
    }
    if lbl_low.starts_with(q_eff) || raw_low.starts_with(q_eff) {
        return if is_placed { 3 } else { 4 };
    }
    let tokens_in_name = q_eff
        .split_whitespace()
        .all(|t| lbl_low.contains(t) || raw_low.contains(t) || sid_low.contains(t));
    if tokens_in_name {
        return if is_placed { 5 } else { 6 };
    }
    if is_placed { 7 } else { 8 }
}

fn collect_popup_stats_for_cached(
    cached: &CachedPopup,
    q_norm: Option<&str>,
    page_filter: Option<&str>,
    attach_source: bool,
) -> (Vec<PopupStatPageDto>, Vec<PopupStatItemDto>, usize) {
    collect_popup_stats_for_cached_inner(cached, q_norm, page_filter, attach_source)
        .map_items()
}

trait MapSearchItems {
    fn map_items(self) -> (Vec<PopupStatPageDto>, Vec<PopupStatItemDto>, usize);
}

impl MapSearchItems for (Vec<PopupStatPageDto>, Vec<CachedPopupSearchItem>, usize) {
    fn map_items(self) -> (Vec<PopupStatPageDto>, Vec<PopupStatItemDto>, usize) {
        (
            self.0,
            self.1.into_iter().map(|entry| entry.item).collect(),
            self.2,
        )
    }
}

fn collect_popup_stats_for_cached_inner(
    cached: &CachedPopup,
    q_norm: Option<&str>,
    page_filter: Option<&str>,
    attach_source: bool,
) -> (Vec<PopupStatPageDto>, Vec<CachedPopupSearchItem>, usize) {
    let tokens: Option<Vec<String>> = q_norm.map(|q| {
        q.split_whitespace()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    });
    let tokens_ref = tokens.as_deref();
    let filter_by_page = page_filter.is_some();
    let popup_name_opt = if attach_source {
        Some(strip_nul(&cached.name))
    } else {
        None
    };

    let mut pages_out = Vec::with_capacity(cached.popup.pages.len() + 1);
    let mut all_unique_stats: HashSet<String> = HashSet::new();
    let mut placed_any_page_lower: HashSet<String> = HashSet::new();
    let mut matching: Vec<CachedPopupSearchItem> = Vec::new();
    let mut seen_out: HashSet<(String, String)> = HashSet::new();
    let mut seen_global_stat: HashSet<String> = HashSet::new();

    for page in &cached.popup.pages {
        let pid = strip_nul(&page.id);
        let ptitle = strip_nul(&page.title);
        let ppath = strip_nul(&page.path);
        let mut page_unique: HashSet<String> = HashSet::new();

        let is_target_page = page_filter.is_none_or(|pf| pf == pid);
        let text_cells: Vec<(u32, u32, u32, String)> = if is_target_page {
            page.cells
                .iter()
                .filter_map(|c| match &c.content {
                    ImportedCellKind::Text {
                        text,
                        text_kind: TextCellKind::Plain,
                    } => {
                        let t = strip_nul(text).trim().to_string();
                        if t.is_empty() {
                            None
                        } else {
                            Some((c.row, c.col, c.col_span.max(1), t))
                        }
                    }
                    _ => None,
                })
                .collect()
        } else {
            Vec::new()
        };

        let ids = if is_target_page {
            page_cell_ids(page)
        } else {
            Vec::new()
        };

        for (idx, cell) in page.cells.iter().enumerate() {
            let Some((stat_id, raw_label, kind)) =
                infer_popup_cell_stat_info(cell, &cached.registry)
            else {
                continue;
            };
            let stat_id_low = stat_id.to_lowercase();
            placed_any_page_lower.insert(stat_id_low.clone());
            page_unique.insert(stat_id.clone());
            all_unique_stats.insert(stat_id_low.clone());

            if !is_target_page {
                continue;
            }
            if filter_by_page {
                if !seen_out.insert((pid.clone(), stat_id_low)) {
                    continue;
                }
            } else if !seen_global_stat.insert(stat_id_low) {
                continue;
            }

            let human_label = build_human_popup_stat_label(page, cell, &raw_label, &text_cells);
            let formula = popup_stat_formula(cached, &stat_id);

            if !matches_popup_stat_query(
                tokens_ref,
                &human_label,
                &raw_label,
                &stat_id,
                formula.as_deref(),
                &ptitle,
                &ppath,
                popup_name_opt.as_deref(),
            ) {
                continue;
            }

            let cell_id = ids
                .get(idx)
                .cloned()
                .unwrap_or_else(|| format!("{pid}:{}:{}", cell.row, cell.col));
            matching.push(CachedPopupSearchItem {
                item: PopupStatItemDto {
                    stat_id,
                    label: human_label,
                    raw_label,
                    kind,
                    page_id: pid.clone(),
                    page_title: ptitle.clone(),
                    cell_id,
                    formula,
                    source_popup_id: if attach_source {
                        Some(cached.popup_id)
                    } else {
                        None
                    },
                    source_popup_name: popup_name_opt.clone(),
                },
                page_path: ppath.clone(),
            });
        }

        pages_out.push(PopupStatPageDto {
            id: pid,
            title: ptitle,
            path: ppath,
            stat_count: page_unique.len(),
        });
    }

    // Also index ALL unplaced H2N3 filter & expression definitions stored inside `popup.filters` /
    // `popup.expressions` (filters referenced inside expressions or not placed directly onto cells).
    let include_unplaced_defs = page_filter.is_none_or(|pf| pf == H2N_DEFS_PAGE_ID);
    let mut unplaced_defs_count = 0usize;

    for (&fid, filter) in &cached.popup.filters {
        let stat_id = h2n_filter_stat_id(fid);
        let stat_id_low = stat_id.to_lowercase();
        let Some(pd_stats::StatDef::Plain(p)) = cached.registry.get(&stat_id) else {
            continue;
        };
        if p.group == "h2n3_missing" {
            continue;
        }
        if placed_any_page_lower.contains(&stat_id_low) {
            continue;
        }
        all_unique_stats.insert(stat_id_low.clone());
        unplaced_defs_count += 1;

        if !include_unplaced_defs || !seen_global_stat.insert(stat_id_low) {
            continue;
        }

        let raw_name = strip_nul(&filter.header.name);
        let raw_trimmed = raw_name.trim().to_string();
        let label = if raw_trimmed.is_empty() {
            stat_id.clone()
        } else {
            raw_trimmed.clone()
        };
        if !matches_popup_stat_query(
            tokens_ref,
            &label,
            &raw_trimmed,
            &stat_id,
            None,
            H2N_DEFS_PAGE_TITLE,
            "",
            popup_name_opt.as_deref(),
        ) {
            continue;
        }
        matching.push(CachedPopupSearchItem {
            item: PopupStatItemDto {
                stat_id,
                label,
                raw_label: raw_trimmed,
                kind: "plain",
                page_id: H2N_DEFS_PAGE_ID.to_string(),
                page_title: H2N_DEFS_PAGE_TITLE.to_string(),
                cell_id: String::new(),
                formula: None,
                source_popup_id: if attach_source {
                    Some(cached.popup_id)
                } else {
                    None
                },
                source_popup_name: popup_name_opt.clone(),
            },
            page_path: String::new(),
        });
    }

    for (&eid, expr) in &cached.popup.expressions {
        let stat_id = h2n_expr_stat_id(eid);
        let stat_id_low = stat_id.to_lowercase();
        let Some(expr_def) = cached.registry.get(&stat_id) else {
            continue;
        };
        if matches!(expr_def, pd_stats::StatDef::Plain(p) if p.group == "h2n3_missing") {
            continue;
        }
        if placed_any_page_lower.contains(&stat_id_low) {
            continue;
        }
        all_unique_stats.insert(stat_id_low.clone());
        unplaced_defs_count += 1;

        if !include_unplaced_defs || !seen_global_stat.insert(stat_id_low) {
            continue;
        }

        let raw_name = strip_nul(&expr.header.name);
        let raw_trimmed = raw_name.trim().to_string();
        let label = if raw_trimmed.is_empty() {
            stat_id.clone()
        } else {
            raw_trimmed.clone()
        };
        let formula = {
            let f = strip_nul(&expr.expression.formula);
            if f.trim().is_empty() {
                None
            } else {
                Some(f)
            }
        };
        if !matches_popup_stat_query(
            tokens_ref,
            &label,
            &raw_trimmed,
            &stat_id,
            formula.as_deref(),
            H2N_DEFS_PAGE_TITLE,
            "",
            popup_name_opt.as_deref(),
        ) {
            continue;
        }
        matching.push(CachedPopupSearchItem {
            item: PopupStatItemDto {
                stat_id,
                label,
                raw_label: raw_trimmed,
                kind: "expression",
                page_id: H2N_DEFS_PAGE_ID.to_string(),
                page_title: H2N_DEFS_PAGE_TITLE.to_string(),
                cell_id: String::new(),
                formula,
                source_popup_id: if attach_source {
                    Some(cached.popup_id)
                } else {
                    None
                },
                source_popup_name: popup_name_opt.clone(),
            },
            page_path: String::new(),
        });
    }

    if unplaced_defs_count > 0 {
        pages_out.push(PopupStatPageDto {
            id: H2N_DEFS_PAGE_ID.to_string(),
            title: H2N_DEFS_PAGE_TITLE.to_string(),
            path: String::new(),
            stat_count: unplaced_defs_count,
        });
    }

    (pages_out, matching, all_unique_stats.len())
}

pub async fn list_popup_stats(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_id): AxumPath<i64>,
    Query(q): Query<ListPopupStatsQuery>,
) -> ApiResult<Json<PopupStatsSearchResponse>> {
    let state_cl = state.clone();
    let q_norm = q
        .q
        .as_deref()
        .map(normalize_popup_search_query)
        .filter(|s| !s.is_empty());
    let page_filter = q
        .page_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let offset = q.offset.unwrap_or(0);

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<PopupStatsSearchResponse> {
        let cached = state_cl.load_cached_popup(popup_id)?;
        let (pages_out, mut matching, total_stats) = collect_popup_stats_for_cached(
            &cached,
            q_norm.as_deref(),
            page_filter.as_deref(),
            false,
        );
        if let Some(ref qn) = q_norm {
            matching.sort_by_key(|item| popup_stat_relevance_tier(item, qn));
        }

        let total_matching = matching.len();
        let stats: Vec<PopupStatItemDto> = matching
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect();

        Ok(PopupStatsSearchResponse {
            popup_id: cached.popup_id,
            popup_name: strip_nul(&cached.name),
            total_stats,
            total_matching,
            pages: pages_out,
            stats,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

fn load_cached_search_items_for_popup(
    state: &AppState,
    popup_id: i64,
    updated_at: i64,
) -> Option<Arc<Vec<CachedPopupSearchItem>>> {
    let start_epoch = state.cache_epoch.load(std::sync::atomic::Ordering::Acquire);
    if let Ok(sc) = state.popup_search_stats_cache.lock() {
        if let Some((cached_ts, items)) = sc.get(&popup_id) {
            if *cached_ts == updated_at {
                return Some(items.clone());
            }
        }
    }
    let cached = state.load_popup_without_eviction(popup_id).ok()?;
    let (_, items, _) = collect_popup_stats_for_cached_inner(&cached, None, None, true);
    let items_arc = Arc::new(items);
    if state.cache_epoch.load(std::sync::atomic::Ordering::Acquire) == start_epoch {
        if let Ok(mut sc) = state.popup_search_stats_cache.lock() {
            sc.insert(popup_id, (cached.updated_at, items_arc.clone()));
        }
    }
    Some(items_arc)
}

pub async fn search_all_popup_stats(
    State(state): State<Arc<AppState>>,
    Query(q): Query<GlobalPopupStatsSearchQuery>,
) -> ApiResult<Json<GlobalPopupStatsSearchResponse>> {
    let state_cl = state.clone();
    let q_norm = q
        .q
        .as_deref()
        .map(normalize_popup_search_query)
        .filter(|s| !s.is_empty());
    let exclude_popup_id = q.exclude_popup_id;
    let limit = q.limit.unwrap_or(80).clamp(1, 300);
    let offset = q.offset.unwrap_or(0);

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<GlobalPopupStatsSearchResponse> {
        state_cl.sync_external_config_changes();
        let summaries = {
            let cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.list_popup_summaries()?
        };

        let tokens: Option<Vec<String>> = q_norm.as_deref().map(|qn| {
            qn.split_whitespace()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        });
        let tokens_ref = tokens.as_deref();

        let mut deduped: Vec<PopupStatItemDto> = Vec::new();
        let mut by_stat_lower: HashMap<String, usize> = HashMap::new();

        for s in summaries {
            if exclude_popup_id == Some(s.popup_id) {
                continue;
            }
            let Some(entries) =
                load_cached_search_items_for_popup(&state_cl, s.popup_id, s.updated_at)
            else {
                continue;
            };
            for entry in entries.iter() {
                let item = &entry.item;
                if !matches_popup_stat_query(
                    tokens_ref,
                    &item.label,
                    &item.raw_label,
                    &item.stat_id,
                    item.formula.as_deref(),
                    &item.page_title,
                    &entry.page_path,
                    item.source_popup_name.as_deref(),
                ) {
                    continue;
                }
                let k = item.stat_id.to_lowercase();
                if let Some(&idx) = by_stat_lower.get(&k) {
                    if deduped[idx].cell_id.is_empty() && !item.cell_id.is_empty() {
                        deduped[idx] = item.clone();
                    }
                } else {
                    by_stat_lower.insert(k, deduped.len());
                    deduped.push(item.clone());
                }
            }
        }

        if let Some(ref qn) = q_norm {
            deduped.sort_by_key(|item| popup_stat_relevance_tier(item, qn));
        }

        let total_matching = deduped.len();
        let stats: Vec<PopupStatItemDto> = deduped
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect();

        Ok(GlobalPopupStatsSearchResponse {
            total_matching,
            stats,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// Popup Evaluate (`POST /api/popups/{id}/evaluate`)
// ============================================================================

#[derive(Deserialize, Default)]
pub struct EvaluatePopupRequest {
    #[serde(default)]
    pub subject: SubjectSpec,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub page_ids: Option<Vec<String>>,
    #[serde(default)]
    pub client_scope: Option<String>,
}

pub(crate) fn extract_client_scope(
    req_scope: Option<&str>,
    headers: Option<&HeaderMap>,
) -> Option<String> {
    if let Some(raw) = req_scope {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.chars().take(128).collect());
        }
    }
    let headers = headers?;
    for name in ["x-h2n5-client-id", "x-h2n5-window-id"] {
        if let Some(val) = headers.get(name).and_then(|v| v.to_str().ok()) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.chars().take(128).collect());
            }
        }
    }
    None
}

#[derive(Clone, Debug, Serialize)]
pub struct EvaluatedCellDto {
    pub stat_id: Option<String>,
    pub actions: u64,
    pub opps: u64,
    pub value: Option<f64>,
    pub pct: Option<f64>,
    pub display: String,
    pub no_data: bool,
    pub min_sample: u64,
    pub below_min_sample: bool,
    pub color: Option<String>,
    pub net_bb_total: f64,
    pub ev_net_bb_total: Option<f64>,
    pub ev_from_node_bb_total: Option<f64>,
    pub ev_from_node_bb_per_action: Option<f64>,
    pub net_from_node_bb_total: f64,
    pub net_from_node_bb_per_action: Option<f64>,
    pub bb_per_100: Option<f64>,
    pub ev_bb_per_100: Option<f64>,
    pub inspectable: bool,
}

#[derive(Clone, Serialize)]
pub struct EvaluatePopupResponse {
    pub popup_id: i64,
    pub eval_ms: f64,
    pub subject_label: String,
    pub total_hands: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unique_hands: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_hands: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ev_backfill_pending: bool,
    pub cells: BTreeMap<String, EvaluatedCellDto>,
}

fn match_color_band(ranges: &[ResolvedColorBand], value: Option<f64>) -> Option<String> {
    let v = value?;
    if !v.is_finite() {
        return None;
    }
    for band in ranges {
        let lo_ok = band.from.is_none_or(|lo| v >= lo);
        let hi_ok = band.to.is_none_or(|hi| v <= hi);
        if lo_ok && hi_ok {
            return Some(band.fg.clone());
        }
    }
    None
}

fn format_cell_value(value: Option<f64>, metric: &str, decimals: usize, _omit_unit: bool) -> String {
    let Some(v) = value.filter(|x| x.is_finite()) else {
        return "--".to_string();
    };
    match metric {
        "count" => {
            if v.abs() >= 1_000_000.0 {
                let s = format!("{:.1}", v / 1_000_000.0);
                format!("{}M", s.strip_suffix(".0").unwrap_or(&s))
            } else if v.abs() >= 10_000.0 {
                format!("{}k", (v / 1000.0).round() as i64)
            } else {
                format!("{v:.0}")
            }
        }
        "h2n_expr" => {
            if v.abs() >= 1_000_000.0 {
                let s = format!("{:.1}", v / 1_000_000.0);
                format!("{}M", s.strip_suffix(".0").unwrap_or(&s))
            } else if v.abs() >= 10_000.0 {
                format!("{}k", (v / 1000.0).round() as i64)
            } else {
                let raw = format!("{v:.decimals$}");
                let trimmed = if decimals > 0 && raw.contains('.') {
                    raw.trim_end_matches('0').trim_end_matches('.')
                } else {
                    raw.as_str()
                };
                if trimmed == "-0" {
                    "0".to_string()
                } else {
                    trimmed.to_string()
                }
            }
        }
        // Real Hand2Note convention: frequency cells NEVER waste width on a trailing `%` sign!
        "frequency_pct" => format!("{v:.decimals$}"),
        _ => format!("{v:.decimals$}"),
    }
}

pub(crate) fn collect_popup_stat_ids(
    cached: &CachedPopup,
    page_filter: Option<&HashSet<String>>,
) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut push_if_registered = |sid: &str| {
        let key = sid.to_ascii_lowercase();
        if cached.registry.get(sid).is_some() && seen.insert(key) {
            ids.push(sid.to_string());
        }
    };

    for page in &cached.popup.pages {
        if let Some(pf) = page_filter {
            if !pf.contains(&page.id) {
                continue;
            }
        }
        for cell in &page.cells {
            match &cell.content {
                ImportedCellKind::BoundStat { stat_key, .. } => {
                    push_if_registered(stat_key);
                    if cell.style.min_sample.is_some()
                        && matches!(cached.registry.get(stat_key), Some(StatDef::Expression(_)))
                    {
                        if let Ok(deps) = cached.registry.resolve_plain_dependencies(stat_key) {
                            for dep in deps {
                                push_if_registered(&dep);
                            }
                        }
                    }
                }
                ImportedCellKind::FilterStat { filter_id, .. }
                | ImportedCellKind::PostflopDiagram { filter_id, .. }
                | ImportedCellKind::PreflopDiagram { filter_id, .. } => {
                    push_if_registered(&h2n_filter_stat_id(*filter_id));
                }
                ImportedCellKind::ExpressionStat { expression_id, .. } => {
                    push_if_registered(&h2n_expr_stat_id(*expression_id));
                }
                ImportedCellKind::HandsCounter { filter_id } => {
                    if *filter_id == 0 {
                        push_if_registered("HANDS");
                    } else {
                        push_if_registered(&h2n_filter_stat_id(*filter_id));
                    }
                }
                ImportedCellKind::Text {
                    text_kind: TextCellKind::CashWinRate,
                    ..
                } => {
                    push_if_registered("BB_PER_100");
                }
                ImportedCellKind::Derived { spec } => match spec {
                    pd_h2n::DerivedCellSpec::Argmin { binds, .. }
                    | pd_h2n::DerivedCellSpec::Sum { binds } => {
                        for b in binds {
                            push_if_registered(b);
                        }
                    }
                    pd_h2n::DerivedCellSpec::Score { terms, .. } => {
                        for t in terms {
                            for b in &t.binds {
                                push_if_registered(b);
                            }
                            if let Some(ref p) = t.presence {
                                push_if_registered(p);
                            }
                        }
                    }
                },
                _ => {}
            }
            if let Some(dep_id) = cell.color_ranges_dependency_id {
                let fid = h2n_filter_stat_id(dep_id);
                if cached.registry.get(&fid).is_some() {
                    push_if_registered(&fid);
                } else {
                    push_if_registered(&h2n_expr_stat_id(dep_id));
                }
            }
        }
    }
    ids
}

fn evaluate_popup_cells(
    cached: &CachedPopup,
    results: &HashMap<String, StatResult>,
    page_filter: Option<&HashSet<String>>,
    ev_backfill_pending: bool,
) -> BTreeMap<String, EvaluatedCellDto> {
    let mut results_ci: HashMap<String, &StatResult> = HashMap::with_capacity(results.len());
    for (k, v) in results {
        results_ci.insert(k.to_ascii_lowercase(), v);
    }

    let mut out = BTreeMap::new();
    for page in &cached.popup.pages {
        if let Some(pf) = page_filter {
            if !pf.contains(&page.id) {
                continue;
            }
        }
        let ids = page_cell_ids(page);
        for (cell, cid) in page.cells.iter().zip(ids.into_iter()) {
            let metric = cell_metric_str(cell, &cached.registry);
            let decimals = cell.style.decimals.unwrap_or(match metric {
                "count" => 0,
                "bb_per_100" | "ev_bb_per_100" | "ev_bb_per_case" => 2,
                _ => 1,
            }) as usize;
            let min_sample = cell.style.min_sample;

            match &cell.content {
                ImportedCellKind::BoundStat {
                    stat_key, omit_unit, ..
                } => {
                    let res = results_ci.get(&stat_key.to_ascii_lowercase()).copied();
                    let mut dto = build_eval_cell_from_result(
                        Some(stat_key.clone()),
                        res,
                        metric,
                        decimals,
                        *omit_unit,
                        min_sample,
                        &cell.style.color_ranges,
                        None,
                        true,
                        ev_backfill_pending,
                    );
                    if let Some(ms) = min_sample {
                        if matches!(cached.registry.get(stat_key), Some(StatDef::Expression(_))) {
                            if let Ok(deps) = cached.registry.resolve_plain_dependencies(stat_key) {
                                let min_dep_opps = deps
                                    .iter()
                                    .filter_map(|dep| results_ci.get(&dep.to_ascii_lowercase()))
                                    .map(|r| r.opps)
                                    .min();
                                if min_dep_opps.is_some_and(|o| o < ms) {
                                    dto.below_min_sample = true;
                                }
                            }
                        }
                    }
                    out.insert(cid, dto);
                }
                ImportedCellKind::FilterStat { filter_id, .. }
                | ImportedCellKind::PostflopDiagram { filter_id, .. }
                | ImportedCellKind::PreflopDiagram { filter_id, .. } => {
                    let sid = h2n_filter_stat_id(*filter_id);
                    let res = results_ci.get(&sid.to_ascii_lowercase()).copied();
                    let dep_val = cell
                        .color_ranges_dependency_id
                        .and_then(|did| {
                            results_ci
                                .get(&h2n_filter_stat_id(did).to_ascii_lowercase())
                                .or_else(|| results_ci.get(&h2n_expr_stat_id(did).to_ascii_lowercase()))
                        })
                        .and_then(|r| r.value);
                    let is_inspectable = cached.registry.get(&sid).is_some()
                        && match &cell.content {
                            ImportedCellKind::FilterStat { resolved: r, .. } => *r,
                            _ => true,
                        };
                    out.insert(
                        cid,
                        build_eval_cell_from_result(
                            Some(sid),
                            res,
                            "frequency_pct",
                            decimals,
                            false,
                            min_sample,
                            &cell.style.color_ranges,
                            dep_val,
                            is_inspectable,
                            ev_backfill_pending,
                        ),
                    );
                }
                ImportedCellKind::ExpressionStat {
                    expression_id,
                    resolved,
                    ..
                } => {
                    let sid = h2n_expr_stat_id(*expression_id);
                    let res = results_ci.get(&sid.to_ascii_lowercase()).copied();
                    let dep_val = cell
                        .color_ranges_dependency_id
                        .and_then(|did| {
                            results_ci
                                .get(&h2n_filter_stat_id(did).to_ascii_lowercase())
                                .or_else(|| results_ci.get(&h2n_expr_stat_id(did).to_ascii_lowercase()))
                        })
                        .and_then(|r| r.value);
                    let is_inspectable = *resolved && cached.registry.get(&sid).is_some();
                    let expr_metric = if cell.style.decimals.is_none() {
                        "h2n_expr"
                    } else {
                        "raw_number"
                    };
                    out.insert(
                        cid,
                        build_eval_cell_from_result(
                            Some(sid),
                            res,
                            expr_metric,
                            decimals,
                            true,
                            min_sample,
                            &cell.style.color_ranges,
                            dep_val,
                            is_inspectable,
                            ev_backfill_pending,
                        ),
                    );
                }
                ImportedCellKind::HandsCounter { filter_id } => {
                    let sid = if *filter_id == 0 {
                        "HANDS".to_string()
                    } else {
                        h2n_filter_stat_id(*filter_id)
                    };
                    let res = results_ci.get(&sid.to_ascii_lowercase()).copied();
                    let count_val = res.map(|r| r.actions as f64);
                    let opps = res.map_or(0, |r| r.opps);
                    let actions = res.map_or(0, |r| r.actions);
                    let no_data = opps == 0;
                    out.insert(
                        cid,
                        EvaluatedCellDto {
                            stat_id: Some(sid),
                            actions,
                            opps,
                            value: if no_data { None } else { count_val },
                            pct: None,
                            display: if no_data {
                                "--".to_string()
                            } else {
                                format_cell_value(count_val, "count", 0, true)
                            },
                            no_data,
                            min_sample: min_sample.unwrap_or(0),
                            below_min_sample: min_sample.is_some_and(|ms| opps < ms),
                            color: None,
                            net_bb_total: res.map_or(0.0, |r| r.net_bb_total),
                            ev_net_bb_total: if ev_backfill_pending {
                                None
                            } else {
                                Some(res.map_or(0.0, |r| r.ev_net_bb_total))
                            },
                            ev_from_node_bb_total: if ev_backfill_pending {
                                None
                            } else {
                                Some(res.map_or(0.0, |r| r.ev_from_node_bb_total))
                            },
                            ev_from_node_bb_per_action: None,
                            net_from_node_bb_total: res.map_or(0.0, |r| r.net_from_node_bb_total),
                            net_from_node_bb_per_action: None,
                            bb_per_100: None,
                            ev_bb_per_100: None,
                            inspectable: true,
                        },
                    );
                }
                ImportedCellKind::Text {
                    text_kind: TextCellKind::CashWinRate,
                    ..
                } => {
                    let res = results_ci.get("bb_per_100").copied();
                    out.insert(
                        cid,
                        build_eval_cell_from_result(
                            Some("BB_PER_100".to_string()),
                            res,
                            "bb_per_100",
                            2,
                            false,
                            min_sample,
                            &cell.style.color_ranges,
                            None,
                            true,
                            ev_backfill_pending,
                        ),
                    );
                }
                ImportedCellKind::Derived { spec } => {
                    let val = evaluate_derived_cell(spec, |key| {
                        results_ci
                            .get(&key.to_ascii_lowercase())
                            .map(|r| (r.value, Some(r.opps)))
                    });
                    let no_data = val.is_none();
                    let color = match_color_band(&cell.style.color_ranges, val);
                    out.insert(
                        cid,
                        EvaluatedCellDto {
                            stat_id: None,
                            actions: 0,
                            opps: 0,
                            value: val,
                            pct: None,
                            display: format_cell_value(val, "raw_number", decimals, true),
                            no_data,
                            min_sample: min_sample.unwrap_or(0),
                            below_min_sample: no_data,
                            color,
                            net_bb_total: 0.0,
                            ev_net_bb_total: (!ev_backfill_pending).then_some(0.0),
                            ev_from_node_bb_total: (!ev_backfill_pending).then_some(0.0),
                            ev_from_node_bb_per_action: None,
                            net_from_node_bb_total: 0.0,
                            net_from_node_bb_per_action: None,
                            bb_per_100: None,
                            ev_bb_per_100: None,
                            inspectable: false,
                        },
                    );
                }
                _ => {}
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_eval_cell_from_result(
    stat_id: Option<String>,
    res: Option<&StatResult>,
    metric: &str,
    decimals: usize,
    omit_unit: bool,
    min_sample: Option<u64>,
    color_ranges: &[ResolvedColorBand],
    color_dep_val: Option<f64>,
    inspectable: bool,
    ev_backfill_pending: bool,
) -> EvaluatedCellDto {
    let Some(r) = res else {
        return EvaluatedCellDto {
            stat_id,
            actions: 0,
            opps: 0,
            value: None,
            pct: None,
            display: "--".to_string(),
            no_data: true,
            min_sample: min_sample.unwrap_or(0),
            below_min_sample: true,
            color: None,
            net_bb_total: 0.0,
            ev_net_bb_total: (!ev_backfill_pending).then_some(0.0),
            ev_from_node_bb_total: (!ev_backfill_pending).then_some(0.0),
            ev_from_node_bb_per_action: None,
            net_from_node_bb_total: 0.0,
            net_from_node_bb_per_action: None,
            bb_per_100: None,
            ev_bb_per_100: None,
            inspectable,
        };
    };

    let ev_pending = ev_backfill_pending || r.ev_pending;
    let ev_from_node_bb_per_action = if !ev_pending && r.actions > 0 {
        Some(r.ev_from_node_bb_total / (r.actions as f64))
    } else {
        None
    };
    let net_from_node_bb_per_action = if r.actions > 0 {
        Some(r.net_from_node_bb_total / (r.actions as f64))
    } else {
        None
    };
    let bb_per_100 = if r.actions > 0 {
        Some((r.net_bb_total / (r.actions as f64)) * 100.0)
    } else {
        None
    };
    let ev_bb_per_100 = if !ev_pending && r.actions > 0 {
        Some((r.ev_net_bb_total / (r.actions as f64)) * 100.0)
    } else {
        None
    };

    let expr_fallback = || (r.actions == 0 && r.opps == 0 && r.pct.is_none()).then_some(r.value).flatten();
    let selected_val = match metric {
        "count" => (r.actions > 0 || r.opps > 0)
            .then_some(r.actions as f64)
            .or_else(expr_fallback),
        "bb_per_100" => bb_per_100.or_else(expr_fallback),
        "ev_bb_per_100" => ev_bb_per_100.or_else(|| (!ev_pending).then(expr_fallback).flatten()),
        "ev_bb_per_case" => ev_from_node_bb_per_action,
        _ => r.value,
    };
    let no_data = selected_val.is_none() || (metric == "frequency_pct" && r.opps == 0);
    let value = if no_data { None } else { selected_val };
    let pct = if no_data { None } else { r.pct };
    let display = format_cell_value(value, metric, decimals, omit_unit);
    let is_expr_metric = matches!(metric, "h2n_expr" | "raw_number");
    let below_min_sample = no_data || (!is_expr_metric && min_sample.is_some_and(|ms| r.opps < ms));
    let color = if no_data {
        None
    } else {
        match_color_band(color_ranges, color_dep_val.or(value))
    };

    EvaluatedCellDto {
        stat_id,
        actions: r.actions,
        opps: r.opps,
        value,
        pct,
        display,
        no_data,
        min_sample: min_sample.unwrap_or(0),
        below_min_sample,
        color,
        net_bb_total: r.net_bb_total,
        ev_net_bb_total: (!ev_pending).then_some(r.ev_net_bb_total),
        ev_from_node_bb_total: (!ev_pending).then_some(r.ev_from_node_bb_total),
        ev_from_node_bb_per_action,
        net_from_node_bb_total: r.net_from_node_bb_total,
        net_from_node_bb_per_action,
        bb_per_100,
        ev_bb_per_100,
        inspectable,
    }
}

const MAX_O1_SUBJECT_PIDS: usize = 256;

#[inline]
fn fnv1a64_bytes(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x100000001b3);
    }
}

#[derive(Serialize)]
enum CompactSubjectCacheKey<'a> {
    SinglePlayer(u64),
    AliasList {
        name: &'a str,
        members: &'a [pd_stats::AliasMember],
    },
    AliasHash {
        name: &'a str,
        count: usize,
        hash: u64,
    },
    CohortHash {
        name: Option<&'a str>,
        count: usize,
        hash: u64,
    },
    AllPlayers,
    RoomFilter(&'a [pd_model::Room]),
}

fn compact_subject_cache_key(subject: &pd_stats::Subject) -> CompactSubjectCacheKey<'_> {
    match subject {
        pd_stats::Subject::SinglePlayer(pid) => CompactSubjectCacheKey::SinglePlayer(*pid),
        pd_stats::Subject::Alias { name, members } => {
            if members.len() <= 64 {
                CompactSubjectCacheKey::AliasList { name, members }
            } else {
                let mut h: u64 = 0xcbf29ce484222325;
                fnv1a64_bytes(&mut h, &(members.len() as u64).to_le_bytes());
                for m in members {
                    fnv1a64_bytes(&mut h, &m.player_id.to_le_bytes());
                    fnv1a64_bytes(
                        &mut h,
                        &[m.min_timestamp_utc.is_some() as u8],
                    );
                    fnv1a64_bytes(
                        &mut h,
                        &m.min_timestamp_utc.unwrap_or(0).to_le_bytes(),
                    );
                    fnv1a64_bytes(
                        &mut h,
                        &[m.max_timestamp_utc.is_some() as u8],
                    );
                    fnv1a64_bytes(
                        &mut h,
                        &m.max_timestamp_utc.unwrap_or(0).to_le_bytes(),
                    );
                }
                CompactSubjectCacheKey::AliasHash {
                    name,
                    count: members.len(),
                    hash: h,
                }
            }
        }
        pd_stats::Subject::Cohort { name, player_ids } => {
            let mut h: u64 = 0xcbf29ce484222325;
            fnv1a64_bytes(&mut h, &(player_ids.len() as u64).to_le_bytes());
            for &pid in player_ids {
                fnv1a64_bytes(&mut h, &pid.to_le_bytes());
            }
            CompactSubjectCacheKey::CohortHash {
                name: name.as_deref(),
                count: player_ids.len(),
                hash: h,
            }
        }
        pd_stats::Subject::AllPlayers => CompactSubjectCacheKey::AllPlayers,
        pd_stats::Subject::RoomFilter(rooms) => CompactSubjectCacheKey::RoomFilter(rooms),
    }
}

fn sum_player_hands_o1_batch(
    db: &pd_storage::Database,
    unique_pids: &[u64],
) -> ApiResult<Option<u64>> {
    if unique_pids.is_empty() {
        return Ok(Some(0));
    }
    if unique_pids.len() > MAX_O1_SUBJECT_PIDS {
        return Ok(None);
    }
    if !db.is_summary_dirty() && db.count_player_summaries()? > 0 {
        let map = db.get_player_summaries_batch(unique_pids)?;
        let sum = unique_pids
            .iter()
            .map(|pid| map.get(pid).map_or(0, |s| s.hands))
            .fold(0u64, |acc, h| acc.saturating_add(h));
        Ok(Some(sum))
    } else if db.tombstoned_uploads().is_empty() {
        let mut sum = 0u64;
        for &pid in unique_pids {
            sum = sum.saturating_add(db.try_player_hand_count(pid)?);
        }
        Ok(Some(sum))
    } else {
        Ok(None)
    }
}

fn exact_player_hands_o1(db: &pd_storage::Database, pid: u64) -> ApiResult<Option<u64>> {
    if !db.is_summary_dirty() && db.count_player_summaries()? > 0 {
        Ok(Some(db.get_player_summary(pid)?.map_or(0, |s| s.hands)))
    } else if db.tombstoned_uploads().is_empty() {
        Ok(Some(db.try_player_hand_count(pid)?))
    } else {
        Ok(None)
    }
}

fn exact_subject_hand_counts_o1(
    db: &pd_storage::Database,
    subject: &pd_stats::Subject,
) -> ApiResult<(Option<u64>, Option<u64>)> {
    match subject {
        pd_stats::Subject::SinglePlayer(pid) => {
            let ph = exact_player_hands_o1(db, *pid)?;
            Ok((ph, ph))
        }
        pd_stats::Subject::Alias { members, .. } => {
            if members.is_empty() {
                return Ok((Some(0), Some(0)));
            }
            if !members
                .iter()
                .all(|m| m.min_timestamp_utc.is_none() && m.max_timestamp_utc.is_none())
            {
                return Ok((None, None));
            }
            let mut seen = HashSet::with_capacity(members.len().min(MAX_O1_SUBJECT_PIDS));
            let mut unique_pids = Vec::with_capacity(members.len().min(MAX_O1_SUBJECT_PIDS));
            for m in members {
                if seen.insert(m.player_id) {
                    if unique_pids.len() >= MAX_O1_SUBJECT_PIDS {
                        return Ok((None, None));
                    }
                    unique_pids.push(m.player_id);
                }
            }
            Ok((sum_player_hands_o1_batch(db, &unique_pids)?, None))
        }
        pd_stats::Subject::Cohort { player_ids, .. } => {
            let mut seen = HashSet::with_capacity(player_ids.len().min(MAX_O1_SUBJECT_PIDS));
            let mut unique_pids = Vec::with_capacity(player_ids.len().min(MAX_O1_SUBJECT_PIDS));
            for &pid in player_ids {
                if seen.insert(pid) {
                    if unique_pids.len() >= MAX_O1_SUBJECT_PIDS {
                        return Ok((None, None));
                    }
                    unique_pids.push(pid);
                }
            }
            Ok((sum_player_hands_o1_batch(db, &unique_pids)?, None))
        }
        pd_stats::Subject::AllPlayers => Ok((
            Some(db.fast_live_player_hand_count()),
            Some(db.fast_live_hand_count()),
        )),
        pd_stats::Subject::RoomFilter(_) => Ok((None, None)),
    }
}

pub async fn evaluate_popup(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_id): AxumPath<i64>,
    body: Option<Json<EvaluatePopupRequest>>,
) -> ApiResult<Json<EvaluatePopupResponse>> {
    evaluate_popup_impl(state, popup_id, None, body).await
}

pub async fn evaluate_popup_http(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_id): AxumPath<i64>,
    headers: HeaderMap,
    body: Option<Json<EvaluatePopupRequest>>,
) -> ApiResult<Json<EvaluatePopupResponse>> {
    evaluate_popup_impl(state, popup_id, Some(headers), body).await
}

async fn evaluate_popup_impl(
    state: Arc<AppState>,
    popup_id: i64,
    headers: Option<HeaderMap>,
    body: Option<Json<EvaluatePopupRequest>>,
) -> ApiResult<Json<EvaluatePopupResponse>> {
    use std::sync::atomic::Ordering;

    let mut req = body.map(|Json(r)| r).unwrap_or_default();
    let client_scope = extract_client_scope(req.client_scope.take().as_deref(), headers.as_ref());
    let (db_path, db_arc, start_db_epoch) = state.active_db_with_epoch()?;
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());

    let state_pre = state.clone();
    let db_path_pre = db_path.clone();
    let req_pre = req;
    let cancel_pre = client_cancelled.clone();

    enum PreEval {
        Hit(EvaluatePopupResponse),
        Miss {
            cached: Arc<CachedPopup>,
            start_epoch: u64,
            qf: pd_stats::QueryFilter,
            sorted_pages: Vec<String>,
            db_path_str: String,
            req: EvaluatePopupRequest,
        },
    }

    let pre = tokio::task::spawn_blocking(move || -> ApiResult<PreEval> {
        let t0 = Instant::now();
        if cancel_pre.load(Ordering::Relaxed)
            || state_pre.active_db_epoch.load(Ordering::Acquire) != start_db_epoch
        {
            return Err(ApiError::cancelled("popup evaluation cancelled by client"));
        }
        state_pre.sync_external_config_changes();
        let start_epoch = state_pre.cache_epoch.load(Ordering::Acquire);
        let cached = state_pre.load_cached_popup(popup_id)?;
        let qf = build_query_filter(req_pre.filter.as_ref())?;

        let mut sorted_pages: Vec<String> = req_pre.page_ids.clone().unwrap_or_default();
        sorted_pages.sort_unstable();
        sorted_pages.dedup();

        let db_path_str = db_path_pre.display().to_string();

        // Lock-free cache pre-check for Pool / Room / SinglePlayer subjects so cached popup tabs
        // return in <1 ms without touching `db_arc.read()` or waiting on `heavy_query_sem`!
        let lock_free_subject: Option<pd_stats::Subject> = match &req_pre.subject {
            SubjectSpec::All => Some(pd_stats::Subject::AllPlayers),
            SubjectSpec::Player { player_id } => Some(pd_stats::Subject::SinglePlayer(*player_id)),
            SubjectSpec::Room { rooms } => {
                let mut parsed = Vec::with_capacity(rooms.len());
                for r in rooms {
                    parsed.push(crate::dto::parse_room(r)?);
                }
                if parsed.is_empty() {
                    Some(pd_stats::Subject::AllPlayers)
                } else {
                    Some(pd_stats::Subject::RoomFilter(parsed))
                }
            }
            SubjectSpec::Alias { .. } | SubjectSpec::Cohort { .. } => None,
        };
        if let (Some(pre_subj), Some(cached_sig)) =
            (&lock_free_subject, state_pre.get_cached_db_sig(&db_path_pre))
        {
            let pre_key = serde_json::to_string(&(
                &db_path_str,
                &cached_sig,
                popup_id,
                cached.updated_at,
                &sorted_pages,
                pre_subj,
                &qf,
            ))
            .unwrap_or_default();
            if state_pre.active_db_epoch.load(Ordering::Acquire) != start_db_epoch {
                return Err(ApiError::cancelled("active database switched"));
            }
            if let Ok(mut ecache) = state_pre.popup_eval_cache.lock() {
                if let Some(mut hit) = ecache.get(&pre_key) {
                    hit.eval_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    return Ok(PreEval::Hit(hit));
                }
            }
        }
        Ok(PreEval::Miss {
            cached,
            start_epoch,
            qf,
            sorted_pages,
            db_path_str,
            req: req_pre,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))?;

    let pre = match pre {
        Ok(v) => v,
        Err(e) => {
            drop(db_arc);
            state.evict_if_inactive(&db_path);
            return Err(e);
        }
    };

    let (cached, start_epoch, qf, sorted_pages, db_path_str, req) = match pre {
        PreEval::Hit(hit) => {
            drop(db_arc);
            state.evict_if_inactive(&db_path);
            return Ok(Json(hit));
        }
        PreEval::Miss {
            cached,
            start_epoch,
            qf,
            sorted_pages,
            db_path_str,
            req,
        } => (cached, start_epoch, qf, sorted_pages, db_path_str, req),
    };

    let db_scope_key = strip_windows_unc_prefix_str(&db_path_str);
    let eval_gen = client_scope
        .as_deref()
        .map(|scope| state.next_popup_eval_gen_scoped(&db_scope_key, popup_id, scope));
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed)
        || state.active_db_epoch.load(Ordering::Acquire) != start_db_epoch
        || eval_gen
            .as_ref()
            .is_some_and(|(counter, my_gen)| counter.load(Ordering::Relaxed) != *my_gen)
    {
        drop(permit);
        drop(db_arc);
        state.evict_if_inactive(&db_path);
        return Err(ApiError::cancelled("popup evaluation cancelled or superseded"));
    }

    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<EvaluatePopupResponse> {
        let _permit = permit;
        let eval_res = (|| -> ApiResult<EvaluatePopupResponse> {
            let t0 = Instant::now();
            let is_aborted = || {
                client_cancelled.load(Ordering::Relaxed)
                    || state_cl.active_db_epoch.load(Ordering::Acquire) != start_db_epoch
                    || eval_gen
                        .as_ref()
                        .is_some_and(|(counter, my_gen)| counter.load(Ordering::Relaxed) != *my_gen)
            };
            if is_aborted() {
                return Err(ApiError::cancelled("popup evaluation cancelled or superseded"));
            }

            let db = db_arc
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            if is_aborted() {
                return Err(ApiError::cancelled("popup evaluation cancelled or superseded"));
            }
            let db_sig = db.db_snapshot_sig();
            state_cl.update_cached_db_meta(&db_path, db.fast_live_hand_count(), Some(db_sig.clone()));
            let (subject, subject_label) = resolve_subject_global(&state_cl, &db, &req.subject)?;
            let clean_label = strip_nul(&subject_label);

            // Build collision-free compact JSON tuple cache key over DB snapshot, popup version, subject digest, filter & pages.
            let compact_subj = compact_subject_cache_key(&subject);
            let cache_key = serde_json::to_string(&(
                &db_path_str,
                &db_sig,
                popup_id,
                cached.updated_at,
                &sorted_pages,
                &compact_subj,
                &qf,
            ))
            .unwrap_or_default();
            if let Ok(mut ecache) = state_cl.popup_eval_cache.lock() {
                if let Some(mut hit) = ecache.get(&cache_key) {
                    hit.subject_label = clean_label;
                    hit.eval_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    return Ok(hit);
                }
            }

            let page_filter: Option<HashSet<String>> = if sorted_pages.is_empty() {
                None
            } else {
                Some(sorted_pages.into_iter().collect())
            };

            let (o1_player_hands, o1_unique_hands) = if qf.is_unfiltered_for_summary() {
                exact_subject_hand_counts_o1(&db, &subject)?
            } else {
                (None, None)
            };

            let mut stat_ids = collect_popup_stat_ids(&cached, page_filter.as_ref());
            if o1_player_hands.is_none()
                && cached.registry.get("HANDS").is_some()
                && !stat_ids.iter().any(|s| s.eq_ignore_ascii_case("HANDS"))
            {
                stat_ids.push("HANDS".to_string());
            }

            let results = if stat_ids.is_empty() {
                HashMap::new()
            } else {
                let stat_refs: Vec<&str> = stat_ids.iter().map(String::as_str).collect();
                StatEngine::compute_cancellable_with_cache(
                    &db,
                    &cached.registry,
                    &subject,
                    &qf,
                    &stat_refs,
                    &is_aborted,
                    Some(&state_cl.popup_events),
                )?
            };
            if is_aborted() {
                return Err(ApiError::cancelled("popup evaluation cancelled or superseded"));
            }
            let player_hands = o1_player_hands
                .or_else(|| results.get("HANDS").map(|r| r.actions))
                .unwrap_or(0);
            let unique_hands = o1_unique_hands.or_else(|| {
                matches!(subject, pd_stats::Subject::SinglePlayer(_)).then_some(player_hands)
            });
            let total_hands = player_hands;
            let ev_backfill_pending = db.has_ev_overlay_backfill_pending();
            let cells = evaluate_popup_cells(&cached, &results, page_filter.as_ref(), ev_backfill_pending);

            let resp = EvaluatePopupResponse {
                popup_id,
                eval_ms: t0.elapsed().as_secs_f64() * 1000.0,
                subject_label: clean_label,
                total_hands,
                unique_hands,
                player_hands: Some(player_hands),
                ev_backfill_pending,
                cells,
            };
            if state_cl.cache_epoch.load(Ordering::Acquire) == start_epoch
                && state_cl.active_db_epoch.load(Ordering::Acquire) == start_db_epoch
            {
                if let Ok(mut ecache) = state_cl.popup_eval_cache.lock() {
                    ecache.insert(cache_key, resp.clone());
                }
            }
            Ok(resp)
        })();
        drop(db_arc);
        state_cl.evict_if_inactive(&db_path);
        eval_res
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// Popup XLSX Export (`GET/POST /api/popups/{id}/export-xlsx`)
// ============================================================================

#[derive(Deserialize, Default)]
pub struct ExportXlsxQuery {
    pub subject_kind: Option<String>,
    pub subject_id: Option<i64>,
}

fn subject_from_query(q: &ExportXlsxQuery) -> ApiResult<SubjectSpec> {
    match q.subject_kind.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("player") => {
            let pid = q
                .subject_id
                .ok_or_else(|| ApiError::bad_request("subject_id required for player"))?;
            Ok(SubjectSpec::Player {
                player_id: pid.max(0) as u64,
            })
        }
        Some("alias") => {
            let aid = q
                .subject_id
                .ok_or_else(|| ApiError::bad_request("subject_id required for alias"))?;
            Ok(SubjectSpec::Alias { alias_id: aid })
        }
        Some("cohort") => {
            let cid = q
                .subject_id
                .ok_or_else(|| ApiError::bad_request("subject_id required for cohort"))?;
            Ok(SubjectSpec::Cohort { cohort_id: cid })
        }
        _ => Ok(SubjectSpec::All),
    }
}

async fn do_export_popup_xlsx(
    state: Arc<AppState>,
    popup_id: i64,
    subject_spec: SubjectSpec,
    filter_spec: Option<FilterSpec>,
) -> ApiResult<Response> {
    use std::sync::atomic::Ordering;

    let (_db_path, db_arc) = state.active_db()?;
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("popup export cancelled by client"));
    }
    let state_cl = state.clone();

    let (filename, bytes) = tokio::task::spawn_blocking(move || -> ApiResult<(String, Vec<u8>)> {
        let _permit = permit;
        if client_cancelled.load(Ordering::Relaxed) {
            return Err(ApiError::cancelled("popup export cancelled by client"));
        }
        let cached = state_cl.load_cached_popup(popup_id)?;
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let (subject, _label) = resolve_subject_global(&state_cl, &db, &subject_spec)?;
        let qf = build_query_filter(filter_spec.as_ref())?;

        let stat_ids = collect_popup_stat_ids(&cached, None);
        let stat_refs: Vec<&str> = stat_ids.iter().map(String::as_str).collect();
        let results = if stat_refs.is_empty() {
            HashMap::new()
        } else {
            StatEngine::compute_cancellable(
                &db,
                &cached.registry,
                &subject,
                &qf,
                &stat_refs,
                &|| client_cancelled.load(Ordering::Relaxed),
            )?
        };

        let mut eval_ctx: PopupEvalContext = if let Some(ref bundle) = cached.compiled_h2n {
            popup_eval_context_from_results(bundle, &results)
        } else {
            PopupEvalContext::default()
        };

        // Populate by_stat_key for BoundStat cells (PokerDesk Core Popup & PopupStudio projects)
        for (sid, r) in &results {
            let metric = if sid.ends_with("BB_PER_100") || sid.ends_with("BB_PER_100_NO_WALK") {
                if sid.starts_with("EV_") {
                    MetricKind::EvBbPer100
                } else {
                    MetricKind::BbPer100
                }
            } else if sid == "HANDS" || sid == "HANDS_NO_WALK" {
                MetricKind::Count
            } else if r.pct.is_some() {
                MetricKind::FrequencyPct
            } else {
                MetricKind::RawNumber
            };
            let ev = if r.value.is_none() || (r.opps == 0 && r.pct.is_some()) {
                StatEvalValue::no_data()
            } else {
                StatEvalValue {
                    value: r.value,
                    actions: Some(r.actions),
                    opportunities: Some(r.opps),
                    metric,
                }
            };
            eval_ctx.by_stat_key.insert(sid.clone(), ev);
        }

        let bytes = export_popup_xlsx_bytes(&cached.popup, &eval_ctx)?;
        let safe_name: String = cached
            .name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        let filename = format!("{}.xlsx", if safe_name.is_empty() { "popup" } else { &safe_name });
        Ok((filename, bytes))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let disposition = format!("attachment; filename=\"{filename}\"");
    Ok((
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet".to_string(),
            ),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        bytes,
    )
        .into_response())
}

pub async fn export_popup_xlsx_get(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_id): AxumPath<i64>,
    Query(q): Query<ExportXlsxQuery>,
) -> ApiResult<Response> {
    let subj = subject_from_query(&q)?;
    do_export_popup_xlsx(state, popup_id, subj, None).await
}

pub async fn export_popup_xlsx_post(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_id): AxumPath<i64>,
    body: Option<Json<EvaluatePopupRequest>>,
) -> ApiResult<Response> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    do_export_popup_xlsx(state, popup_id, req.subject, req.filter).await
}

#[cfg(test)]
mod tests_v5092 {
    use super::*;
    use pd_model::{
        canonicalize_and_verify, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards,
        RawEvent, RawParsedHand, RawSeat, Room, Street,
    };
    use pd_stats::Subject;
    use pd_storage::Database;

    #[test]
    fn v5092_compact_cohort_cache_key_and_o1_threshold() {
        let ids_a: Vec<u64> = (1..=200_000).collect();
        let mut ids_b = ids_a.clone();
        ids_b[199_999] = 999_999;

        let subj_a = Subject::Cohort {
            name: Some("BigA".into()),
            player_ids: ids_a,
        };
        let subj_b = Subject::Cohort {
            name: Some("BigA".into()),
            player_ids: ids_b,
        };

        let key_a = serde_json::to_string(&compact_subject_cache_key(&subj_a)).unwrap();
        let key_b = serde_json::to_string(&compact_subject_cache_key(&subj_b)).unwrap();
        assert_ne!(key_a, key_b, "1-player delta must change 64-bit FNV-1a cohort key");
        assert!(
            key_a.len() < 256,
            "compact cohort key must stay <256B instead of ~1.5MB, got {}",
            key_a.len()
        );

        let dir = std::env::temp_dir().join(format!(
            "pd_popups_v5092_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;
        let ch = canonicalize_and_verify(
            RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: "pop_o1_1".into(),
                tournament_id: None,
                table_name: "T_O1".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 2,
                button_seat: 1,
                timestamp_utc: 1_750_000_000,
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
                total_pot_reported: Some(bb + bb / 2),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "O1Hero".into(),
                        starting_stack: 50 * bb,
                        bounty: 0,
                        is_hero: true,
                        is_sitting_out: false,
                        hole_cards: HoleCards::parse_tokens("As Ah"),
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "O1Opp".into(),
                        starting_stack: 50 * bb,
                        bounty: 0,
                        is_hero: false,
                        is_sitting_out: false,
                        hole_cards: HoleCards::EMPTY,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, bb),
                ],
                boards: BoardSet::EMPTY,
                raw_text: "PokerStars Hand #pop_o1_1".into(),
            },
            1,
            1,
        )
        .unwrap();
        db.ingest_hands("o1.txt", vec![ch], vec![]).unwrap();
        let pid1 = db.resolve_player_id(Room::PokerStars, "O1Hero").unwrap().unwrap();
        let pid2 = db.resolve_player_id(Room::PokerStars, "O1Opp").unwrap().unwrap();

        let small = Subject::Cohort {
            name: None,
            player_ids: vec![pid1, pid2],
        };
        assert_eq!(exact_subject_hand_counts_o1(&db, &small).unwrap(), (Some(2), None));

        let big_ids: Vec<u64> = (1..=300).map(|x| x + 10_000).chain([pid1, pid2]).collect();
        let big = Subject::Cohort {
            name: None,
            player_ids: big_ids,
        };
        assert_eq!(
            exact_subject_hand_counts_o1(&db, &big).unwrap(),
            (None, None),
            ">256 PIDs must skip O(1) SQLite batch and return (None, None)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p2_02_hash_prefixed_h2n3_ids_match_and_rank_exact_first() {
        let mk_item = |sid: &str, lbl: &str| super::PopupStatItemDto {
            stat_id: sid.to_string(),
            label: lbl.to_string(),
            raw_label: lbl.to_string(),
            page_id: "p1".to_string(),
            page_title: "Page".to_string(),
            cell_id: "c1".to_string(),
            formula: None,
            kind: "plain",
            source_popup_id: None,
            source_popup_name: None,
        };
        let exact_neg = mk_item("h2n_f_-257761586", "4Bet Range Total");
        let exact_expr = mk_item("h2n_e_12345", "Custom Expr");
        let partial = mk_item("h2n_f_9123450", "Other Contains");

        let q_neg = super::normalize_popup_search_query("#-257761586");
        assert_eq!(q_neg, "-257761586");
        assert!(super::matches_popup_stat_query(
            Some(&["#-257761586".to_string()]),
            &exact_neg.label,
            &exact_neg.raw_label,
            &exact_neg.stat_id,
            None,
            "Page",
            "Page",
            None,
        ));
        assert_eq!(super::popup_stat_relevance_tier(&exact_neg, "#-257761586"), 0);

        let q_pos = super::normalize_popup_search_query("#12345");
        assert_eq!(q_pos, "12345");
        assert!(super::matches_popup_stat_query(
            Some(&[q_pos.clone()]),
            &exact_expr.label,
            &exact_expr.raw_label,
            &exact_expr.stat_id,
            None,
            "Page",
            "Page",
            None,
        ));
        let tier_exact = super::popup_stat_relevance_tier(&exact_expr, "#12345");
        let tier_partial = super::popup_stat_relevance_tier(&partial, "#12345");
        assert_eq!(tier_exact, 0);
        assert!(tier_exact < tier_partial, "exact numeric ID must beat substring match");
    }
}
