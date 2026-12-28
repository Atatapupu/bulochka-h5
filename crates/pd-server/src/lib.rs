//! Local Axum 0.8 HTTP server for the PokerDesk / Hand2Note 5 analytics UI, API, and static SPA assets.

pub mod dto;
pub mod error;
pub mod handlers_antifraud;
pub mod handlers_auto_import;
#[cfg(feature = "cloud")]
pub mod handlers_bulochka;
pub mod handlers_db;
pub mod handlers_export;
pub mod handlers_hands;
pub mod handlers_players;
#[cfg(feature = "cloud")]
pub mod handlers_popup_catalog;
pub mod handlers_popups;
pub mod handlers_research;
pub mod handlers_stats;
pub mod importer;
pub mod state;
#[cfg(feature = "cloud")]
pub mod updater;

#[cfg(test)]
mod regress_starter_popup;
#[cfg(all(test, feature = "cloud"))]
mod regress_v5078;
#[cfg(all(test, feature = "cloud"))]
mod regress_v5079;
#[cfg(all(test, feature = "cloud"))]
mod regress_v5080;

pub use error::{ApiError, ApiResult};
pub use state::{
    AppState, DesktopWindowHost, OpenHandWindowRequest, ServerConfig, DEFAULT_H2N_CONFIG_DIR,
};

use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{delete, get, patch, post, put};
use axum::Router;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tower_http::services::{ServeDir, ServeFile};

async fn api_not_found() -> ApiError {
    ApiError::not_found("API endpoint not found")
}

/// Generates a cryptographically random 256-bit (64 lowercase hex chars) per-session API token.
pub fn generate_api_token() -> String {
    let mut bytes = [0u8; 32];
    #[cfg(windows)]
    {
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
        #[link(name = "bcrypt")]
        unsafe extern "system" {
            fn BCryptGenRandom(
                h_algorithm: *mut std::ffi::c_void,
                pb_buffer: *mut u8,
                cb_buffer: u32,
                dw_flags: u32,
            ) -> i32;
        }
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                bytes.as_mut_ptr(),
                bytes.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        assert!(
            status == 0,
            "BCryptGenRandom failed with NTSTATUS 0x{status:08x}"
        );
    }
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut f = std::fs::File::open("/dev/urandom").expect("open /dev/urandom");
        f.read_exact(&mut bytes).expect("read /dev/urandom");
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn extract_request_api_token(headers: &axum::http::HeaderMap) -> Option<&str> {
    if let Some(val) = headers.get("x-h2n5-token") {
        let s = val.to_str().ok()?.trim();
        return (!s.is_empty()).then_some(s);
    }
    if let Some(auth) = headers.get(header::AUTHORIZATION) {
        let t = auth.to_str().ok()?.trim();
        if t.len() > 7 && t[..7].eq_ignore_ascii_case("bearer ") {
            let tok = t[7..].trim();
            return (!tok.is_empty()).then_some(tok);
        }
    }
    None
}

fn parse_host_and_port(host_hdr: &str) -> (&str, Option<u16>) {
    let t = host_hdr.trim();
    if t.is_empty() {
        return ("", None);
    }
    if let Some(rest) = t.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return ("", None);
        };
        let after = &rest[end + 1..];
        if after.is_empty() {
            return (&rest[..end], None);
        }
        let Some(port_str) = after.strip_prefix(':') else {
            return ("", None);
        };
        let Ok(port) = port_str.parse::<u16>() else {
            return ("", None);
        };
        if port == 0 {
            return ("", None);
        }
        return (&rest[..end], Some(port));
    }
    if let Some((host, port_str)) = t.split_once(':') {
        let Ok(port) = port_str.parse::<u16>() else {
            return ("", None);
        };
        if port == 0 {
            return ("", None);
        }
        (host, Some(port))
    } else {
        (t, None)
    }
}

fn is_loopback_hostname(host: &str) -> bool {
    host.eq_ignore_ascii_case("127.0.0.1")
        || host.eq_ignore_ascii_case("localhost")
        || host == "::1"
}

fn is_allowed_dev_origin(origin: &str) -> bool {
    let allow = cfg!(debug_assertions)
        || std::env::var("POKERDESK_ALLOW_DEV_ORIGIN")
            .ok()
            .as_deref()
            == Some("1");
    if !allow {
        return false;
    }
    let t = origin.trim();
    t.eq_ignore_ascii_case("http://localhost:5173")
        || t.eq_ignore_ascii_case("http://127.0.0.1:5173")
}

fn origin_matches_host(origin: &str, host_hdr: Option<&str>) -> bool {
    let t = origin.trim();
    if t.len() <= 7 || !t[..7].eq_ignore_ascii_case("http://") {
        return false;
    }
    let authority = &t[7..];
    if authority.is_empty()
        || authority.contains(['/', '?', '#', '@'])
        || authority.bytes().any(|b| b.is_ascii_whitespace())
    {
        return false;
    }
    let Some(h) = host_hdr else {
        return false;
    };
    authority.eq_ignore_ascii_case(h.trim())
}

fn extract_origin_from_referer(referer: &str) -> Option<&str> {
    let t = referer.trim();
    let prefix_len = if t.len() >= 7 && t[..7].eq_ignore_ascii_case("http://") {
        7
    } else if t.len() >= 8 && t[..8].eq_ignore_ascii_case("https://") {
        8
    } else {
        return None;
    };
    let rest = &t[prefix_len..];
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let auth = &rest[..auth_end];
    if auth.is_empty() || auth.contains('@') || auth.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    Some(&t[..prefix_len + auth_end])
}

fn apply_security_headers(headers: &mut axum::http::HeaderMap, dev_origin: Option<&str>) {
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    #[cfg(not(feature = "cloud"))]
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; connect-src 'self' ws://127.0.0.1:* ws://localhost:*; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'self'",
        ),
    );
    if let Some(origin) = dev_origin {
        if let Ok(hv) = HeaderValue::from_str(origin) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
            headers.insert(header::VARY, HeaderValue::from_static("Origin"));
        }
    }
}

fn apply_cache_headers(req_path: &str, status: StatusCode, headers: &mut axum::http::HeaderMap) {
    if headers.contains_key(header::CACHE_CONTROL) {
        return;
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let is_html = content_type.to_ascii_lowercase().starts_with("text/html");
    let is_hashed_asset = req_path.starts_with("/assets/") && status.is_success() && !is_html;
    if is_hashed_asset {
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    } else {
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, no-cache, must-revalidate"),
        );
        headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        headers.insert(header::EXPIRES, HeaderValue::from_static("0"));
    }
}

fn security_reject(code: &'static str) -> axum::response::Response {
    let mut resp = (
        StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({ "error": code })),
    )
        .into_response();
    apply_security_headers(resp.headers_mut(), None);
    resp
}

fn security_unauthorized() -> axum::response::Response {
    let mut resp = ApiError::with_status(
        StatusCode::UNAUTHORIZED,
        "UNAUTHORIZED",
        "Missing or invalid session API token",
    )
    .into_response();
    apply_security_headers(resp.headers_mut(), None);
    resp
}

async fn localhost_security_middleware(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let req_path = req.uri().path().to_string();
    let is_api = req_path.starts_with("/api");
    let host_hdr = req.headers().get(header::HOST).and_then(|v| v.to_str().ok());
    if let Some(h) = host_hdr {
        let (hostname, parsed_port) = parse_host_and_port(h);
        if !is_loopback_hostname(hostname) {
            return security_reject("forbidden_host");
        }
        let expected_port = state.bound_port();
        if expected_port != 0 && parsed_port != Some(expected_port) {
            return security_reject("forbidden_host");
        }
    } else if req.headers().contains_key(header::HOST) || is_api {
        return security_reject("forbidden_host");
    }

    let origin_hdr = match req.headers().get(header::ORIGIN) {
        Some(v) => match v.to_str() {
            Ok(s) => Some(s.trim().to_string()),
            Err(_) => return security_reject("forbidden_origin"),
        },
        None => None,
    };

    let mut matched_dev_origin: Option<String> = None;
    if let Some(ref origin) = origin_hdr {
        if is_allowed_dev_origin(origin) {
            matched_dev_origin = Some(origin.clone());
        } else if !origin_matches_host(origin, host_hdr) {
            return security_reject("forbidden_origin");
        }
    }

    let referer_origin = req
        .headers()
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(extract_origin_from_referer)
        .map(str::to_string);

    if is_api {
        if let Some(sfs_val) = req.headers().get("sec-fetch-site") {
            let Ok(sfs_str) = sfs_val.to_str() else {
                return security_reject("forbidden_fetch_site");
            };
            match sfs_str.trim().to_ascii_lowercase().as_str() {
                "same-origin" | "none" => {}
                "same-site" => {
                    let allowed_site = origin_hdr
                        .as_deref()
                        .is_some_and(is_allowed_dev_origin)
                        || referer_origin
                            .as_deref()
                            .is_some_and(is_allowed_dev_origin);
                    if !allowed_site {
                        return security_reject("forbidden_fetch_site");
                    }
                }
                _ => return security_reject("forbidden_fetch_site"),
            }
        } else if origin_hdr.is_none() && req.headers().contains_key(header::REFERER) {
            let valid_ref = referer_origin.as_deref().is_some_and(|ro| {
                origin_matches_host(ro, host_hdr) || is_allowed_dev_origin(ro)
            });
            if !valid_ref {
                return security_reject("forbidden_referer");
            }
        }
    }

    if *req.method() == Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        apply_security_headers(resp.headers_mut(), matched_dev_origin.as_deref());
        resp.headers_mut().insert(header::VARY, HeaderValue::from_static("Origin"));
        if matched_dev_origin.is_some() {
            resp.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"),
            );
            resp.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("content-type, authorization, x-h2n5-token"),
            );
        }
        return resp;
    }

    if is_api {
        if let Some(expected_token) = state.api_token() {
            let ok = extract_request_api_token(req.headers())
                .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected_token.as_bytes()));
            if !ok {
                return security_unauthorized();
            }
        }
    }

    let mut resp = next.run(req).await;
    apply_security_headers(resp.headers_mut(), matched_dev_origin.as_deref());
    apply_cache_headers(&req_path, resp.status(), resp.headers_mut());
    resp
}

/// Resolves the static `ui/dist/` directory if present on disk.
pub fn resolve_ui_dist_dir(config: &ServerConfig) -> Option<PathBuf> {
    if let Some(ref explicit) = config.ui_dist_dir {
        if explicit.is_dir() {
            return Some(explicit.clone());
        }
    }
    let candidates = [
        PathBuf::from("ui/dist"),
        PathBuf::from("../ui/dist"),
        PathBuf::from("../../ui/dist"),
    ];
    for c in candidates {
        if c.is_dir() {
            return Some(c);
        }
    }
    None
}

/// Builds the complete Axum 0.8 `Router` with all `/api/*` endpoints, localhost security guard, and static SPA fallback.
pub fn build_router(state: Arc<AppState>) -> Router {

    let api = Router::new()
        // Health, Global Settings & Databases
        .route("/health", get(handlers_db::health))
        .route(
            "/settings",
            get(handlers_db::get_settings).post(handlers_db::update_settings),
        )
        .route(
            "/databases",
            get(handlers_db::list_databases).post(handlers_db::open_or_create_database),
        )
        .route("/databases/active", post(handlers_db::set_active_database))
        .route("/databases/delete", post(handlers_db::delete_database))
        .route(
            "/databases/backfill-tournaments",
            post(handlers_db::backfill_tournaments),
        )
        .route(
            "/databases/backfill-formats-buyins",
            post(handlers_db::backfill_formats_buyins),
        )
        .route(
            "/databases/rebuild-summary",
            post(handlers_db::rebuild_database_summary),
        )
        // Native OS Explorer Dialogs
        .route("/dialogs/pick-folder", post(handlers_db::dialog_pick_folder))
        .route("/dialogs/pick-files", post(handlers_db::dialog_pick_files))
        .route("/dialogs/save-file", post(handlers_db::dialog_save_file))
        .route("/dialogs/reveal-path", post(handlers_export::dialog_reveal_path))
        // Portable Config Export / Import (`.pdpack.json`)
        .route("/config/export", post(handlers_db::export_config_pack))
        .route("/config/import", post(handlers_db::import_config_pack))
        // Streaming Import (Sync + Async Background Jobs), Uploads, Rollback, Compaction, Quarantine
        .route("/import", post(handlers_db::import_hands))
        .route("/import/start", post(handlers_db::start_import_job))
        .route("/import/jobs", get(handlers_db::list_import_jobs))
        .route("/import/jobs/{job_id}", get(handlers_db::get_import_job))
        .route(
            "/import/jobs/{job_id}/cancel",
            post(handlers_db::cancel_import_job),
        )
        // Background Auto-Import Watch Folders (room folders, H2N3 archive, custom GG/CoinPoker drop folders)
        .route(
            "/auto-import/status",
            get(handlers_auto_import::get_auto_import_status),
        )
        .route(
            "/auto-import/config",
            post(handlers_auto_import::update_auto_import_config),
        )
        .route(
            "/auto-import/folders",
            post(handlers_auto_import::upsert_watch_folder),
        )
        .route(
            "/auto-import/folders/{id}",
            delete(handlers_auto_import::delete_watch_folder),
        )
        .route(
            "/auto-import/scan-now",
            post(handlers_auto_import::scan_auto_import_now),
        )
        .route(
            "/auto-import/discover",
            get(handlers_auto_import::discover_room_folders),
        )
        .route("/uploads", get(handlers_db::list_uploads))
        .route("/uploads/{id}/rollback", post(handlers_db::rollback_upload))
        .route("/compact", post(handlers_db::compact_database))
        .route("/compact/start", post(handlers_db::start_compact_job))
        .route("/compact/jobs", get(handlers_db::list_compact_jobs))
        .route("/compact/jobs/{job_id}", get(handlers_db::get_compact_job))
        .route(
            "/compact/jobs/{job_id}/cancel",
            post(handlers_db::cancel_compact_job),
        )
        .route("/quarantine", get(handlers_db::list_quarantine))
        // Players, Aliases, Cohorts & Player Results Graph
        .route("/players", get(handlers_players::list_players))
        .route("/players/graph", post(handlers_players::player_graph))
        .route(
            "/aliases",
            get(handlers_players::list_aliases).post(handlers_players::upsert_alias),
        )
        .route("/aliases/{id}", delete(handlers_players::delete_alias))
        .route(
            "/aliases/batch-delete",
            post(handlers_players::batch_delete_aliases),
        )
        .route(
            "/aliases/batch-folder",
            post(handlers_players::batch_move_aliases_folder),
        )
        .route("/aliases/scan-h2n", post(handlers_players::scan_h2n_aliases))
        .route("/aliases/import-h2n", post(handlers_players::import_h2n_aliases))
        .route(
            "/cohorts",
            get(handlers_players::list_cohorts).post(handlers_players::create_cohort),
        )
        .route("/cohorts/{id}", delete(handlers_players::delete_cohort))
        .route(
            "/cohorts/batch-delete",
            post(handlers_players::batch_delete_cohorts),
        )
        .route(
            "/cohorts/batch-folder",
            post(handlers_players::batch_move_cohorts_folder),
        )
        // H2N3 Config Scanner & Importer (shared GlobalConfigStore)
        .route(
            "/h2n/scan",
            get(handlers_popups::h2n_scan_get).post(handlers_popups::h2n_scan_post),
        )
        .route("/h2n/import", post(handlers_popups::h2n_import))
        // Popups (shared across all `.pddb` DBs), Live Evaluation, Custom CRUD & Native XLSX Export
        .route(
            "/popups",
            get(handlers_popups::list_popups).post(handlers_popups::create_custom_popup),
        )
        .route("/popups/starter", post(handlers_popups::create_starter_popup))
        .route(
            "/popups/starter-spin",
            post(handlers_popups::create_starter_spin_popup),
        )
        .route("/popups/add-stat", post(handlers_popups::add_stat_to_popup))
        .route("/popups/stats/search", get(handlers_popups::search_all_popup_stats))
        .route(
            "/popups/{id}",
            get(handlers_popups::get_popup)
                .put(handlers_popups::update_custom_popup)
                .delete(handlers_popups::delete_popup),
        )
        .route("/popups/{id}/raw", get(handlers_popups::get_popup_raw))
        .route("/popups/{id}/duplicate", post(handlers_popups::duplicate_popup))
        .route("/popups/{id}/stats", get(handlers_popups::list_popup_stats))
        .route("/popups/{id}/evaluate", post(handlers_popups::evaluate_popup_http))
        .route(
            "/popups/{id}/export-xlsx",
            get(handlers_popups::export_popup_xlsx_get)
                .post(handlers_popups::export_popup_xlsx_post),
        )
        // Stats Catalog, Custom Stats (shared GlobalConfigStore), 1-Click Cell Inspector & Preview
        .route("/stats/catalog", get(handlers_stats::stats_catalog))
        .route(
            "/stats/def/{stat_id}",
            get(handlers_stats::get_stat_definition),
        )
        .route(
            "/stats/custom",
            get(handlers_stats::list_custom_stats).post(handlers_stats::upsert_custom_stat),
        )
        .route(
            "/stats/custom/{id}",
            delete(handlers_stats::delete_custom_stat),
        )
        .route("/stats/inspect", post(handlers_stats::inspect_stat))
        .route("/stats/preview", post(handlers_stats::preview_stat))
        .route("/stats/by-player", post(handlers_stats::stats_by_player))
        // Hand Viewer (H2N Plain + Visual Replayer + Optional Raw HH) & Batch Rail Previews
        .route("/hands/summaries", post(handlers_hands::batch_hand_summaries))
        .route(
            "/hands/starred/ids",
            get(handlers_hands::list_starred_hand_ids),
        )
        .route(
            "/hands/starred",
            get(handlers_hands::list_starred_hands)
                .delete(handlers_hands::clear_starred_hands),
        )
        .route(
            "/hands/starred/folders",
            get(handlers_hands::list_starred_folders)
                .post(handlers_hands::create_starred_folder),
        )
        .route(
            "/hands/starred/folders/{folder_id}",
            axum::routing::patch(handlers_hands::rename_starred_folder)
                .delete(handlers_hands::delete_starred_folder),
        )
        .route(
            "/hands/starred/move",
            post(handlers_hands::move_starred_hands),
        )
        .route(
            "/hands/starred/raw",
            post(handlers_hands::export_starred_hands_raw),
        )
        .route(
            "/hands/export/preview",
            post(handlers_export::preview_hands_export),
        )
        .route(
            "/hands/export/start",
            post(handlers_export::start_hands_export),
        )
        .route(
            "/hands/export/jobs/{job_id}",
            get(handlers_export::get_hands_export_job),
        )
        .route(
            "/hands/export/jobs/{job_id}/cancel",
            post(handlers_export::cancel_hands_export_job),
        )
        .route(
            "/hands/export/download",
            post(handlers_export::download_hands_export),
        )
        .route(
            "/hands/{uid}/star",
            put(handlers_hands::upsert_starred_hand)
                .delete(handlers_hands::delete_starred_hand),
        )
        .route("/hands/{uid}", get(handlers_hands::get_hand))
        .route(
            "/clipboard/image",
            post(handlers_hands::copy_clipboard_image)
                .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        // Detached Floating Windows (native OS windows in pd-desktop: hands & popups)
        .route("/windows/hand", post(handlers_hands::open_hand_window))
        .route("/windows/popup", post(handlers_hands::open_popup_window))
        .route(
            "/windows/zoom",
            get(handlers_hands::get_window_zoom).post(handlers_hands::set_window_zoom),
        )
        .route(
            "/windows/{window_id}/pin",
            post(handlers_hands::pin_detached_window),
        )
        .route(
            "/windows/{window_id}/resize",
            post(handlers_hands::resize_detached_window),
        )
        // Research & Scripts Hub (+ shared cross-DB templates, nested folders, native Pots/Spot report)
        .route("/research", get(handlers_research::list_research_runs))
        .route(
            "/research/runs",
            post(handlers_research::save_research_run)
                .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route(
            "/research/import",
            post(handlers_research::import_research_run)
                .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route(
            "/research/pots-report",
            post(handlers_research::compute_pots_report_http),
        )
        .route(
            "/research/pots-report/hands",
            post(handlers_research::query_pots_report_hands),
        )
        .route(
            "/research/pots-report/hand-uids",
            post(handlers_research::query_pots_report_hand_uids),
        )
        .route(
            "/research/pots-report/tournament-hands",
            post(handlers_research::query_pots_report_tournament_hands),
        )
        .route(
            "/research/folders",
            get(handlers_research::list_research_folders)
                .post(handlers_research::create_research_folder)
                .put(handlers_research::rename_research_folder)
                .delete(handlers_research::delete_research_folder),
        )
        .route(
            "/research/presets",
            get(handlers_research::list_research_presets)
                .post(handlers_research::upsert_research_preset),
        )
        .route(
            "/research/presets/{preset_id}",
            delete(handlers_research::delete_research_preset),
        )
        .route(
            "/research/presets/{preset_id}/folder",
            patch(handlers_research::move_research_preset_folder),
        )
        .route(
            "/research/presets/{preset_id}/code",
            get(handlers_research::get_research_preset_code),
        )
        .route(
            "/research/presets/{preset_id}/run",
            post(handlers_research::run_research_preset),
        )
        .route("/research/compare", post(handlers_research::compare_subjects))
        .route(
            "/research/spin-report",
            post(handlers_research::spin_report),
        )
        .route(
            "/research/{run_id}",
            get(handlers_research::get_research_run).delete(handlers_research::delete_research_run),
        )
        .route(
            "/research/{run_id}/folder",
            patch(handlers_research::move_research_run_folder),
        )
        .route(
            "/research/{run_id}/export",
            get(handlers_research::export_research_run),
        )
        .route(
            "/research/run-script",
            post(handlers_research::run_research_script),
        )
        // AntiFraud (Real JSON Profiles Only) & Player Marks
        .route(
            "/antifraud/profiles",
            get(handlers_antifraud::list_antifraud_profiles),
        )
        .route("/antifraud/run", post(handlers_antifraud::run_antifraud))
        .route(
            "/antifraud/portrait/{player_id}",
            get(handlers_antifraud::get_player_portrait)
                .post(handlers_antifraud::post_player_portrait),
        )
        .route(
            "/antifraud/similarity",
            post(handlers_antifraud::compute_similarity),
        )
        .route(
            "/antifraud/spin-blast-report",
            post(handlers_antifraud::get_spin_blast_report),
        )
        .route(
            "/marks",
            get(handlers_antifraud::list_marks).post(handlers_antifraud::upsert_mark),
        );

    #[cfg(feature = "cloud")]
    let api = api
        .route(
            "/popups/catalog",
            get(handlers_popup_catalog::list_catalog_popups)
                .post(handlers_popup_catalog::publish_catalog_popup),
        )
        .route(
            "/popups/catalog/{popup_uid}",
            get(handlers_popup_catalog::get_catalog_popup)
                .put(handlers_popup_catalog::update_catalog_popup)
                .delete(handlers_popup_catalog::delete_catalog_popup),
        )
        .route(
            "/popups/catalog/{popup_uid}/like",
            post(handlers_popup_catalog::like_catalog_popup),
        )
        .route(
            "/popups/catalog/{popup_uid}/install",
            post(handlers_popup_catalog::install_catalog_popup),
        )
        // Optional Bulochka.gg Integration (100% user-initiated, local SQLite cache & anti-double-charge)
        .route("/bulochka/status", get(handlers_bulochka::get_status))
        .route("/bulochka/connect", post(handlers_bulochka::connect_key))
        .route(
            "/bulochka/connect/start-browser",
            post(handlers_bulochka::start_browser_connect),
        )
        .route(
            "/bulochka/preferences",
            post(handlers_bulochka::update_preferences),
        )
        .route("/bulochka/disconnect", post(handlers_bulochka::disconnect_key))
        .route("/bulochka/badges", post(handlers_bulochka::get_hand_badges))
        .route(
            "/bulochka/hands/{uid}",
            get(handlers_bulochka::get_hand_bulochka_state),
        )
        .route(
            "/bulochka/hands/{uid}/evaluate",
            post(handlers_bulochka::evaluate_single_hand),
        )
        .route(
            "/bulochka/hands/{uid}/ask",
            post(handlers_bulochka::ask_bulochka_for_hand),
        )
        .route("/bulochka/ask/{ask_id}", get(handlers_bulochka::get_ask_status))
        .route(
            "/bulochka/vychitka/preview",
            post(handlers_bulochka::preview_vychitka),
        )
        .route(
            "/bulochka/vychitka/start",
            post(handlers_bulochka::start_vychitka_upload),
        )
        .route(
            "/bulochka/vychitka/uploads",
            get(handlers_bulochka::list_vychitka_uploads),
        )
        .route(
            "/bulochka/vychitka/sync/{remote_id}",
            post(handlers_bulochka::sync_vychitka_upload),
        )
        .route(
            "/bulochka/vychitka/cabinet",
            get(handlers_bulochka::get_vychitka_cabinet_state),
        )
        .route(
            "/bulochka/vychitka/sync-cabinet",
            post(handlers_bulochka::sync_vychitka_cabinet),
        )
        .route(
            "/bulochka/vychitka/mistakes",
            get(handlers_bulochka::list_vychitka_mistakes),
        )
        .route(
            "/bulochka/vychitka/mark",
            post(handlers_bulochka::mark_vychitka_mistake),
        )
        .route(
            "/bulochka/cabinet/hands/{remote_hand_id}",
            get(handlers_bulochka::get_cabinet_hand),
        )
        .route(
            "/bulochka/cabinet/hands/{remote_hand_id}/state",
            get(handlers_bulochka::get_cabinet_hand_state),
        )
        .route(
            "/bulochka/cabinet/hands/{remote_hand_id}/ask",
            post(handlers_bulochka::ask_cabinet_hand),
        )
        .route(
            "/bulochka/study-sets/preview",
            post(handlers_bulochka::preview_study_set),
        )
        .route(
            "/bulochka/study-sets/start",
            post(handlers_bulochka::start_study_set),
        )
        .route(
            "/bulochka/study-sets",
            get(handlers_bulochka::list_study_sets),
        )
        .route(
            "/bulochka/study-sets/sync",
            post(handlers_bulochka::sync_study_sets_cloud),
        )
        .route(
            "/bulochka/study-folders",
            get(handlers_bulochka::list_study_folders)
                .post(handlers_bulochka::create_study_folder)
                .put(handlers_bulochka::rename_study_folder)
                .delete(handlers_bulochka::delete_study_folder),
        )
        .route(
            "/bulochka/study-sets/{set_id}",
            get(handlers_bulochka::get_study_set_detail)
                .delete(handlers_bulochka::delete_study_set),
        )
        .route(
            "/bulochka/study-sets/{set_id}/folder",
            patch(handlers_bulochka::move_study_set_folder),
        )
        .route(
            "/bulochka/study-sets/{set_id}/cancel",
            post(handlers_bulochka::cancel_study_set),
        )
        .route(
            "/bulochka/study-hands/{eval_key}",
            get(handlers_bulochka::get_study_hand),
        )
        .route(
            "/bulochka/study-hands/{eval_key}/state",
            get(handlers_bulochka::get_study_hand_state),
        )
        .route(
            "/bulochka/study-hands/{eval_key}/ask",
            post(handlers_bulochka::ask_study_hand),
        )
        .route(
            "/windows/bulochka-ask",
            post(handlers_hands::open_bulochka_ask_window),
        )
        // Cryptographically Verified User-Initiated Updates (Ed25519 + SHA-256)
        .route("/updates/status", get(updater::get_status))
        .route("/updates/check", post(updater::check_updates))
        .route("/updates/download", post(updater::download_update))
        .route(
            "/updates/launch-installer",
            post(updater::launch_installer),
        )
        .route("/updates/open-folder", post(updater::open_updates_folder))
        .route("/updates/preferences", post(updater::set_preferences));

    let api = api.fallback(api_not_found);

    let mut router = Router::new().nest("/api", api).with_state(state.clone());

    if let Some(ui_dir) = resolve_ui_dist_dir(&state.config) {
        let index_file = ui_dir.join("index.html");
        let serve = ServeDir::new(ui_dir).fallback(ServeFile::new(index_file));
        router = router.fallback_service(serve);
    }

    router.layer(axum::middleware::from_fn_with_state(
        state,
        localhost_security_middleware,
    ))
}

/// Launches the PokerDesk Axum HTTP server (`pokerdesk serve`) using an explicit `config.sqlite` path.
pub async fn start_server_with_config_path(
    config: ServerConfig,
    config_path: PathBuf,
) -> anyhow::Result<()> {
    let addr: SocketAddr = format!("{}:{}", config.host, config.port).parse()?;
    let state = AppState::new_with_config_path(config, config_path)?;
    handlers_auto_import::spawn_auto_import_worker(state.clone());

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let actual_addr = listener.local_addr()?;
    state.set_bound_port(actual_addr.port());
    if let Ok(tok) = std::env::var("H2N5_API_TOKEN") {
        let trimmed = tok.trim().to_string();
        if !trimmed.is_empty() {
            state.set_api_token(Some(trimmed));
        }
    }
    let app = build_router(state);
    tracing::info!("PokerDesk server listening on http://{actual_addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

/// Launches the PokerDesk Axum HTTP server (`pokerdesk serve`).
pub async fn start_server(config: ServerConfig) -> anyhow::Result<()> {
    let cfg_path = config.resolve_config_path();
    start_server_with_config_path(config, cfg_path).await
}

// ============================================================================
// Live Axum HTTP Integration Tests against Real Temp `.pddb` + Isolated Config
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use pd_h2n::{
        ImportedCell, ImportedCellKind, ImportedPage, ImportedPopup, ResolvedCellStyle,
        TextCellKind,
    };
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pd_server_test_{tag}_{}_{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct HttpResponse {
        status: u16,
        headers: String,
        body: Vec<u8>,
    }

    impl HttpResponse {
        fn json(&self) -> serde_json::Value {
            serde_json::from_slice(&self.body).unwrap_or_else(|e| {
                panic!(
                    "expected JSON body (status={}): {e} | body={}",
                    self.status,
                    String::from_utf8_lossy(&self.body)
                )
            })
        }
    }

    async fn http_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        json_body: Option<&serde_json::Value>,
    ) -> HttpResponse {
        let mut stream = {
            let mut last_err = None;
            let mut connected = None;
            for attempt in 0..6u32 {
                match TcpStream::connect(addr).await {
                    Ok(s) => {
                        connected = Some(s);
                        break;
                    }
                    Err(e) if e.raw_os_error() == Some(10055) && attempt < 5 => {
                        last_err = Some(e);
                        tokio::time::sleep(std::time::Duration::from_millis(50u64 << attempt)).await;
                    }
                    Err(e) => {
                        last_err = Some(e);
                        break;
                    }
                }
            }
            connected.unwrap_or_else(|| panic!("connect live server: {}", last_err.unwrap()))
        };
        let payload = json_body.map(|v| serde_json::to_vec(v).unwrap());
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        if let Some(ref p) = payload {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", p.len()));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        if let Some(ref p) = payload {
            stream.write_all(p).await.unwrap();
        }
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();

        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP response must contain header/body separator");
        let headers = String::from_utf8_lossy(&raw[..split]).to_string();
        let status_line = headers.lines().next().unwrap_or("");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let body = raw[split + 4..].to_vec();
        HttpResponse {
            status,
            headers,
            body,
        }
    }

    async fn spawn_test_server(
        ui_dist: Option<PathBuf>,
        config_path: PathBuf,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: ui_dist,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, config_path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        state.set_bound_port(addr.port());
        let app = build_router(state);
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, handle)
    }

    fn make_synthetic_popup(name: &str) -> ImportedPopup {
        ImportedPopup {
            source_format: "h2n3".to_string(),
            id: "test_popup_9001".to_string(),
            source_id: Some(9001),
            name: name.to_string(),
            layout_version: pd_h2n::CURRENT_POPUP_LAYOUT_VERSION,
            pages: vec![ImportedPage {
                id: "page_1".to_string(),
                title: "Tab\0One".to_string(),
                path: "Tab\0One".to_string(),
                tab_id: 1,
                rows: 2,
                cols: 3,
                cells: vec![
                    ImportedCell {
                        panel_idx: 0,
                        row: 0,
                        col: 0,
                        row_span: 1,
                        col_span: 1,
                        label: Some("Cell\0Lbl".to_string()),
                        content: ImportedCellKind::Text {
                            text: "Header\0Text".to_string(),
                            text_kind: TextCellKind::Plain,
                        },
                        style: ResolvedCellStyle::default(),
                        color_ranges_dependency_id: None,
                        assigned_popup_id: None,
                        display_options: None,
                    },
                    ImportedCell {
                        panel_idx: 0,
                        row: 1,
                        col: 0,
                        row_span: 1,
                        col_span: 1,
                        label: Some("VPIP".to_string()),
                        content: ImportedCellKind::BoundStat {
                            stat_key: "VPIP".to_string(),
                            display: None,
                            display_metric: None,
                            ev_street: None,
                            omit_unit: false,
                        },
                        style: ResolvedCellStyle::default(),
                        color_ranges_dependency_id: None,
                        assigned_popup_id: None,
                        display_options: None,
                    },
                    ImportedCell {
                        panel_idx: 0,
                        row: 1,
                        col: 1,
                        row_span: 1,
                        col_span: 1,
                        label: Some("5Bet".to_string()),
                        content: ImportedCellKind::BoundStat {
                            stat_key: "FIVEBET".to_string(),
                            display: None,
                            display_metric: None,
                            ev_street: None,
                            omit_unit: false,
                        },
                        style: ResolvedCellStyle::default(),
                        color_ranges_dependency_id: None,
                        assigned_popup_id: None,
                        display_options: None,
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    const SAMPLE_PS_HANDS: &str = "\
PokerStars Hand #9000001001:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/20 14:00:00 ET
Table 'Alpha' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: VillainSB ($100.00 in chips)
Seat 3: VillainBB ($100.00 in chips)
VillainSB: posts small blind $0.50
VillainBB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Ah Kh]
Hero: raises $1.50 to $2.50
VillainSB: folds
VillainBB: calls $1.50
*** FLOP *** [7c 6d 2s]
VillainBB: checks
Hero: bets $2.50
VillainBB: folds
Uncalled bet ($2.50) returned to Hero
Hero collected $5.25 from pot
Hero: doesn't show hand
*** SUMMARY ***
Total pot $5.50 | Rake $0.25
Board [7c 6d 2s]
Seat 1: Hero (button) collected ($5.25)
Seat 2: VillainSB (small blind) folded before Flop
Seat 3: VillainBB (big blind) folded on the Flop

PokerStars Hand #9000001002:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/20 14:02:00 ET
Table 'Alpha' 6-max Seat #1 is the button
Seat 1: Hero ($103.00 in chips)
Seat 2: VillainSB ($99.50 in chips)
Seat 3: VillainBB ($97.50 in chips)
VillainSB: posts small blind $0.50
VillainBB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [As Ac]
Hero: raises $1.50 to $2.50
VillainSB: folds
VillainBB: calls $1.50
*** FLOP *** [Qs 8s 2d]
VillainBB: checks
Hero: checks
*** TURN *** [Qs 8s 2d] [4c]
VillainBB: checks
Hero: bets $3.00
VillainBB: calls $3.00
*** RIVER *** [Qs 8s 2d 4c] [9h]
VillainBB: checks
Hero: checks
*** SHOW DOWN ***
VillainBB: shows [Qd Jc] (a pair of Queens)
Hero: shows [As Ac] (a pair of Aces)
Hero collected $11.00 from pot
*** SUMMARY ***
Total pot $11.50 | Rake $0.50
Board [Qs 8s 2d 4c 9h]
Seat 1: Hero (button) showed [As Ac] and won ($11.00) with a pair of Aces
Seat 2: VillainSB (small blind) folded before Flop
Seat 3: VillainBB (big blind) showed [Qd Jc] and lost with a pair of Queens

PokerStars Hand #9000001003:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/20 14:04:00 ET
Table 'Alpha' 6-max Seat #1 is the button
Seat 1: Hero ($108.50 in chips)
Seat 2: VillainSB ($99.00 in chips)
Seat 3: VillainBB ($92.00 in chips)
VillainSB: posts small blind $0.50
VillainBB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [7c 2d]
Hero: folds
VillainSB: folds
Uncalled bet ($0.50) returned to VillainBB
VillainBB collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0.00
Seat 1: Hero (button) folded before Flop (didn't bet)
Seat 2: VillainSB (small blind) folded before Flop
Seat 3: VillainBB (big blind) collected ($1.00)
";

    const SAMPLE_REAL_AF_PROFILE_JSON: &str = r#"{
        "id": "test-real-v1",
        "label": "Test Real JSON Screen",
        "description": "Real test JSON AntiFraud profile (Reduce -> Prove -> Veto).",
        "room": "pokerstars",
        "minHands": 1,
        "statKeys": ["VPIP", "PFR"],
        "values": {
            "vpip": { "statKey": "VPIP", "label": "VPIP" },
            "pfr": { "statKey": "PFR", "label": "PFR" }
        },
        "layers": {
            "reduce": [
                { "id": "vpip-min", "valueKey": "vpip", "op": ">=", "value": 50.0 }
            ],
            "prove": [
                {
                    "id": "pfr-core",
                    "all": [
                        { "valueKey": "pfr", "op": ">=", "value": 50.0 }
                    ]
                }
            ],
            "veto": []
        }
    }"#;

    #[tokio::test]
    async fn live_axum_full_api_end_to_end_against_temp_pddb() {
        let tmp = TempDir::new("e2e");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let db_path = tmp.0.join("live_test.pddb");
        let hh_file = tmp.0.join("sample_ps.txt");
        let ui_dir = tmp.0.join("ui_dist");
        let af_dir = tmp.0.join("af_profiles");
        fs::create_dir_all(&ui_dir).unwrap();
        fs::create_dir_all(&af_dir).unwrap();
        fs::write(ui_dir.join("index.html"), "<!doctype html><title>PokerDesk</title>").unwrap();
        fs::write(&hh_file, SAMPLE_PS_HANDS).unwrap();
        fs::write(af_dir.join("test-real-v1.json"), SAMPLE_REAL_AF_PROFILE_JSON).unwrap();

        let (addr, srv_handle) = spawn_test_server(Some(ui_dir), cfg_path).await;

        // 1. Health, Settings & Static SPA fallback
        let r = http_request(addr, "GET", "/api/health", None).await;
        assert_eq!(r.status, 200);
        assert_eq!(r.json()["status"], "ok");

        let spa = http_request(addr, "GET", "/popups", None).await;
        assert_eq!(spa.status, 200);
        assert!(String::from_utf8_lossy(&spa.body).contains("PokerDesk"));

        let set_get = http_request(addr, "GET", "/api/settings", None).await;
        assert_eq!(set_get.status, 200);
        assert!(set_get.json()["h2n_config_dir"].is_string());

        let set_upd = http_request(
            addr,
            "POST",
            "/api/settings",
            Some(&serde_json::json!({
                "antifraud_profiles_dir": af_dir.display().to_string()
            })),
        )
        .await;
        assert_eq!(set_upd.status, 200);
        assert_eq!(
            set_upd.json()["antifraud_profiles_dir"].as_str().unwrap(),
            af_dir.display().to_string()
        );

        // 2. Clean DB MUST start with ZERO fake popups (NO "Hand2Note 5 Core Popup"!)
        let r = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_path.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(r.status, 200);
        assert_eq!(r.json()["is_active"], true);
        assert!(
            !r.json()["path"].as_str().unwrap().starts_with(r"\\?\"),
            "POST /api/databases must never leak Windows UNC prefix: {}",
            r.json()["path"]
        );

        let pops_clean = http_request(addr, "GET", "/api/popups", None).await;
        assert_eq!(pops_clean.status, 200);
        assert_eq!(
            pops_clean.json()["popups"].as_array().unwrap().len(),
            0,
            "clean database MUST start with ZERO fake popups"
        );

        let dbs = http_request(addr, "GET", "/api/databases", None).await;
        assert_eq!(dbs.status, 200);
        let dbs_j = dbs.json();
        assert_eq!(dbs_j["databases"].as_array().unwrap().len(), 1);
        assert!(
            !dbs_j["active_path"].as_str().unwrap().starts_with(r"\\?\"),
            "GET /api/databases active_path must never leak Windows UNC prefix"
        );
        assert!(
            !dbs_j["databases"][0]["path"]
                .as_str()
                .unwrap()
                .starts_with(r"\\?\"),
            "GET /api/databases databases[0].path must never leak Windows UNC prefix"
        );

        let health_active = http_request(addr, "GET", "/api/health", None).await;
        assert_eq!(health_active.status, 200);
        assert!(
            !health_active.json()["active_db_path"]
                .as_str()
                .unwrap()
                .starts_with(r"\\?\"),
            "GET /api/health active_db_path must never leak Windows UNC prefix"
        );

        // 3. Import real PokerStars hands via sync POST /api/import (All-in EV always ON)
        let imp = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({
                "path": hh_file.display().to_string(),
                "store_raw_text": true,
                "threads": 2
            })),
        )
        .await;
        assert_eq!(imp.status, 200);
        let imp_j = imp.json();
        assert_eq!(imp_j["hands_parsed"], 3);
        assert_eq!(imp_j["hands_inserted"], 3);
        assert_eq!(imp_j["hands_quarantined"], 0);
        assert!(imp_j["db_size_bytes"].as_u64().unwrap() > 0);
        let first_uid = imp_j["first_hand_uid"].as_u64().unwrap();

        // Check bytes_per_hand reported on DatabaseInfoDto
        let dbs_after = http_request(addr, "GET", "/api/databases", None).await;
        assert_eq!(dbs_after.status, 200);
        assert!(dbs_after.json()["databases"][0]["bytes_per_hand"].as_f64().unwrap() > 0.0);

        // 4. Uploads & Quarantine
        let ups = http_request(addr, "GET", "/api/uploads", None).await;
        assert_eq!(ups.status, 200);
        assert_eq!(ups.json()["uploads"].as_array().unwrap().len(), 1);

        let quar = http_request(addr, "GET", "/api/quarantine", None).await;
        assert_eq!(quar.status, 200);
        assert_eq!(quar.json()["total_live_quarantined"], 0);

        // 5. Fast Players list from meta.sqlite::player_summary with live VPIP/PFR/net_bb
        let pl = http_request(addr, "GET", "/api/players?q=Hero", None).await;
        assert_eq!(pl.status, 200);
        let pl_j = pl.json();
        assert_eq!(pl_j["players"].as_array().unwrap().len(), 1);
        let hero_id = pl_j["players"][0]["player_id"].as_u64().unwrap();
        assert_eq!(pl_j["players"][0]["hands"], 3);
        assert!(pl_j["players"][0]["vpip_pct"].as_f64().unwrap() > 60.0);

        // 6. Aliases & Dynamic Cohorts CRUD
        let al = http_request(
            addr,
            "POST",
            "/api/aliases",
            Some(&serde_json::json!({
                "name": "HeroAlias",
                "members": [{ "player_id": hero_id }]
            })),
        )
        .await;
        assert_eq!(al.status, 200);
        let _alias_id = al.json()["alias_id"].as_i64().unwrap();

        let coh = http_request(
            addr,
            "POST",
            "/api/cohorts",
            Some(&serde_json::json!({
                "name": "ActiveHero",
                "mode": "dynamic",
                "rule": {
                    "min_hands": 2,
                    "conditions": [{ "stat_id": "VPIP", "op": ">=", "value": 50.0 }]
                }
            })),
        )
        .await;
        assert_eq!(coh.status, 200);
        assert!(coh.json()["member_count"].as_u64().unwrap() >= 1);

        // 7. Custom Stats CRUD in GlobalConfigStore + Stat Builder Preview + 1-Click Inspector
        let save_cs = http_request(
            addr,
            "POST",
            "/api/stats/custom",
            Some(&serde_json::json!({
                "stat_id": "MY_BTN_CBET",
                "name": "My BTN CBet",
                "kind": "plain",
                "plain": {
                    "id": "MY_BTN_CBET",
                    "scope": "Flop",
                    "positions": ["BTN"],
                    "is_pfa": true,
                    "action_kinds": ["bet"]
                }
            })),
        )
        .await;
        assert_eq!(save_cs.status, 200);
        assert_eq!(save_cs.json()["stat_id"], "MY_BTN_CBET");

        let list_cs = http_request(addr, "GET", "/api/stats/custom", None).await;
        assert_eq!(list_cs.status, 200);
        assert_eq!(list_cs.json()["stats"].as_array().unwrap().len(), 1);

        let cat = http_request(addr, "GET", "/api/stats/catalog", None).await;
        assert_eq!(cat.status, 200);
        assert!(cat.json()["stats"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == "MY_BTN_CBET"));

        // Inspect our saved custom stat directly (no popup_id needed!)
        let insp_custom = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "MY_BTN_CBET",
                "subject": { "kind": "player", "player_id": hero_id },
                "hand_set": "action"
            })),
        )
        .await;
        assert_eq!(insp_custom.status, 200);
        assert_eq!(insp_custom.json()["stat"]["actions"], 1);
        assert_eq!(insp_custom.json()["stat"]["opps"], 2);

        let del_cs = http_request(addr, "DELETE", "/api/stats/custom/MY_BTN_CBET", None).await;
        assert_eq!(del_cs.status, 200);
        assert_eq!(del_cs.json()["deleted"], true);

        // Canonical 1-Click Cell Inspector (histograms + 13x13 + 6 categories + Action/Miss hands)
        let insp = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "CBET_FLOP",
                "subject": { "kind": "player", "player_id": hero_id },
                "hand_set": "action"
            })),
        )
        .await;
        assert_eq!(insp.status, 200);
        let insp_j = insp.json();
        assert_eq!(insp_j["stat"]["actions"], 1);
        assert_eq!(insp_j["stat"]["opps"], 2);
        assert_eq!(insp_j["histograms"].as_array().unwrap().len(), 5);
        assert_eq!(insp_j["matrix"]["cells"].as_array().unwrap().len(), 169);
        assert_eq!(insp_j["categories"]["categories"].as_array().unwrap().len(), 6);
        assert_eq!(insp_j["hands"]["total_count"], 1);

        // Stat Builder Live Preview
        let prev = http_request(
            addr,
            "POST",
            "/api/stats/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_id },
                "mode": "plain",
                "plain": {
                    "id": "MY_BTN_CBET_PREVIEW",
                    "scope": "Flop",
                    "positions": ["BTN"],
                    "is_pfa": true,
                    "action_kinds": ["bet"]
                }
            })),
        )
        .await;
        assert_eq!(prev.status, 200);
        assert_eq!(prev.json()["action_total"], 1);
        assert_eq!(prev.json()["miss_total"], 1);

        // 8. Hand Viewer (H2N Plain + Visual Replayer + live opponent VPIP/PFR + Raw HH)
        let hand = http_request(
            addr,
            "GET",
            &format!("/api/hands/{first_uid}?target_player_id={hero_id}"),
            None,
        )
        .await;
        assert_eq!(hand.status, 200);
        let hand_j = hand.json();
        assert_eq!(hand_j["hand_uid"], first_uid);
        assert_eq!(hand_j["has_raw_text"], true);
        assert_eq!(hand_j["seats"].as_array().unwrap().len(), 3);
        assert_eq!(hand_j["seats"][0]["live_stats"]["hands"].as_u64().unwrap(), 3);
        assert!(!hand_j["steps"].as_array().unwrap().is_empty());
        assert!(hand_j["plain_view"]["plain_text"]
            .as_str()
            .unwrap()
            .contains("PREFLOP"));
        assert!(hand_j["raw_text"]
            .as_str()
            .unwrap()
            .contains("PokerStars Hand #9000001001"));

        // 9. AntiFraud: NEVER exposes fake "pd-core-screen", discovers real JSON profiles, runs them cleanly
        let profs = http_request(addr, "GET", "/api/antifraud/profiles", None).await;
        assert_eq!(profs.status, 200);
        let prof_arr = profs.json()["profiles"].as_array().unwrap().clone();
        assert!(
            !prof_arr.iter().any(|p| p["id"] == "pd-core-screen"
                || p["label"] == "Hand2Note 5 Core Screen"),
            "fake pd-core-screen MUST NOT exist in /api/antifraud/profiles"
        );
        assert!(
            prof_arr.iter().any(|p| p["id"] == "test-real-v1"
                && p["room"] == "pokerstars"
                && p["source_path"].as_str().unwrap().contains("test-real-v1.json")),
            "real JSON AntiFraud profile must be auto-discovered"
        );

        // Requesting deleted fake pd-core-screen MUST return 404 (no silent fallback!)
        let fake_af = http_request(
            addr,
            "POST",
            "/api/antifraud/run",
            Some(&serde_json::json!({
                "profile_id": "pd-core-screen",
                "min_hands": 1
            })),
        )
        .await;
        assert_eq!(fake_af.status, 404);

        let af_run = http_request(
            addr,
            "POST",
            "/api/antifraud/run",
            Some(&serde_json::json!({
                "profile_id": "test-real-v1",
                "min_hands": 1
            })),
        )
        .await;
        assert_eq!(af_run.status, 200);
        let af_j = af_run.json();
        assert_eq!(af_j["evaluated_players"], 3);
        let af_roster = af_j["roster"].as_array().unwrap();
        let review_rows = af_roster
            .iter()
            .filter(|row| row["needs_review"] == true)
            .count();
        assert_eq!(
            af_j["flagged_for_review"].as_u64().unwrap() as usize,
            review_rows,
            "flagged_for_review must exactly match rows with needs_review=true"
        );
        assert_eq!(
            af_j["needs_review"].as_u64().unwrap() as usize,
            review_rows
        );
        for row in af_roster {
            assert_eq!(
                row["needs_review"].as_bool().unwrap(),
                row["verdict"].as_str().unwrap() == "review"
            );
            let why = row["why"].as_str().unwrap();
            assert!(
                !why.contains("pass-reduce")
                    && !why.contains("pass-prove")
                    && !why.contains("pass-veto"),
                "raw internal why token leaked: {why}"
            );
            for rs in row["reasons"].as_array().unwrap() {
                let lbl = rs["label"].as_str().unwrap();
                let thr = rs["threshold"].as_str().unwrap();
                assert!(
                    !lbl.contains("pass-") && !thr.contains("pass-reduce"),
                    "raw internal reason leaked: label={lbl} threshold={thr}"
                );
                assert_ne!(thr, "info", "info axis should not masquerade as rule threshold");
            }
        }

        let port = http_request(
            addr,
            "GET",
            &format!("/api/antifraud/portrait/{hero_id}"),
            None,
        )
        .await;
        assert_eq!(port.status, 200);
        let total_cubes: usize = port.json()["groups"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["cubes"].as_array().unwrap().len())
            .sum();
        assert_eq!(total_cubes, 94);

        let sim = http_request(
            addr,
            "POST",
            "/api/antifraud/similarity",
            Some(&serde_json::json!({ "min_hands": 1 })),
        )
        .await;
        assert_eq!(sim.status, 200);
        assert_eq!(sim.json()["players_compared"], 3);

        let mk = http_request(
            addr,
            "POST",
            "/api/marks",
            Some(&serde_json::json!({
                "room": "pokerstars",
                "player_name": "Hero",
                "mark": "review",
                "note": "Check flop bet size"
            })),
        )
        .await;
        assert_eq!(mk.status, 200);
        assert_eq!(mk.json()["mark"], "review");

        let mks = http_request(addr, "GET", "/api/marks", None).await;
        assert_eq!(mks.status, 200);
        assert_eq!(mks.json()["marks"].as_array().unwrap().len(), 1);

        // 10. Research runs list + Rollback + Compact
        let res_list = http_request(addr, "GET", "/api/research", None).await;
        assert_eq!(res_list.status, 200);

        let ups_list = http_request(addr, "GET", "/api/uploads", None).await;
        assert_eq!(ups_list.status, 200);
        let db_uuid = ups_list.json()["db_uuid"].as_str().unwrap().to_string();
        let rb = http_request(
            addr,
            "POST",
            "/api/uploads/1/rollback",
            Some(&serde_json::json!({ "expected_db_uuid": db_uuid })),
        )
        .await;
        assert_eq!(rb.status, 200);
        assert_eq!(rb.json()["rolled_back"], true);

        let comp = http_request(addr, "POST", "/api/compact", None).await;
        assert_eq!(comp.status, 200);
        assert_eq!(comp.json()["hands_purged"], 3);

        // Verify security headers are present and open wildcard CORS is absent
        let hdrs_lc = r.headers.to_ascii_lowercase();
        assert!(
            hdrs_lc.contains("x-content-type-options: nosniff"),
            "security header missing: {}",
            r.headers
        );
        assert!(
            !hdrs_lc.contains("access-control-allow-origin"),
            "wildcard/unsolicited ACAO must not be emitted: {}",
            r.headers
        );

        // Verify clean JSON error envelope on unknown /api/* route
        let missing = http_request(addr, "GET", "/api/does-not-exist", None).await;
        assert_eq!(missing.status, 404);
        assert_eq!(missing.json()["error"]["code"], "NOT_FOUND");

        srv_handle.abort();
    }

    #[tokio::test]
    async fn live_axum_streaming_async_import_no_raw_and_shared_global_config() {
        let tmp = TempDir::new("stream_shared");
        let cfg_path = tmp.0.join("shared_config.sqlite");
        let db_a = tmp.0.join("db_a.pddb");
        let db_b = tmp.0.join("db_b_legacy.pddb");
        let hh_file = tmp.0.join("sample_ps.txt");
        fs::write(&hh_file, SAMPLE_PS_HANDS).unwrap();

        // Seed db_b as a legacy DB containing 1 fake builtin popup (must be skipped!) and 1 real popup with NUL bytes
        {
            let mut db = pd_storage::Database::open_or_create(&db_b).unwrap();
            let fake_builtin = make_synthetic_popup("Hand2Note 5 Core Popup");
            db.upsert_popup(
                "Hand2Note 5 Core Popup",
                "builtin",
                &serde_json::to_string(&fake_builtin).unwrap(),
                "{}",
            )
            .unwrap();
            let real_nul = make_synthetic_popup("Nul\0Popup");
            db.upsert_popup(
                "Nul\0Popup",
                "h2n3",
                &serde_json::to_string(&real_nul).unwrap(),
                "{}",
            )
            .unwrap();
        }

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;

        // 1. Open db_a & start async streaming import with store_raw_text = false!
        let open_a = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_a.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_a.status, 200);

        let start = http_request(
            addr,
            "POST",
            "/api/import/start",
            Some(&serde_json::json!({
                "path": hh_file.display().to_string(),
                "store_raw_text": false,
                "threads": 2
            })),
        )
        .await;
        assert_eq!(start.status, 200);
        let job_id = start.json()["job_id"].as_str().unwrap().to_string();

        // Poll GET /api/import/jobs/{job_id} until done
        let mut final_job = serde_json::Value::Null;
        for _ in 0..100 {
            let poll = http_request(addr, "GET", &format!("/api/import/jobs/{job_id}"), None).await;
            assert_eq!(poll.status, 200);
            let j = poll.json();
            if j["status"] != "running" {
                final_job = j;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(final_job["status"], "done", "job status={final_job}");
        assert_eq!(final_job["hands_parsed"], 3);
        assert_eq!(final_job["hands_inserted"], 3);
        assert_eq!(final_job["hands_quarantined"], 0);
        assert_eq!(final_job["files_done"], 1);
        assert_eq!(final_job["files_total"], 1);
        assert_eq!(final_job["store_raw_text"], false);
        assert!(final_job["db_size_bytes"].as_u64().unwrap() > 0);
        assert!(final_job["upload_id"].as_u64().is_some());

        let jobs_list = http_request(addr, "GET", "/api/import/jobs", None).await;
        assert_eq!(jobs_list.status, 200);
        assert_eq!(jobs_list.json()["jobs"].as_array().unwrap().len(), 1);

        // Cancel endpoint works cleanly (idempotent on finished job, 404 on unknown)
        let cancel_ok =
            http_request(addr, "POST", &format!("/api/import/jobs/{job_id}/cancel"), None).await;
        assert_eq!(cancel_ok.status, 200);
        let cancel_missing =
            http_request(addr, "POST", "/api/import/jobs/nonexistent/cancel", None).await;
        assert_eq!(cancel_missing.status, 404);

        // 2. Hand Viewer on store_raw_text=false MUST still produce full plain_view + steps + seats, raw_text: null!
        let drill_no_raw = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "VPIP",
                "subject": { "kind": "all" },
                "hand_set": "action"
            })),
        )
        .await;
        assert_eq!(drill_no_raw.status, 200);
        let first_uid = drill_no_raw.json()["hands"]["items"][0]["hand_uid"]
            .as_u64()
            .unwrap();
        let hand = http_request(addr, "GET", &format!("/api/hands/{first_uid}"), None).await;
        assert_eq!(hand.status, 200);
        let hj = hand.json();
        assert_eq!(hj["has_raw_text"], false);
        assert!(hj["raw_text"].is_null(), "raw_text must be null when not stored");
        assert_eq!(hj["seats"].as_array().unwrap().len(), 3);
        assert!(!hj["steps"].as_array().unwrap().is_empty());
        assert!(hj["plain_view"]["plain_text"]
            .as_str()
            .unwrap()
            .contains("PREFLOP"));

        // 3. Open legacy db_b -> migrates ONLY real non-builtin popup into shared GlobalConfigStore!
        let open_b = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_b.display().to_string(),
                "create_if_missing": false,
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_b.status, 200);

        // Switch back to db_a -> shared popup MUST still be visible across DBs!
        let act_a = http_request(
            addr,
            "POST",
            "/api/databases/active",
            Some(&serde_json::json!({ "path": db_a.display().to_string() })),
        )
        .await;
        assert_eq!(act_a.status, 200);

        let pops = http_request(addr, "GET", "/api/popups", None).await;
        assert_eq!(pops.status, 200);
        let pop_list = pops.json()["popups"].as_array().unwrap().clone();
        assert_eq!(
            pop_list.len(),
            1,
            "only real non-builtin legacy popup should migrate; fake builtin must be skipped: {pop_list:?}"
        );
        let migrated_id = pop_list[0]["popup_id"].as_i64().unwrap();
        assert_eq!(pop_list[0]["name"], "NulPopup");

        // Verify NUL sanitization on GET /api/popups/{id}
        let det = http_request(addr, "GET", &format!("/api/popups/{migrated_id}"), None).await;
        assert_eq!(det.status, 200);
        let det_raw = String::from_utf8_lossy(&det.body);
        assert!(!det_raw.contains("\\u0000"), "NUL leaked in popup detail: {det_raw}");
        let det_j = det.json();
        assert_eq!(det_j["name"], "NulPopup");
        assert_eq!(det_j["pages"][0]["title"], "TabOne");
        assert_eq!(det_j["pages"][0]["cells"][0]["text"], "HeaderText");

        // Evaluate shared popup against db_a (honest "--" on 5Bet with 0 opps!)
        let pl = http_request(addr, "GET", "/api/players?q=Hero", None).await;
        let hero_id = pl.json()["players"][0]["player_id"].as_u64().unwrap();
        let eval = http_request(
            addr,
            "POST",
            &format!("/api/popups/{migrated_id}/evaluate"),
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_id }
            })),
        )
        .await;
        assert_eq!(eval.status, 200);
        let eval_j = eval.json();
        assert_eq!(eval_j["total_hands"], 3);
        assert_eq!(eval_j["cells"]["page_1:1:0"]["actions"], 2);
        assert_eq!(eval_j["cells"]["page_1:1:0"]["opps"], 3);
        assert_eq!(eval_j["cells"]["page_1:1:1"]["no_data"], true);
        assert_eq!(eval_j["cells"]["page_1:1:1"]["display"], "--");
        assert!(eval_j["cells"]["page_1:1:1"]["value"].is_null());

        // Real OOXML .xlsx export from shared popup
        let xlsx = http_request(
            addr,
            "GET",
            &format!("/api/popups/{migrated_id}/export-xlsx?subject_kind=player&subject_id={hero_id}"),
            None,
        )
        .await;
        assert_eq!(xlsx.status, 200);
        assert_eq!(&xlsx.body[..4], b"PK\x03\x04", "must download real OOXML .xlsx ZIP");

        // Delete popup from GlobalConfigStore
        let del = http_request(addr, "DELETE", &format!("/api/popups/{migrated_id}"), None).await;
        assert_eq!(del.status, 200);
        assert_eq!(del.json()["deleted"], true);

        let pops_after = http_request(addr, "GET", "/api/popups", None).await;
        assert_eq!(pops_after.json()["popups"].as_array().unwrap().len(), 0);

        srv_handle.abort();
    }

    #[tokio::test]
    async fn live_axum_research_python_script_and_h2n3_popup_eval_and_1click_inspect() {
        let tmp = TempDir::new("script_h2n");
        let cfg_path = tmp.0.join("h2n_config.sqlite");
        let db_path = tmp.0.join("script_test.pddb");
        let hh_file = tmp.0.join("sample_ps.txt");
        let py_file = tmp.0.join("test_research.py");
        fs::write(&hh_file, SAMPLE_PS_HANDS).unwrap();

        // Python script reading POKERDESK_DB & staging a research_run JSON in POKERDESK_RUN_OUTPUT_DIR, printing marker
        fs::write(
            &py_file,
            r#"import os, json, sys
stage_dir = os.environ["POKERDESK_RUN_OUTPUT_DIR"]
exec_id = os.environ["POKERDESK_EXECUTION_ID"]
payload = {"rows": [{"label": "Flop CBet", "mean": 50.0, "n": 2, "min": 0.0, "max": 100.0, "sigma": 50.0}]}
staged = {
    "execution_id": exec_id,
    "title": "Py Script Audit",
    "kind": "table",
    "script_path": __file__,
    "script_hash": "hash123",
    "params": {"args": sys.argv[1:]},
    "payload": payload,
}
with open(os.path.join(stage_dir, f"{exec_id}_001.json"), "w", encoding="utf-8") as f:
    json.dump(staged, f)
print("PY_RESEARCH_OK", " ".join(sys.argv[1:]))
"#,
        )
        .unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;

        let r = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_path.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(r.status, 200);

        let imp = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({ "path": hh_file.display().to_string() })),
        )
        .await;
        assert_eq!(imp.status, 200);

        // Execute Python script via POST /api/research/run-script
        let run = http_request(
            addr,
            "POST",
            "/api/research/run-script",
            Some(&serde_json::json!({
                "script_path": py_file.display().to_string(),
                "args": ["--tag", "live"]
            })),
        )
        .await;
        assert_eq!(run.status, 200);
        let run_j = run.json();
        assert_eq!(run_j["success"], true);
        assert!(run_j["stdout"].as_str().unwrap().contains("PY_RESEARCH_OK --tag live"));
        assert_eq!(run_j["new_runs"].as_array().unwrap().len(), 1);
        let run_id = run_j["new_runs"][0]["run_id"].as_i64().unwrap();

        let detail = http_request(addr, "GET", &format!("/api/research/{run_id}"), None).await;
        assert_eq!(detail.status, 200);
        assert_eq!(detail.json()["title"], "Py Script Audit");
        assert_eq!(detail.json()["payload"]["rows"][0]["n"], 2);

        // Expression Stat Builder preview
        let expr_prev = http_request(
            addr,
            "POST",
            "/api/stats/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "all" },
                "mode": "expression",
                "expression": { "id": "VPIP_MINUS_PFR", "formula": "Value(VPIP) - Value(PFR)" }
            })),
        )
        .await;
        assert_eq!(expr_prev.status, 200);
        assert_eq!(expr_prev.json()["stat"]["no_data"], false);

        // Live H2N3 Config scan + import into GlobalConfigStore + evaluate + 1-Click Cell Inspector on H2N3 cells!
        let h2n_dir = PathBuf::from(DEFAULT_H2N_CONFIG_DIR);
        if h2n_dir.is_dir() {
            let scan = http_request(addr, "GET", "/api/h2n/scan", None).await;
            assert_eq!(scan.status, 200);
            let scan_j = scan.json();
            let popups_arr = scan_j["popups"].as_array();
            let has_cl2 = popups_arr
                .is_some_and(|arr| arr.iter().any(|p| p["name"] == "CL_2_CHECK"));
            let target_name = if has_cl2 {
                assert!(scan_j["stats"]["popup_profiles"].as_u64().unwrap() >= 50);
                Some("CL_2_CHECK".to_string())
            } else {
                popups_arr
                    .and_then(|arr| arr.first())
                    .and_then(|p| p["name"].as_str())
                    .map(String::from)
            };

            if let Some(target_name) = target_name {
                let imp_h2n = http_request(
                    addr,
                    "POST",
                    "/api/h2n/import",
                    Some(&serde_json::json!({ "names": [target_name] })),
                )
                .await;
                assert_eq!(imp_h2n.status, 200);
                let h2n_pid = imp_h2n.json()["imported"][0]["popup_id"].as_i64().unwrap();

                let h2n_detail =
                    http_request(addr, "GET", &format!("/api/popups/{h2n_pid}"), None).await;
                assert_eq!(h2n_detail.status, 200);
                assert!(
                    !String::from_utf8_lossy(&h2n_detail.body).contains("\\u0000"),
                    "GET /api/popups/{{id}} must strip stray NUL bytes"
                );

                let ev_h2n = http_request(
                    addr,
                    "POST",
                    &format!("/api/popups/{h2n_pid}/evaluate"),
                    Some(&serde_json::json!({ "subject": { "kind": "all" } })),
                )
                .await;
                assert_eq!(ev_h2n.status, 200);
                assert!(
                    !String::from_utf8_lossy(&ev_h2n.body).contains("\\u0000"),
                    "POST /api/popups/{{id}}/evaluate must strip stray NUL bytes"
                );
                assert!(ev_h2n.json()["total_hands"].as_u64().unwrap() > 0);

                // Pick a real H2N3 stat cell (`h2n_f_<id>` or `h2n_e_<id>`) from the imported popup and run 1-Click Inspect!
                let det_j = h2n_detail.json();
                if let Some(first_h2n_stat) = det_j["pages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|p| p["cells"].as_array().unwrap().iter())
                    .find_map(|c| {
                        if c["kind"] == "stat" && c["inspectable"] == true {
                            c["stat_id"].as_str().map(String::from)
                        } else {
                            None
                        }
                    })
                {
                    let insp_h2n = http_request(
                        addr,
                        "POST",
                        "/api/stats/inspect",
                        Some(&serde_json::json!({
                            "popup_id": h2n_pid,
                            "stat_id": first_h2n_stat,
                            "subject": { "kind": "all" },
                            "hand_set": "opp"
                        })),
                    )
                    .await;
                    assert_eq!(
                        insp_h2n.status,
                        200,
                        "1-click inspect failed on H2N3 cell {first_h2n_stat}: {}",
                        String::from_utf8_lossy(&insp_h2n.body)
                    );
                    let insp_j = insp_h2n.json();
                    assert_eq!(insp_j["histograms"].as_array().unwrap().len(), 5);
                    assert_eq!(insp_j["matrix"]["cells"].as_array().unwrap().len(), 169);
                    assert_eq!(insp_j["categories"]["categories"].as_array().unwrap().len(), 6);

                    // Also verify `h2n:<num>` shorthand resolves natively on the same H2N3 popup!
                    if let Some(num) = first_h2n_stat
                        .strip_prefix("h2n_f_")
                        .or_else(|| first_h2n_stat.strip_prefix("h2n_e_"))
                    {
                        let insp_short = http_request(
                            addr,
                            "POST",
                            "/api/stats/inspect",
                            Some(&serde_json::json!({
                                "popup_id": h2n_pid,
                                "stat_id": format!("h2n:{num}"),
                                "subject": { "kind": "all" },
                                "hand_set": "opp"
                            })),
                        )
                        .await;
                        assert_eq!(insp_short.status, 200);
                    }
                } else if has_cl2 {
                    panic!("CL_2_CHECK must have at least one inspectable H2N3 stat cell");
                }
            }
        }

        srv_handle.abort();
    }

    #[tokio::test]
    async fn live_axum_global_research_presets_embedded_run_and_portable_pack() {
        let tmp = TempDir::new("research_presets");
        let cfg_path = tmp.0.join("shared_config.sqlite");
        let db_a = tmp.0.join("db_a.pddb");
        let db_b = tmp.0.join("db_b.pddb");
        let hh_file = tmp.0.join("sample_ps.txt");
        let py_file = tmp.0.join("portable_research.py");
        let pack_file = tmp.0.join("shared.pdpack.json");
        fs::write(&hh_file, SAMPLE_PS_HANDS).unwrap();

        fs::write(
            &py_file,
            r#"import os, json, sys
stage_dir = os.environ["POKERDESK_RUN_OUTPUT_DIR"]
exec_id = os.environ["POKERDESK_EXECUTION_ID"]
payload = {"rows": [{"label": "Portable Template", "mean": 42.0, "n": 3}]}
staged = {
    "execution_id": exec_id,
    "title": "Portable Preset Output",
    "kind": "table",
    "script_path": __file__,
    "script_hash": "h_portable",
    "params": {"args": sys.argv[1:]},
    "payload": payload,
}
with open(os.path.join(stage_dir, f"{exec_id}_001.json"), "w", encoding="utf-8") as f:
    json.dump(staged, f)
print("PORTABLE_PRESET_OK", " ".join(sys.argv[1:]))
"#,
        )
        .unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;

        // 1. Create DB A + import sample hands
        let r_a = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_a.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(r_a.status, 200);
        let imp_a = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({ "path": hh_file.display().to_string() })),
        )
        .await;
        assert_eq!(imp_a.status, 200);

        // 2. Save Python script preset (auto-embeds source) + Compare Matrix preset
        let save_py = http_request(
            addr,
            "POST",
            "/api/research/presets",
            Some(&serde_json::json!({
                "name": "3BP Turn Template",
                "kind": "script",
                "script_path": py_file.display().to_string(),
                "params": { "args": ["--mode", "mtt"] },
                "description": "Reusable across every DB",
                "embed_script_code": true
            })),
        )
        .await;
        assert_eq!(save_py.status, 200);
        let py_preset_j = save_py.json();
        let py_preset_id = py_preset_j["preset_id"].as_i64().unwrap();
        assert_eq!(py_preset_j["has_embedded_code"], true);
        assert_eq!(py_preset_j["script_exists"], true);
        // Raw source code must be stripped from DTO payload
        assert!(py_preset_j["params"].get("script_code").is_none());

        let save_cmp = http_request(
            addr,
            "POST",
            "/api/research/presets",
            Some(&serde_json::json!({
                "name": "MTT Core Matrix",
                "kind": "compare_matrix",
                "params": {
                    "transposed": true,
                    "stats": [
                        { "stat_id": "VPIP", "label": "VPIP" },
                        { "stat_id": "PFR", "label": "PFR" }
                    ]
                }
            })),
        )
        .await;
        assert_eq!(save_cmp.status, 200);
        let cmp_preset_id = save_cmp.json()["preset_id"].as_i64().unwrap();

        // 3. Switch to brand-new DB B & delete original .py file on disk!
        let r_b = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_b.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(r_b.status, 200);
        fs::remove_file(&py_file).unwrap();

        // Both global presets MUST still appear in DB B
        let list_all = http_request(addr, "GET", "/api/research/presets", None).await;
        assert_eq!(list_all.status, 200);
        assert_eq!(list_all.json()["presets"].as_array().unwrap().len(), 2);

        // Execute the Python preset on DB B even though original .py was deleted (uses materialized embedded code!)
        let run_p = http_request(
            addr,
            "POST",
            &format!("/api/research/presets/{py_preset_id}/run"),
            Some(&serde_json::json!({})),
        )
        .await;
        assert_eq!(run_p.status, 200, "run failed: {}", String::from_utf8_lossy(&run_p.body));
        let run_pj = run_p.json();
        assert_eq!(run_pj["success"], true);
        assert!(run_pj["stdout"].as_str().unwrap().contains("PORTABLE_PRESET_OK --mode mtt"));
        assert_eq!(run_pj["new_runs"].as_array().unwrap().len(), 1);
        assert_eq!(run_pj["new_runs"][0]["title"], "Portable Preset Output");

        // Verify DB B now has 1 saved report, while DB A still has 0
        let runs_b = http_request(addr, "GET", "/api/research", None).await;
        assert_eq!(runs_b.json()["runs"].as_array().unwrap().len(), 1);

        // 4. Export portable .pdpack.json including research presets -> delete both -> import back!
        let exp = http_request(
            addr,
            "POST",
            "/api/config/export",
            Some(&serde_json::json!({
                "include_all_popups": false,
                "include_custom_stats": false,
                "include_sizing_buckets": false,
                "include_research_presets": true,
                "output_path": pack_file.display().to_string()
            })),
        )
        .await;
        assert_eq!(exp.status, 200);
        assert_eq!(exp.json()["research_presets_count"], 2);

        let d1 = http_request(addr, "DELETE", &format!("/api/research/presets/{py_preset_id}"), None).await;
        let d2 = http_request(addr, "DELETE", &format!("/api/research/presets/{cmp_preset_id}"), None).await;
        assert_eq!(d1.json()["deleted"], true);
        assert_eq!(d2.json()["deleted"], true);

        let list_empty = http_request(addr, "GET", "/api/research/presets", None).await;
        assert_eq!(list_empty.json()["presets"].as_array().unwrap().len(), 0);

        let imp_pack = http_request(
            addr,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({
                "file_path": pack_file.display().to_string(),
                "import_popups": false,
                "import_custom_stats": false,
                "import_sizing_buckets": false,
                "import_research_presets": true
            })),
        )
        .await;
        assert_eq!(imp_pack.status, 200);
        assert_eq!(imp_pack.json()["research_presets_imported"], 2);

        let list_restored = http_request(addr, "GET", "/api/research/presets", None).await;
        let restored_arr = list_restored.json()["presets"].as_array().unwrap().clone();
        assert_eq!(restored_arr.len(), 2);
        assert!(restored_arr.iter().any(|p| p["name"] == "3BP Turn Template" && p["has_embedded_code"] == true));
        assert!(restored_arr.iter().any(|p| p["name"] == "MTT Core Matrix" && p["kind"] == "compare_matrix"));

        srv_handle.abort();
    }

    #[tokio::test]
    async fn recent_databases_persist_across_restart_and_delete_removes_db() {
        let tmp = TempDir::new("recent_dbs_restart");
        let cfg_path = tmp.0.join("config.sqlite");
        let db1 = tmp.0.join("alpha.pddb");
        let db2 = tmp.0.join("beta.pddb");
        let db3 = tmp.0.join("gamma.pddb");
        let not_a_db = tmp.0.join("not_a_db");
        fs::create_dir_all(&not_a_db).unwrap();
        fs::write(not_a_db.join("keep.txt"), b"important").unwrap();

        // Session 1: create & switch across 3 databases, ending on `gamma.pddb`
        {
            let state = AppState::new_with_config_path(
                ServerConfig {
                    host: "127.0.0.1".into(),
                    port: 0,
                    initial_db: Some(db1.clone()),
                    ui_dist_dir: None,
                    default_h2n_config: tmp.0.join("no_h2n"),
                    dll_path: None,
                },
                cfg_path.clone(),
            )
            .unwrap();
            let _ = state.open_or_create_db(&db2, true, true).unwrap();
            let _ = state.open_or_create_db(&db3, true, true).unwrap();
        }

        // Session 2 (simulated restart): open ONLY `gamma.pddb` as initial_db
        let state2 = AppState::new_with_config_path(
            ServerConfig {
                host: "127.0.0.1".into(),
                port: 0,
                initial_db: Some(db3.clone()),
                ui_dist_dir: None,
                default_h2n_config: tmp.0.join("no_h2n"),
                dll_path: None,
            },
            cfg_path.clone(),
        )
        .unwrap();
        let app = build_router(state2);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let list = http_request(addr, "GET", "/api/databases", None).await;
        assert_eq!(list.status, 200);
        let dbs = list.json()["databases"].as_array().unwrap().clone();
        assert_eq!(dbs.len(), 3, "all 3 databases must survive app restart: {dbs:?}");
        assert_eq!(dbs[0]["name"], "gamma.pddb");
        assert_eq!(dbs[0]["is_active"], true);
        let names: Vec<String> = dbs
            .iter()
            .map(|d| d["name"].as_str().unwrap().to_string())
            .collect();
        assert!(names.contains(&"alpha.pddb".to_string()));
        assert!(names.contains(&"beta.pddb".to_string()));

        // Activating an inactive persisted DB works seamlessly (now `alpha.pddb` is active, `gamma.pddb` is open-inactive)
        let act = http_request(
            addr,
            "POST",
            "/api/databases/active",
            Some(&serde_json::json!({ "path": db1.display().to_string() })),
        )
        .await;
        assert_eq!(act.status, 200);
        assert_eq!(act.json()["name"], "alpha.pddb");
        assert_eq!(act.json()["is_active"], true);

        // Deleting an inactive persisted DB (`beta.pddb`, never opened in Session 2) removes list entry AND folder on disk
        let del = http_request(
            addr,
            "POST",
            "/api/databases/delete",
            Some(&serde_json::json!({ "path": db2.display().to_string() })),
        )
        .await;
        assert_eq!(del.status, 200, "delete inactive beta.pddb failed: {}", String::from_utf8_lossy(&del.body));
        assert!(del.json()["freed_bytes"].as_u64().unwrap() > 0);
        assert!(!db2.exists(), "deleted DB directory must be removed from disk");

        // Deleting a previously-opened inactive DB (`gamma.pddb`) must cleanly drop Windows handles and delete disk folder
        let del_open = http_request(
            addr,
            "POST",
            "/api/databases/delete",
            Some(&serde_json::json!({ "path": db3.display().to_string() })),
        )
        .await;
        assert_eq!(del_open.status, 200, "delete previously-open gamma.pddb failed: {}", String::from_utf8_lossy(&del_open.body));
        assert!(!db3.exists(), "previously-open inactive DB directory must be removed from disk");

        let list2 = http_request(addr, "GET", "/api/databases", None).await;
        assert_eq!(list2.json()["databases"].as_array().unwrap().len(), 1);
        assert_eq!(list2.json()["databases"][0]["name"], "alpha.pddb");

        // Active DB cannot be deleted directly
        let del_active = http_request(
            addr,
            "POST",
            "/api/databases/delete",
            Some(&serde_json::json!({ "path": db1.display().to_string() })),
        )
        .await;
        assert_eq!(del_active.status, 400);
        assert!(db1.join("manifest.json").is_file());

        // Safety guard: arbitrary non-.pddb directories MUST be rejected and untouched
        let del_other = http_request(
            addr,
            "POST",
            "/api/databases/delete",
            Some(&serde_json::json!({ "path": not_a_db.display().to_string() })),
        )
        .await;
        assert_eq!(del_other.status, 400);
        assert!(not_a_db.join("keep.txt").is_file(), "non-.pddb directory must NEVER be deleted");

        srv_handle.abort();
    }

    #[tokio::test]
    async fn large_multi_segment_db_delete_returns_immediately_and_purges_in_background() {
        let tmp = TempDir::new("large_async_delete");
        let cfg_path = tmp.0.join("config.sqlite");
        let active_db = tmp.0.join("active.pddb");
        let large_db = tmp.0.join("large_20_segs.pddb");

        let state = AppState::new_with_config_path(
            ServerConfig {
                host: "127.0.0.1".into(),
                port: 0,
                initial_db: Some(active_db.clone()),
                ui_dist_dir: None,
                default_h2n_config: tmp.0.join("no_h2n"),
                dll_path: None,
            },
            cfg_path,
        )
        .unwrap();

        {
            let _ = pd_storage::Database::open_or_create(&large_db).unwrap();
        }
        let segs_root = large_db.join("segments");
        for i in 1..=20u32 {
            let sd = segs_root.join(format!("seg_{i:06}"));
            fs::create_dir_all(&sd).unwrap();
            fs::write(sd.join("hands.bin"), b"dummy").unwrap();
            fs::write(sd.join("events.zst"), b"dummy").unwrap();
        }

        let freed = state.delete_database(&large_db).unwrap();
        assert_eq!(freed, 0, "uncached >16-seg DB skips slow pre-scan and returns immediately");
        assert!(!large_db.exists(), "target DB folder must disappear immediately via atomic rename");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let leftover = fs::read_dir(&tmp.0)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().contains(".deleting."));
            if !leftover {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "background purge did not finish removing .deleting directory"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    #[tokio::test]
    async fn h2n3_prior_street_ip_oop_last_action_and_replayer_deal_steps_and_net_profit() {
        use pd_h2n::{
            compile_h2n_filter, ActionInFilter, ActionParam, ActionRow, FilterEntity,
            H2nActionType, H2nStreet, MultiEntityHeader, RangeF64, StreetDetails, StreetFilter,
        };
        use pd_stats::{QueryFilter, StatEngine, StatRegistry, Subject};

        let tmp = TempDir::new("h2n_p2_p4_replayer");
        let db_dir = tmp.0.join("reg.pddb");
        let cfg_path = tmp.0.join("config.sqlite");

        // 7 realistic PokerStars 6-max hands testing every postflop/all-in edge case:
        // H1 (91001): Hero BTN opens, BB calls. Flop BB X, Hero B, BB C. Turn BB X, Hero X. River BB X, Hero B (IP BXB -> MATCH!)
        // H2 (91002): Hero SB opens (OOP!), BB calls. Flop Hero B, BB C. Turn Hero X, BB X. River Hero B (OOP BXB -> REJECT IP!)
        // H3 (91003): Hero BTN opens, BB 3bets, Hero calls (3BP!). Flop BB X, Hero B, BB C. Turn BB X, Hero X. River BB X, Hero B (3BP -> REJECT SRP p4!)
        // H4 (91004): Villain BTN opens, Hero BB calls (OOP). Flop Hero X, BTN X. Turn Hero X, BTN X. River Hero B (OOP XXB Action -> MATCH!)
        // H5 (91005): Villain BTN opens, Hero BB calls (OOP). Flop Hero X, BTN X. Turn Hero X, BTN X. River Hero X (OOP XXB Miss -> MATCH!)
        // H6 (91006): Villain BTN opens, Hero BB calls (OOP). Flop Hero X, BTN X. Turn Hero X, BTN B, Hero C (Turn X-C!). River Hero X (MUST BE REJECTED from OOP XXB Action AND Miss!)
        // H7 (91007): Villain CO opens, Hero BTN calls (IP!). Flop CO X, Hero X. Turn CO X, Hero X. River CO X, Hero B (IP XXB -> REJECT OOP p75!)
        // H8 (91008): Hero CO raises $2.50, folds around (test net profit in plain_text = +1.50 bb, NOT gross 2.50/3.50!)
        let hh = "\
PokerStars Hand #9100001001:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/28 12:00:01 ET
Table 'T1' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: VillSB ($100.00 in chips)
Seat 3: VillBB ($100.00 in chips)
VillSB: posts small blind $0.50
VillBB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Ah Kh]
Hero: raises $1.50 to $2.50
VillSB: folds
VillBB: calls $1.50
*** FLOP *** [Qs 7d 4c]
VillBB: checks
Hero: bets $2.00
VillBB: calls $2.00
*** TURN *** [Qs 7d 4c] [8s]
VillBB: checks
Hero: checks
*** RIVER *** [Qs 7d 4c 8s] [Ad]
VillBB: checks
Hero: bets $6.00
VillBB: folds
Uncalled bet ($6.00) returned to Hero
Hero collected $9.00 from pot
Hero: doesn't show hand
*** SUMMARY ***
Total pot $9.50 | Rake $0.50
Board [Qs 7d 4c 8s Ad]
Seat 1: Hero (button) collected ($9.00)
Seat 2: VillSB (small blind) folded before Flop
Seat 3: VillBB (big blind) folded on the River

PokerStars Hand #9100001002:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/28 12:00:02 ET
Table 'T1' 6-max Seat #1 is the button
Seat 1: VillBTN ($100.00 in chips)
Seat 2: Hero ($100.00 in chips)
Seat 3: VillBB ($100.00 in chips)
Hero: posts small blind $0.50
VillBB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [6c 7d]
VillBTN: folds
Hero: raises $2.00 to $3.00
VillBB: calls $2.00
*** FLOP *** [Qs 7h 4s]
Hero: bets $2.00
VillBB: calls $2.00
*** TURN *** [Qs 7h 4s] [8c]
Hero: checks
VillBB: checks
*** RIVER *** [Qs 7h 4s 8c] [As]
Hero: bets $6.00
VillBB: folds
Uncalled bet ($6.00) returned to Hero
Hero collected $9.50 from pot
Hero: doesn't show hand
*** SUMMARY ***
Total pot $10.00 | Rake $0.50
Board [Qs 7h 4s 8c As]
Seat 1: VillBTN (button) folded before Flop
Seat 2: Hero (small blind) collected ($9.50)
Seat 3: VillBB (big blind) folded on the River

PokerStars Hand #9100001003:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/28 12:00:03 ET
Table 'T1' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: VillSB ($100.00 in chips)
Seat 3: VillBB ($100.00 in chips)
VillSB: posts small blind $0.50
VillBB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Kd Qd]
Hero: raises $1.50 to $2.50
VillSB: folds
VillBB: raises $7.50 to $10.00
Hero: calls $7.50
*** FLOP *** [Qs 7d 4c]
VillBB: checks
Hero: bets $6.00
VillBB: calls $6.00
*** TURN *** [Qs 7d 4c] [8s]
VillBB: checks
Hero: checks
*** RIVER *** [Qs 7d 4c 8s] [2d]
VillBB: checks
Hero: bets $12.00
VillBB: folds
Uncalled bet ($12.00) returned to Hero
Hero collected $31.50 from pot
Hero: doesn't show hand
*** SUMMARY ***
Total pot $32.50 | Rake $1.00
Board [Qs 7d 4c 8s 2d]
Seat 1: Hero (button) collected ($31.50)
Seat 2: VillSB (small blind) folded before Flop
Seat 3: VillBB (big blind) folded on the River

PokerStars Hand #9100001004:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/28 12:00:04 ET
Table 'T1' 6-max Seat #1 is the button
Seat 1: VillBTN ($100.00 in chips)
Seat 2: VillSB ($100.00 in chips)
Seat 3: Hero ($100.00 in chips)
VillSB: posts small blind $0.50
Hero: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Jh 9h]
VillBTN: raises $1.50 to $2.50
VillSB: folds
Hero: calls $1.50
*** FLOP *** [Js 7c 2d]
Hero: checks
VillBTN: checks
*** TURN *** [Js 7c 2d] [3s]
Hero: checks
VillBTN: checks
*** RIVER *** [Js 7c 2d 3s] [9c]
Hero: bets $4.00
VillBTN: folds
Uncalled bet ($4.00) returned to Hero
Hero collected $5.25 from pot
Hero: doesn't show hand
*** SUMMARY ***
Total pot $5.50 | Rake $0.25
Board [Js 7c 2d 3s 9c]
Seat 1: VillBTN (button) folded on the River
Seat 2: VillSB (small blind) folded before Flop
Seat 3: Hero (big blind) collected ($5.25)

PokerStars Hand #9100001005:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/28 12:00:05 ET
Table 'T1' 6-max Seat #1 is the button
Seat 1: VillBTN ($100.00 in chips)
Seat 2: VillSB ($100.00 in chips)
Seat 3: Hero ($100.00 in chips)
VillSB: posts small blind $0.50
Hero: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Tc 8c]
VillBTN: raises $1.50 to $2.50
VillSB: folds
Hero: calls $1.50
*** FLOP *** [Js 7c 2d]
Hero: checks
VillBTN: checks
*** TURN *** [Js 7c 2d] [3s]
Hero: checks
VillBTN: checks
*** RIVER *** [Js 7c 2d 3s] [9c]
Hero: checks
VillBTN: checks
*** SHOW DOWN ***
Hero: shows [Tc 8c] (a straight, Seven to Jack)
VillBTN: mucks hand
Hero collected $5.25 from pot
*** SUMMARY ***
Total pot $5.50 | Rake $0.25
Board [Js 7c 2d 3s 9c]
Seat 1: VillBTN (button) mucked
Seat 2: VillSB (small blind) folded before Flop
Seat 3: Hero (big blind) showed [Tc 8c] and won ($5.25) with a straight, Seven to Jack

PokerStars Hand #9100001006:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/28 12:00:06 ET
Table 'T1' 6-max Seat #1 is the button
Seat 1: VillBTN ($100.00 in chips)
Seat 2: VillSB ($100.00 in chips)
Seat 3: Hero ($100.00 in chips)
VillSB: posts small blind $0.50
Hero: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Td Jd]
VillBTN: raises $1.50 to $2.50
VillSB: folds
Hero: calls $1.50
*** FLOP *** [Qs Qc 6d]
Hero: checks
VillBTN: checks
*** TURN *** [Qs Qc 6d] [Ts]
Hero: checks
VillBTN: bets $3.00
Hero: calls $3.00
*** RIVER *** [Qs Qc 6d Ts] [3h]
Hero: checks
VillBTN: checks
*** SHOW DOWN ***
Hero: shows [Td Jd] (two pair, Queens and Tens)
VillBTN: mucks hand
Hero collected $11.00 from pot
*** SUMMARY ***
Total pot $11.50 | Rake $0.50
Board [Qs Qc 6d Ts 3h]
Seat 1: VillBTN (button) mucked
Seat 2: VillSB (small blind) folded before Flop
Seat 3: Hero (big blind) showed [Td Jd] and won ($11.00) with two pair, Queens and Tens

PokerStars Hand #9100001007:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/28 12:00:07 ET
Table 'T1' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: VillSB ($100.00 in chips)
Seat 3: VillBB ($100.00 in chips)
Seat 4: VillCO ($100.00 in chips)
VillSB: posts small blind $0.50
VillBB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Ts Th]
VillCO: raises $1.50 to $2.50
Hero: calls $2.50
VillSB: folds
VillBB: folds
*** FLOP *** [Jc 9s 9d]
VillCO: checks
Hero: checks
*** TURN *** [Jc 9s 9d] [3h]
VillCO: checks
Hero: checks
*** RIVER *** [Jc 9s 9d 3h] [9c]
VillCO: checks
Hero: bets $5.00
VillCO: folds
Uncalled bet ($5.00) returned to Hero
Hero collected $6.00 from pot
Hero: doesn't show hand
*** SUMMARY ***
Total pot $6.50 | Rake $0.50
Board [Jc 9s 9d 3h 9c]
Seat 1: Hero (button) collected ($6.00)
Seat 2: VillSB (small blind) folded before Flop
Seat 3: VillBB (big blind) folded before Flop
Seat 4: VillCO folded on the River

PokerStars Hand #9100001008:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/28 12:00:08 ET
Table 'T1' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: VillSB ($100.00 in chips)
Seat 3: VillBB ($100.00 in chips)
VillSB: posts small blind $0.50
VillBB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Qs 4h]
Hero: raises $1.50 to $2.50
VillSB: folds
VillBB: folds
Uncalled bet ($1.50) returned to Hero
Hero collected $2.50 from pot
Hero: doesn't show hand
*** SUMMARY ***
Total pot $2.50 | Rake $0
Seat 1: Hero (button) collected ($2.50)
Seat 2: VillSB (small blind) folded before Flop
Seat 3: VillBB (big blind) folded before Flop
";
        let hh_file = tmp.0.join("reg.txt");
        fs::write(&hh_file, hh).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;
        let create = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({ "path": db_dir.display().to_string() })),
        )
        .await;
        assert_eq!(create.status, 200);
        let imp = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({ "path": hh_file.display().to_string(), "store_raw_text": true })),
        )
        .await;
        assert_eq!(imp.status, 200, "import failed: {}", String::from_utf8_lossy(&imp.body));

        // Compile exact H2N3 filters and evaluate via StatEngine on `reg.pddb`
        let bxb_ip = FilterEntity {
            header: MultiEntityHeader {
                id: -387289660,
                name: "pu_Pr_Fb_Tx_Rb_IP_bb0+".into(),
                ..Default::default()
            },
            streets: vec![
                StreetFilter {
                    street: H2nStreet::Pre,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Raise,
                            is_players_action: true,
                            params: vec![
                                ActionParam { id: 0, name: None, value: 1.0 },
                                ActionParam { id: 4, name: None, value: 1.0 },
                                ActionParam { id: 78, name: None, value: 1.0 },
                            ],
                            ..Default::default()
                        }],
                    }],
                },
                StreetFilter {
                    street: H2nStreet::Flop,
                    details: Some(StreetDetails {
                        initial_players_count: Some(RangeF64 { left: Some(2.0), right: Some(2.0) }),
                        initial_pot: None,
                    }),
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Bet,
                            is_players_action: true,
                            params: vec![
                                ActionParam { id: 3, name: None, value: 1.0 },
                                ActionParam { id: 4, name: None, value: 1.0 },
                                ActionParam { id: 2, name: None, value: 1.0 },
                            ],
                            ..Default::default()
                        }],
                    }],
                },
                StreetFilter {
                    street: H2nStreet::Turn,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Check,
                            is_players_action: true,
                            params: vec![
                                ActionParam { id: 3, name: None, value: 1.0 },
                                ActionParam { id: 4, name: None, value: 1.0 },
                            ],
                            ..Default::default()
                        }],
                    }],
                },
                StreetFilter {
                    street: H2nStreet::River,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Bet,
                            is_players_action: true,
                            params: vec![ActionParam { id: 3, name: None, value: 1.0 }],
                            ..Default::default()
                        }],
                    }],
                },
            ],
            ..Default::default()
        };

        let xxb_oop = FilterEntity {
            header: MultiEntityHeader {
                id: -1387289116,
                name: "pu_Pc_Fx_Tx_Rb_OOP_bb0+".into(),
                ..Default::default()
            },
            streets: vec![
                StreetFilter {
                    street: H2nStreet::Pre,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![
                            ActionInFilter {
                                action_type: H2nActionType::Raise,
                                is_players_action: false,
                                player_id: Some(1),
                                params: vec![
                                    ActionParam { id: 0, name: None, value: 1.0 },
                                    ActionParam { id: 4, name: None, value: 1.0 },
                                    ActionParam { id: 78, name: None, value: 1.0 },
                                ],
                                ..Default::default()
                            },
                            ActionInFilter {
                                action_type: H2nActionType::Call,
                                is_players_action: true,
                                params: vec![
                                    ActionParam { id: 3, name: None, value: 1.0 },
                                    ActionParam { id: 4, name: None, value: 1.0 },
                                ],
                                ..Default::default()
                            },
                        ],
                    }],
                },
                StreetFilter {
                    street: H2nStreet::Flop,
                    details: Some(StreetDetails {
                        initial_players_count: Some(RangeF64 { left: Some(2.0), right: Some(2.0) }),
                        initial_pot: None,
                    }),
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Check,
                            is_players_action: true,
                            params: vec![
                                ActionParam { id: 3, name: None, value: 1.0 },
                                ActionParam { id: 4, name: None, value: 1.0 },
                                ActionParam { id: 75, name: None, value: 1.0 },
                            ],
                            ..Default::default()
                        }],
                    }],
                },
                StreetFilter {
                    street: H2nStreet::Turn,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Check,
                            is_players_action: true,
                            params: vec![
                                ActionParam { id: 3, name: None, value: 1.0 },
                                ActionParam { id: 4, name: None, value: 1.0 },
                            ],
                            ..Default::default()
                        }],
                    }],
                },
                StreetFilter {
                    street: H2nStreet::River,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Bet,
                            is_players_action: true,
                            params: vec![ActionParam { id: 3, name: None, value: 1.0 }],
                            ..Default::default()
                        }],
                    }],
                },
            ],
            ..Default::default()
        };

        let db = pd_storage::Database::open_read_only(&db_dir).unwrap();
        let hero_id = db
            .resolve_player_id(pd_model::Room::PokerStars, "Hero")
            .unwrap()
            .expect("Hero player_id");
        let mut reg = StatRegistry::new();
        let c_bxb = compile_h2n_filter(&bxb_ip);
        let c_xxb = compile_h2n_filter(&xxb_oop);
        reg.register_plain(c_bxb.def);
        reg.register_plain(c_xxb.def);
        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::default(),
            &[c_bxb.stat_id.as_str(), c_xxb.stat_id.as_str()],
        )
        .unwrap();

        let r_bxb = &res[&c_bxb.stat_id];
        assert_eq!(
            (r_bxb.actions, r_bxb.opps),
            (1, 1),
            "Raiser IP BXB must match ONLY H1 (IP SRP BXB) and reject H2 (OOP) and H3 (3BP): {r_bxb:?}"
        );
        let r_xxb = &res[&c_xxb.stat_id];
        assert_eq!(
            (r_xxb.actions, r_xxb.opps),
            (1, 2),
            "Caller OOP XXB must match ONLY H4 (Action) + H5 (Miss) and reject H6 (Turn X-C) and H7 (IP): {r_xxb:?}"
        );

        // Verify replayer synthetic street-deal steps on H1 (12:00:01) and H8 net profit (12:00:08)
        let mut all_hands: Vec<(i64, u64)> = db
            .segments()
            .iter()
            .flat_map(|seg| seg.hands().iter().map(|h| (h.timestamp_utc, h.hand_uid)))
            .collect();
        all_hands.sort_by_key(|&(ts, _)| ts);
        assert_eq!(all_hands.len(), 8);
        let h1_uid = all_hands[0].1.to_string();
        let h8_uid = all_hands[7].1.to_string();

        let h1_detail = http_request(addr, "GET", &format!("/api/hands/{h1_uid}"), None)
            .await
            .json();
        let steps = h1_detail["steps"].as_array().unwrap();
        let deal_flop_idx = steps
            .iter()
            .position(|s| s["action"] == "deal_flop")
            .expect("must have deal_flop step");
        let first_flop_act_idx = steps
            .iter()
            .position(|s| s["street"] == "flop" && s["action"] != "deal_flop")
            .expect("must have flop action");
        assert!(
            deal_flop_idx < first_flop_act_idx,
            "deal_flop must precede first flop action"
        );
        assert_eq!(steps[deal_flop_idx]["street"], "flop");
        assert_eq!(steps[deal_flop_idx]["actor_seat_idx"], 255);

        let deal_turn_idx = steps
            .iter()
            .position(|s| s["action"] == "deal_turn")
            .expect("must have deal_turn step");
        let first_turn_act_idx = steps
            .iter()
            .position(|s| s["street"] == "turn" && s["action"] != "deal_turn")
            .expect("must have turn action");
        assert!(
            deal_turn_idx < first_turn_act_idx,
            "deal_turn must precede first turn action"
        );
        assert_eq!(steps[deal_turn_idx]["street"], "turn");

        let deal_river_idx = steps
            .iter()
            .position(|s| s["action"] == "deal_river")
            .expect("must have deal_river step");
        let first_river_act_idx = steps
            .iter()
            .position(|s| s["street"] == "river" && s["action"] != "deal_river")
            .expect("must have river action");
        assert!(
            deal_river_idx < first_river_act_idx,
            "deal_river must precede first river action"
        );
        assert_eq!(steps[deal_river_idx]["street"], "river");
        assert_eq!(h1_detail["boards"][0].as_array().unwrap().len(), 5);

        // Verify H8 plain_text winner reports signed NET profit (+1.50 bb), NOT gross collected (2.50 bb)
        let h8_detail = http_request(addr, "GET", &format!("/api/hands/{h8_uid}"), None)
            .await
            .json();
        let plain_text = h8_detail["plain_view"]["plain_text"].as_str().unwrap();
        assert!(
            plain_text.contains("+$1.50 (+1.50bb)"),
            "plain_text winner must display signed net profit (+$1.50 (+1.50bb)), got:\n{plain_text}"
        );
        assert!(
            !plain_text.contains("won $2.50"),
            "plain_text must NOT display gross collected ($2.50), got:\n{plain_text}"
        );

        srv_handle.abort();
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn bulochka_integration_end_to_end_with_mock_upstream() {
        use axum::extract::Path as AxumPath;
        use std::sync::atomic::AtomicUsize;

        let eval_hits = Arc::new(AtomicUsize::new(0));
        let eval_hits_cl = eval_hits.clone();
        let last_hh_sent = Arc::new(std::sync::Mutex::new(String::new()));
        let last_hh_cl = last_hh_sent.clone();
        let last_upload_hand_id = Arc::new(std::sync::Mutex::new(String::new()));
        let last_upload_hand_id_put = last_upload_hand_id.clone();
        let last_upload_hand_id_mistakes = last_upload_hand_id.clone();

        // Bind mock Bulochka.gg upstream on 127.0.0.1:0
        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_base = format!("http://{mock_addr}");
        let mock_base_for_url = mock_base.clone();

        let mock_app = Router::new()
            .route(
                "/api/v1/me",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "auth_kind": "api_key",
                        "key_last4": "9999",
                        "hands_left": 10000,
                        "hands_held": 0,
                        "eval_left": 100,
                        "credits_balance": 0,
                        "credits_held": 0,
                        "plan": { "kind": "trial_h2n5", "name": "Trial H2N5", "expires_at": "2026-12-28T00:00:00Z", "renews": false },
                        "coach_mode": false,
                        "trial": {
                            "active": true,
                            "ask_models_allowed": ["neon"],
                            "eval_left": 100,
                            "neon_reward_status": "locked_need_hands",
                            "neon_reward_hands_done": 0,
                            "neon_reward_hands_need": 5000,
                            "neon_reward_credits": 5,
                            "neon_reward_retry_after_s": null
                        },
                        "limits": {
                            "upload_max_files": 50,
                            "upload_max_file_bytes": 314572800,
                            "upload_max_hands": 100000,
                            "evaluate_price_hands": 20,
                            "evaluate_min_age_minutes": 120,
                            "evaluate_rate_per_minute": 12
                        }
                    }))
                }),
            )
            .route(
                "/api/v1/hands/evaluate",
                post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let hits = eval_hits_cl.clone();
                    let hh_slot = last_hh_cl.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let hh = body["hand_history"].as_str().unwrap_or("").to_string();
                        *hh_slot.lock().unwrap() = hh;
                        axum::Json(serde_json::json!({
                            "hand_id": "1001",
                            "charged": 20,
                            "cached": false,
                            "hands_left": 9980,
                            "size_lo": [0.25, 0.5, 0.75],
                            "size_hi": [0.5, 0.75, 1.25],
                            "decisions": [
                                {
                                    "street": "flop",
                                    "pot_bb": 6.5,
                                    "to_call_bb": 0.0,
                                    "hero_action": "check",
                                    "models_consensus": "raise",
                                    "zone": "<10%",
                                    "hero_dec_index": 1,
                                    "hero_action_prob_avg": 0.06,
                                    "topic": "RvBB",
                                    "decision": "cbet_ip",
                                    "tournament_type": "mtt",
                                    "bounty": false,
                                    "models": [
                                        { "model": "Glum", "fold": 0.0, "check": 0.05, "call": 0.0, "raise": 0.95, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.70, 0.20, 0.05] },
                                        { "model": "Arkadij-2y", "fold": 0.0, "check": 0.07, "call": 0.0, "raise": 0.93, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.68, 0.20, 0.05] },
                                        { "model": "TylerRM", "fold": 0.0, "check": 0.06, "call": 0.0, "raise": 0.94, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.69, 0.20, 0.05] }
                                    ]
                                }
                            ]
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/ask",
                post(|axum::Json(_body): axum::Json<serde_json::Value>| async {
                    axum::Json(serde_json::json!({
                        "id": "ask_mock_1",
                        "thread": "thr_mock_1",
                        "price_credits": 1,
                        "status": "running"
                    }))
                }),
            )
            .route(
                "/api/v1/ask/{id}",
                get(|axum::extract::Path(id): axum::extract::Path<String>| async move {
                    axum::Json(serde_json::json!({
                        "id": id,
                        "thread": "thr_mock_1",
                        "status": "done",
                        "answer": "**Контбет 33% на A♠ 7♦ 2♣ обязателен:** у Hero натсовое преимущество.",
                        "answered_by": "Gemini 4 Neon"
                    }))
                }),
            )
            .route(
                "/api/v1/uploads/url",
                post(move || {
                    let base = mock_base_for_url.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "id": "up_mock_1",
                            "files": [{ "upload_url": format!("{base}/mock-r2-put") }]
                        }))
                    }
                }),
            )
            .route(
                "/mock-r2-put",
                axum::routing::put(move |body: axum::body::Bytes| {
                    let hid_slot = last_upload_hand_id_put.clone();
                    async move {
                        let cursor = std::io::Cursor::new(body.to_vec());
                        if let Ok(mut zr) = zip::ZipArchive::new(cursor) {
                            if let Ok(mut f) = zr.by_index(0) {
                                use std::io::Read as _;
                                let mut s = String::new();
                                let _ = f.read_to_string(&mut s);
                                if let Some(rest) = s.split("PokerStars Hand #").nth(1) {
                                    if let Some(id_part) = rest.split(':').next() {
                                        *hid_slot.lock().unwrap() = id_part.trim().to_string();
                                    }
                                }
                            }
                        }
                        axum::http::StatusCode::OK
                    }
                }),
            )
            .route(
                "/api/v1/uploads/{id}/start",
                post(|| async { axum::Json(serde_json::json!({ "ok": true, "status": "queued" })) }),
            )
            .route(
                "/api/v1/uploads/{id}",
                get(|AxumPath(id): AxumPath<String>| async move {
                    axum::Json(serde_json::json!({
                        "id": id,
                        "status": "done",
                        "name": "H2N5 Test",
                        "hands": 1,
                        "mistakes": 1,
                        "charged": 1,
                        "hands_left": 9979
                    }))
                }),
            )
            .route(
                "/api/v1/uploads/{id}/mistakes",
                get(move || {
                    let hid_slot = last_upload_hand_id_mistakes.clone();
                    async move {
                        let hid = hid_slot.lock().unwrap().clone();
                        axum::Json(serde_json::json!({
                            "total": 1,
                            "size_lo": [0.25, 0.5],
                            "size_hi": [0.5, 0.75],
                            "mistakes": [{
                                "hand_id": hid,
                                "zone": "<10%",
                                "hero_action": "check",
                                "models_consensus": "raise",
                                "hero_action_prob_avg": 0.06,
                                "hero_dec_index": 1,
                                "topic": "RvBB",
                                "decision": "cbet_ip",
                                "tournament_type": "mtt",
                                "bounty": false,
                                "spot": { "street": "flop", "pot_bb": 6.5, "to_call_bb": 0.0 },
                                "models": [
                                    { "model": "Glum", "fold": 0.0, "check": 0.05, "call": 0.0, "raise": 0.95, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.75, 0.20] },
                                    { "model": "Arkadij-2y", "fold": 0.0, "check": 0.07, "call": 0.0, "raise": 0.93, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.73, 0.20] },
                                    { "model": "TylerRM", "fold": 0.0, "check": 0.06, "call": 0.0, "raise": 0.94, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.74, 0.20] }
                                ]
                            }]
                        }))
                    }
                }),
            );

        let mock_handle = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        let tmp = TempDir::new("bulochka_e2e");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let db_path = tmp.0.join("mtt_test.pddb");
        let hh_file = tmp.0.join("mtt_plus_cash.txt");
        let sample_mtt_and_cash = "\
PokerStars Hand #8800001001: Tournament #550001, $10+$1 USD Hold'em No Limit - Level IV (100/200) - 2026/11/20 14:00:00 UTC
Table '550001 1' 6-max Seat #1 is the button
Seat 1: HeroMtt (10000 in chips)
Seat 2: VilSB (10000 in chips)
Seat 3: VilBB (10000 in chips)
HeroMtt: posts the ante 25
VilSB: posts the ante 25
VilBB: posts the ante 25
VilSB: posts small blind 100
VilBB: posts big blind 200
*** HOLE CARDS ***
Dealt to HeroMtt [As Kd]
HeroMtt: raises 250 to 450
VilSB: folds
VilBB: calls 250
*** FLOP *** [Ac 7d 2s]
VilBB: checks
HeroMtt: checks
*** TURN *** [Ac 7d 2s] [9h]
VilBB: checks
HeroMtt: bets 600
VilBB: folds
Uncalled bet (600) returned to HeroMtt
HeroMtt collected 1075 from pot
HeroMtt: doesn't show hand
*** SUMMARY ***
Total pot 1075 | Rake 0
Board [Ac 7d 2s 9h]
Seat 1: HeroMtt (button) collected (1075)
Seat 2: VilSB (small blind) folded before Flop
Seat 3: VilBB (big blind) folded on the Turn

PokerStars Hand #8800001002:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/20 14:05:00 ET
Table 'CashOnly' 6-max Seat #1 is the button
Seat 1: HeroMtt ($100.00 in chips)
Seat 2: VilSB ($100.00 in chips)
Seat 3: VilBB ($100.00 in chips)
VilSB: posts small blind $0.50
VilBB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroMtt [Ah Kh]
HeroMtt: raises $1.50 to $2.50
VilSB: folds
VilBB: folds
Uncalled bet ($1.50) returned to HeroMtt
HeroMtt collected $2.50 from pot
*** SUMMARY ***
Total pot $2.50 | Rake $0.00
Seat 1: HeroMtt (button) collected ($2.50)
Seat 2: VilSB (small blind) folded before Flop
Seat 3: VilBB (big blind) folded before Flop

PokerStars Hand #8800001003:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/20 14:10:00 ET
Table 'CashAnteOnly' 6-max Seat #1 is the button
Seat 1: HeroMtt ($100.00 in chips)
Seat 2: VilSB ($100.00 in chips)
Seat 3: VilBB ($100.00 in chips)
HeroMtt: posts the ante $0.10
VilSB: posts the ante $0.10
VilBB: posts the ante $0.10
VilSB: posts small blind $0.50
VilBB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroMtt [Qh Qd]
HeroMtt: raises $1.50 to $2.50
VilSB: folds
VilBB: folds
Uncalled bet ($1.50) returned to HeroMtt
HeroMtt collected $2.80 from pot
*** SUMMARY ***
Total pot $2.80 | Rake $0.00
Seat 1: HeroMtt (button) collected ($2.80)
Seat 2: VilSB (small blind) folded before Flop
Seat 3: VilBB (big blind) folded before Flop
";
        fs::write(&hh_file, sample_mtt_and_cash).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;

        // 1. Open DB and import 1 MTT hand + 1 Cash hand
        let db_res = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_path.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(db_res.status, 200);

        let imp_res = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({
                "path": hh_file.display().to_string(),
                "store_raw_text": false,
                "threads": 2
            })),
        )
        .await;
        assert_eq!(imp_res.status, 200);
        assert_eq!(imp_res.json()["hands_inserted"], 3);
        let mtt_uid = imp_res.json()["first_hand_uid"].as_u64().unwrap();

        let pl = http_request(addr, "GET", "/api/players?q=HeroMtt", None).await.json();
        let hero_pid = pl["players"][0]["player_id"].as_u64().unwrap();

        // 2. Connect API key against mock upstream; verify secret NEVER leaks
        let secret_key = "vyk_test_secret_token_0000009999";
        let conn = http_request(
            addr,
            "POST",
            "/api/bulochka/connect",
            Some(&serde_json::json!({
                "api_key": secret_key,
                "base_url": mock_base
            })),
        )
        .await;
        assert_eq!(conn.status, 200);
        let conn_txt = String::from_utf8_lossy(&conn.body);
        assert!(!conn_txt.contains(secret_key), "API key must NEVER leak in /connect response");
        let conn_j = conn.json();
        assert_eq!(conn_j["connected"], true);
        assert_eq!(conn_j["key_last4"], "9999");
        assert_eq!(conn_j["account"]["hands_left"], 10000);
        assert_eq!(conn_j["account"]["eval_left"], 100);
        assert_eq!(
            conn_j["account"]["trial"]["neon_reward_status"],
            "locked_need_hands"
        );

        // Verify portable .pdpack.json export NEVER leaks API key
        let pack_res = http_request(
            addr,
            "POST",
            "/api/config/export",
            Some(&serde_json::json!({
                "include_all_popups": true,
                "include_custom_stats": true,
                "include_sizing_buckets": true
            })),
        )
        .await;
        assert_eq!(pack_res.status, 200);
        assert!(
            !String::from_utf8_lossy(&pack_res.body).contains("vyk_test_secret"),
            "config pack export must NEVER leak bulochka_api_key"
        );

        // 3. Hand eligibility + evaluate (with local SQLite cache dedup)
        let st = http_request(
            addr,
            "GET",
            &format!("/api/bulochka/hands/{mtt_uid}?target_player_id={hero_pid}"),
            None,
        )
        .await;
        assert_eq!(st.status, 200);
        let st_j = st.json();
        assert_eq!(st_j["eligibility"]["can_evaluate"], true);
        assert!(st_j["eval"].is_null());
        let db_uuid = st_j["db_uuid"].as_str().unwrap().to_string();

        let ev1 = http_request(
            addr,
            "POST",
            &format!("/api/bulochka/hands/{mtt_uid}/evaluate"),
            Some(&serde_json::json!({ "target_player_id": hero_pid })),
        )
        .await;
        assert_eq!(ev1.status, 200);
        let ev1_j = ev1.json();
        assert_eq!(ev1_j["cached_locally"], false);
        assert_eq!(ev1_j["charged"], 20);
        assert_eq!(ev1_j["eval"]["decisions"][0]["zone"], "<10%");
        assert_eq!(eval_hits.load(Ordering::SeqCst), 1);

        // Canonical PokerStars UTC HH check (even with store_raw_text=false!)
        let sent_hh = last_hh_sent.lock().unwrap().clone();
        assert!(sent_hh.contains("Hold'em No Limit") && sent_hh.contains(" UTC"));
        assert!(sent_hh.contains("Dealt to HeroMtt [As Kd]"));
        assert!(sent_hh.contains("*** SUMMARY ***"));

        // Second evaluate call MUST serve from local SQLite cache (0 upstream hits, 0 charge)
        let ev2 = http_request(
            addr,
            "POST",
            &format!("/api/bulochka/hands/{mtt_uid}/evaluate"),
            Some(&serde_json::json!({ "target_player_id": hero_pid })),
        )
        .await;
        assert_eq!(ev2.status, 200);
        assert_eq!(ev2.json()["cached_locally"], true);
        assert_eq!(ev2.json()["charged"], 0);
        assert_eq!(eval_hits.load(Ordering::SeqCst), 1);

        // 4. Ask Bulochka + poll to done
        let ask1 = http_request(
            addr,
            "POST",
            &format!("/api/bulochka/hands/{mtt_uid}/ask"),
            Some(&serde_json::json!({
                "target_player_id": hero_pid,
                "model": "neon",
                "expected_db_uuid": db_uuid,
            })),
        )
        .await;
        assert_eq!(ask1.status, 200);
        assert_eq!(ask1.json()["ask_id"], "ask_mock_1");

        let ask_poll = http_request(addr, "GET", "/api/bulochka/ask/ask_mock_1", None).await;
        assert_eq!(ask_poll.status, 200);
        assert_eq!(ask_poll.json()["status"], "done");
        assert!(ask_poll.json()["answer_md"]
            .as_str()
            .unwrap()
            .contains("Контбет 33%"));

        // 5. Vychitka preview (accepts MTT + no-ante Cash 6-max, filters Cash w/ ante out!), start upload, sync mistakes, anti-double-charge check & badges
        let prev1 = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid }
            })),
        )
        .await;
        assert_eq!(prev1.status, 200);
        let p1 = prev1.json();
        assert_eq!(p1["eligible_mtt_nlh"], 2);
        assert_eq!(p1["eligible_mtt_hands"], 1);
        assert_eq!(p1["eligible_cash_hands"], 1);
        assert_eq!(p1["skipped_non_mtt_or_plo"], 1);
        assert_eq!(p1["new_to_send"], 2);
        assert_eq!(p1["already_sent"], 0);

        let start = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/start",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "upload_name": "Test MTT + Cash"
            })),
        )
        .await;
        assert_eq!(start.status, 200);
        assert_eq!(start.json()["hands_sent_total"], 2);

        // Second preview MUST report already_sent=2, new_to_send=0 (zero double-charging!)
        let prev2 = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid }
            })),
        )
        .await;
        assert_eq!(prev2.status, 200);
        assert_eq!(prev2.json()["already_sent"], 2);
        assert_eq!(prev2.json()["new_to_send"], 0);

        let sync = http_request(addr, "POST", "/api/bulochka/vychitka/sync/up_mock_1", None).await;
        assert_eq!(sync.status, 200);
        assert_eq!(sync.json()["status"], "done");

        let mistakes = http_request(addr, "GET", "/api/bulochka/vychitka/mistakes?zone=all", None).await;
        assert_eq!(mistakes.status, 200);
        assert_eq!(mistakes.json()["items"].as_array().unwrap().len(), 2);
        assert_eq!(mistakes.json()["items"][0]["primary_topic"], "RvBB");

        let mark = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/mark",
            Some(&serde_json::json!({
                "hand_uid": mtt_uid,
                "hero_player_id": hero_pid,
                "reviewed": true,
                "starred": true
            })),
        )
        .await;
        assert_eq!(mark.status, 200);
        assert_eq!(mark.json()["updated"], true);

        let badges = http_request(
            addr,
            "POST",
            "/api/bulochka/badges",
            Some(&serde_json::json!({
                "hand_uids": [mtt_uid],
                "hero_player_id": hero_pid
            })),
        )
        .await;
        assert_eq!(badges.status, 200);
        let b_map = &badges.json()["badges"];
        assert_eq!(b_map[&mtt_uid.to_string()]["worst_zone"], "<10%");
        assert_eq!(b_map[&mtt_uid.to_string()]["has_ask"], true);
        assert_eq!(b_map[&mtt_uid.to_string()]["starred"], true);

        srv_handle.abort();
        mock_handle.abort();
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn global_aliases_persist_across_restart_cross_db_pack_and_multiroom_vychitka() {
        use axum::extract::Path as AxumPath;
        use axum::routing::{get, post, put};
        use std::sync::Mutex as StdMutex;

        let tmp = TempDir::new("global_aliases_e2e");
        let cfg_path = tmp.0.join("config.sqlite");
        let cfg_path_fresh = tmp.0.join("config_fresh.sqlite");
        let pack_path = tmp.0.join("aliases_export.pdpack.json");
        let db1_path = tmp.0.join("db1.pddb");
        let db2_path = tmp.0.join("db2.pddb");
        let hh_db1_ps = tmp.0.join("db1_ps.txt");
        let hh_db1_gg = tmp.0.join("db1_gg.txt");
        let hh_db2 = tmp.0.join("db2_swapped_ids.txt");

        // DB 1: HeroPS plays 1 PokerStars MTT hand (#70001) + HeroGG plays 1 GGPoker MTT hand (#70002)
        let ps_hand = "\
PokerStars Hand #70001: Tournament #550001, $10+$1 USD Hold'em No Limit - Level I (100/200) - 2025/05/01 12:00:00 UTC
Table '550001 1' 6-max Seat #1 is the button
Seat 1: HeroPS (10000 in chips)
Seat 2: VilA (10000 in chips)
Seat 3: VilB (10000 in chips)
VilA: posts small blind 100
VilB: posts big blind 200
*** HOLE CARDS ***
Dealt to HeroPS [As Kd]
HeroPS: raises 250 to 450
VilA: folds
VilB: calls 250
*** FLOP *** [Qs 7d 2c]
VilB: checks
HeroPS: checks
*** TURN *** [Qs 7d 2c] [9h]
VilB: checks
HeroPS: checks
*** RIVER *** [Qs 7d 2c 9h] [3s]
VilB: checks
HeroPS: checks
*** SHOW DOWN ***
VilB: shows [Jc 8c] (high card Queen)
HeroPS: shows [As Kd] (high card Ace)
HeroPS collected 1000 from pot
*** SUMMARY ***
Total pot 1000 | Rake 0
Board [Qs 7d 2c 9h 3s]
Seat 1: HeroPS (button) showed [As Kd] and won (1000)
Seat 2: VilA (small blind) folded before Flop
Seat 3: VilB (big blind) showed [Jc 8c] and lost
";
        let gg_hand = "\
Poker Hand #TM70002: Tournament #880002, $20 Bounty Hold'em No Limit - Level1(100/200) - 2025/05/01 12:15:00
Table '1' 6-max Seat #1 is the button
Seat 1: HeroGG (10,000 in chips)
Seat 2: Opp1 (10,000 in chips)
Seat 3: Opp2 (10,000 in chips)
Opp1: posts small blind 100
Opp2: posts big blind 200
*** HOLE CARDS ***
Dealt to HeroGG [Ah Qh]
HeroGG: raises 250 to 450
Opp1: folds
Opp2: calls 250
*** FLOP *** [Kh 9d 4c]
Opp2: checks
HeroGG: checks
*** TURN *** [Kh 9d 4c] [2s]
Opp2: checks
HeroGG: checks
*** RIVER *** [Kh 9d 4c 2s] [6d]
Opp2: checks
HeroGG: checks
*** SHOW DOWN ***
Opp2: shows [7c 5c] (high card King)
HeroGG: shows [Ah Qh] (high card Ace)
HeroGG collected 1,000 from pot
*** SUMMARY ***
Total pot 1,000 | Rake 0
Board [Kh 9d 4c 2s 6d]
Seat 1: HeroGG (button) showed [Ah Qh] and won (1,000)
Seat 2: Opp1 (small blind) folded before Flop
Seat 3: Opp2 (big blind) showed [7c 5c] and lost
";
        fs::write(&hh_db1_ps, ps_hand).unwrap();
        fs::write(&hh_db1_gg, gg_hand).unwrap();

        // DB 2: introduce decoy players FIRST so `HeroPS` gets a completely different numeric `player_id`!
        let db2_hands = "\
PokerStars Hand #80001: Tournament #550002, $10+$1 USD Hold'em No Limit - Level I (100/200) - 2025/05/02 12:00:00 UTC
Table '550002 1' 6-max Seat #1 is the button
Seat 1: DecoyOne (10000 in chips)
Seat 2: DecoyTwo (10000 in chips)
Seat 3: DecoyThree (10000 in chips)
DecoyTwo: posts small blind 100
DecoyThree: posts big blind 200
*** HOLE CARDS ***
Dealt to DecoyOne [Kc Qc]
DecoyOne: folds
DecoyTwo: folds
Uncalled bet (100) returned to DecoyThree
DecoyThree collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
Seat 1: DecoyOne (button) folded before Flop
Seat 2: DecoyTwo (small blind) folded before Flop
Seat 3: DecoyThree (big blind) collected (200)

PokerStars Hand #80002: Tournament #550002, $10+$1 USD Hold'em No Limit - Level I (100/200) - 2025/05/02 12:05:00 UTC
Table '550002 1' 6-max Seat #1 is the button
Seat 1: HeroPS (10000 in chips)
Seat 2: DecoyTwo (10000 in chips)
Seat 3: DecoyThree (10000 in chips)
DecoyTwo: posts small blind 100
DecoyThree: posts big blind 200
*** HOLE CARDS ***
Dealt to HeroPS [Ad Ac]
HeroPS: raises 300 to 500
DecoyTwo: folds
DecoyThree: folds
Uncalled bet (300) returned to HeroPS
HeroPS collected 500 from pot
*** SUMMARY ***
Total pot 500 | Rake 0
Seat 1: HeroPS (button) collected (500)
Seat 2: DecoyTwo (small blind) folded before Flop
Seat 3: DecoyThree (big blind) folded before Flop
";
        fs::write(&hh_db2, db2_hands).unwrap();

        // Spawn mock Bulochka upstream capturing uploaded ZIP hand IDs & returning mistakes for BOTH rooms!
        let uploaded_hids: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let up_hids_put = uploaded_hids.clone();
        let up_hids_mis = uploaded_hids.clone();

        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_base = format!("http://{mock_addr}");
        let mock_base_u = mock_base.clone();
        let mock_app = Router::new()
            .route(
                "/api/v1/me",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "auth_kind": "api_key",
                        "key_last4": "4242",
                        "hands_left": 10000,
                        "eval_left": 100,
                        "credits_balance": 5,
                        "trial": {
                            "active": true,
                            "ask_models_allowed": ["neon"],
                            "eval_left": 100,
                            "neon_reward_status": "locked_need_hands",
                            "neon_reward_hands_done": 0,
                            "neon_reward_hands_need": 5000,
                            "neon_reward_credits": 5
                        }
                    }))
                }),
            )
            .route(
                "/api/v1/uploads/url",
                post(move || {
                    let mb = mock_base_u.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "id": "up_alias_1",
                            "files": [{ "name": "a.zip", "upload_url": format!("{mb}/storage/put/up_alias_1") }]
                        }))
                    }
                }),
            )
            .route(
                "/storage/put/{id}",
                put(move |body: axum::body::Bytes| {
                    let slot = up_hids_put.clone();
                    async move {
                        let cur = std::io::Cursor::new(body.to_vec());
                        let mut archive = zip::ZipArchive::new(cur).unwrap();
                        let mut found = Vec::new();
                        let mut saw_ps_entry = false;
                        let mut saw_gg_native_entry = false;
                        for idx in 0..archive.len() {
                            let mut entry = archive.by_index(idx).unwrap();
                            let ename = entry.name().unwrap().to_string();
                            let mut text = String::new();
                            std::io::Read::read_to_string(&mut entry, &mut text).unwrap();
                            for line in text.lines() {
                                if let Some(rest) = line.strip_prefix("PokerStars Hand #") {
                                    saw_ps_entry = true;
                                    if let Some(hid) = rest.split(':').next() {
                                        found.push(hid.trim().to_string());
                                    }
                                } else if let Some(rest) = line.strip_prefix("Poker Hand #") {
                                    assert!(
                                        ename.contains("ggpoker"),
                                        "GG hand must be in ggpoker zip entry, got {ename}"
                                    );
                                    saw_gg_native_entry = true;
                                    if let Some(hid) = rest.split(':').next() {
                                        let norm = hid
                                            .trim()
                                            .trim_start_matches(|c: char| c.is_ascii_alphabetic())
                                            .to_string();
                                        found.push(norm);
                                    }
                                }
                            }
                        }
                        assert!(saw_ps_entry, "expected PokerStars zip entry");
                        assert!(saw_gg_native_entry, "expected native GGPoker zip entry without PokerStars rewrite");
                        *slot.lock().unwrap() = found;
                        axum::http::StatusCode::OK
                    }
                }),
            )
            .route(
                "/api/v1/uploads/{id}/start",
                post(|AxumPath(id): AxumPath<String>| async move {
                    axum::Json(serde_json::json!({ "id": id, "status": "queued" }))
                }),
            )
            .route(
                "/api/v1/uploads/{id}",
                get(|AxumPath(id): AxumPath<String>| async move {
                    axum::Json(serde_json::json!({
                        "id": id,
                        "name": "Alias Multiroom",
                        "status": "done",
                        "hands": 2,
                        "mistakes": 2,
                        "charged": 2,
                        "hands_left": 9998
                    }))
                }),
            )
            .route(
                "/api/v1/uploads/{id}/mistakes",
                get(move || {
                    let hids = up_hids_mis.lock().unwrap().clone();
                    async move {
                        let items: Vec<serde_json::Value> = hids
                            .iter()
                            .enumerate()
                            .map(|(i, hid)| {
                                serde_json::json!({
                                    "hand_id": hid,
                                    "zone": if i == 0 { "<10%" } else { "10-20%" },
                                    "hero_action": "check",
                                    "models_consensus": "raise",
                                    "hero_dec_index": 1,
                                    "hero_action_prob_avg": if i == 0 { 0.05 } else { 0.14 },
                                    "topic": "RvBB",
                                    "decision": "cbet_ip",
                                    "spot": { "street": "flop", "pot_bb": 5.0, "to_call_bb": 0.0 },
                                    "models": [
                                        { "model": "Glum", "fold": 0.0, "check": 0.05, "call": 0.0, "raise": 0.95, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.7, 0.2, 0.05] }
                                    ]
                                })
                            })
                            .collect();
                        let total = items.len();
                        axum::Json(serde_json::json!({
                            "total": total,
                            "size_lo": [0.25, 0.5, 0.75],
                            "size_hi": [0.5, 0.75, 1.25],
                            "mistakes": items
                        }))
                    }
                }),
            );
        let mock_handle = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        // --- SESSION 1: Create DB 1 + DB 2, create multi-room global alias, save last_subject_by_db ---
        let alias_id: i64;
        let db1_ps_uid: u64;
        let db1_gg_uid: u64;
        {
            let (addr, srv_handle) = spawn_test_server(None, cfg_path.clone()).await;

            // Open DB 1 and import both rooms
            assert_eq!(
                http_request(
                    addr,
                    "POST",
                    "/api/databases",
                    Some(&serde_json::json!({ "path": db1_path.display().to_string(), "create_if_missing": true, "activate": true })),
                )
                .await
                .status,
                200
            );
            let imp1 = http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": hh_db1_ps.display().to_string(), "threads": 2 })),
            )
            .await;
            assert_eq!(imp1.status, 200);
            db1_ps_uid = imp1.json()["first_hand_uid"].as_u64().unwrap();

            let imp2 = http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": hh_db1_gg.display().to_string(), "threads": 2 })),
            )
            .await;
            assert_eq!(imp2.status, 200);
            db1_gg_uid = imp2.json()["first_hand_uid"].as_u64().unwrap();

            // Create multi-room alias combining HeroPS (PokerStars) + HeroGG (GGPoker)
            let created = http_request(
                addr,
                "POST",
                "/api/aliases",
                Some(&serde_json::json!({
                    "name": "My MultiRoom",
                    "members": [
                        { "room": "pokerstars", "player_name": "HeroPS" },
                        { "room": "ggpoker", "player_name": "HeroGG" }
                    ]
                })),
            )
            .await;
            assert_eq!(created.status, 200, "create alias failed: {}", String::from_utf8_lossy(&created.body));
            let cj = created.json();
            alias_id = cj["alias_id"].as_i64().unwrap();
            assert_eq!(cj["matched_members"], 2);
            assert_eq!(cj["total_hands"], 2);

            // Persist selected alias for DB 1 in server-side settings (`config.sqlite`)
            let set_res = http_request(
                addr,
                "POST",
                "/api/settings",
                Some(&serde_json::json!({
                    "set_last_subject": {
                        "db_path": db1_path.display().to_string(),
                        "subject": {
                            "spec": { "kind": "alias", "alias_id": alias_id },
                            "label": "My MultiRoom",
                            "kindLabel": "Алиас",
                            "hands": 2
                        }
                    }
                })),
            )
            .await;
            assert_eq!(set_res.status, 200);

            // Connect Bulochka key in Session 1
            let conn = http_request(
                addr,
                "POST",
                "/api/bulochka/connect",
                Some(&serde_json::json!({
                    "api_key": "vyk_alias_test_token_0000004242",
                    "base_url": mock_base
                })),
            )
            .await;
            assert_eq!(conn.status, 200, "connect failed: {}", String::from_utf8_lossy(&conn.body));

            // Shut down Session 1 completely (simulates closing Hand2Note 5 window!)
            srv_handle.abort();
            let _ = srv_handle.await;
        }

        // --- SESSION 2 (FULL RESTART on SAME config.sqlite!): verify alias, last_subject, cross-DB & multi-room Vychitka! ---
        {
            let (addr, srv_handle) = spawn_test_server(None, cfg_path.clone()).await;

            // Even BEFORE activating any DB, global aliases must already be returned!
            let al_before_db = http_request(addr, "GET", "/api/aliases", None).await;
            assert_eq!(al_before_db.status, 200);
            assert_eq!(al_before_db.json()["aliases"].as_array().unwrap().len(), 1);

            // Re-open DB 1 after restart
            assert_eq!(
                http_request(
                    addr,
                    "POST",
                    "/api/databases",
                    Some(&serde_json::json!({ "path": db1_path.display().to_string(), "create_if_missing": false, "activate": true })),
                )
                .await
                .status,
                200
            );

            // 1. Alias MUST still exist after restart with exact live hand count (2)
            let al_list = http_request(addr, "GET", "/api/aliases", None).await;
            assert_eq!(al_list.status, 200);
            let arr = al_list.json()["aliases"].as_array().unwrap().clone();
            assert_eq!(arr.len(), 1, "global alias must survive full server restart");
            assert_eq!(arr[0]["alias_id"], alias_id);
            assert_eq!(arr[0]["name"], "My MultiRoom");
            assert_eq!(arr[0]["matched_members"], 2);
            assert_eq!(arr[0]["total_hands"], 2);

            // 2. Server-side `last_subject_by_db` MUST still remember the active Alias for DB 1!
            let st_get = http_request(addr, "GET", "/api/settings", None).await;
            assert_eq!(st_get.status, 200);
            let map = st_get.json()["last_subject_by_db"].as_object().unwrap().clone();
            assert_eq!(map.len(), 1);
            let saved_entry = map.values().next().unwrap();
            assert_eq!(saved_entry["spec"]["kind"], "alias");
            assert_eq!(saved_entry["spec"]["alias_id"], alias_id);

            // 3. Multi-room Alias Vychitka: preview -> start -> 2nd preview (0 new!) -> sync -> mistakes?alias_id -> badges(alias_id)
            let prev1 = http_request(
                addr,
                "POST",
                "/api/bulochka/vychitka/preview",
                Some(&serde_json::json!({
                    "subject": { "kind": "alias", "alias_id": alias_id }
                })),
            )
            .await;
            assert_eq!(prev1.status, 200);
            let p1 = prev1.json();
            assert_eq!(p1["eligible_mtt_nlh"], 2, "both PS and GG hands must be eligible");
            assert_eq!(p1["new_to_send"], 2);
            assert_eq!(p1["hero_player_ids"].as_array().unwrap().len(), 2);

            let start = http_request(
                addr,
                "POST",
                "/api/bulochka/vychitka/start",
                Some(&serde_json::json!({
                    "subject": { "kind": "alias", "alias_id": alias_id },
                    "upload_name": "Alias Multiroom"
                })),
            )
            .await;
            assert_eq!(start.status, 200, "alias start failed: {}", String::from_utf8_lossy(&start.body));
            assert_eq!(start.json()["hands_sent_total"], 2);

            // Anti-double-charge across BOTH alias members!
            let prev2 = http_request(
                addr,
                "POST",
                "/api/bulochka/vychitka/preview",
                Some(&serde_json::json!({
                    "subject": { "kind": "alias", "alias_id": alias_id }
                })),
            )
            .await;
            assert_eq!(prev2.status, 200);
            assert_eq!(prev2.json()["already_sent"], 2, "both alias members must be deduped!");
            assert_eq!(prev2.json()["new_to_send"], 0);

            // Sync upload -> BOTH rooms' mistakes must be stored under their respective hero_player_id
            let sync = http_request(addr, "POST", "/api/bulochka/vychitka/sync/up_alias_1", None).await;
            assert_eq!(sync.status, 200);
            assert_eq!(sync.json()["status"], "done");

            // Query mistakes filtered by `alias_id` -> MUST return BOTH hands (HeroPS + HeroGG)!
            let mis = http_request(
                addr,
                "GET",
                &format!("/api/bulochka/vychitka/mistakes?alias_id={alias_id}&zone=all"),
                None,
            )
            .await;
            assert_eq!(mis.status, 200);
            let mis_items = mis.json()["items"].as_array().unwrap().clone();
            assert_eq!(mis_items.len(), 2, "alias mistakes must include BOTH HeroPS and HeroGG: {mis_items:?}");
            let mut hero_names: Vec<String> = mis_items
                .iter()
                .map(|m| m["hero_name"].as_str().unwrap().to_string())
                .collect();
            hero_names.sort();
            assert_eq!(hero_names, vec!["HeroGG".to_string(), "HeroPS".to_string()]);

            // Badges filtered by `alias_id` MUST return BOTH hands!
            let badges = http_request(
                addr,
                "POST",
                "/api/bulochka/badges",
                Some(&serde_json::json!({
                    "hand_uids": [db1_ps_uid, db1_gg_uid],
                    "alias_id": alias_id
                })),
            )
            .await;
            assert_eq!(badges.status, 200);
            let bmap = badges.json()["badges"].as_object().unwrap().clone();
            assert_eq!(bmap.len(), 2, "badges with alias_id must cover both rooms");

            // 4. Switch to DB 2 (completely different numeric player_ids!) -> global alias MUST still exist
            //    and resolve by `(room_id, name)` strictly to `HeroPS` (1 hand, NOT DecoyOne)!
            assert_eq!(
                http_request(
                    addr,
                    "POST",
                    "/api/databases",
                    Some(&serde_json::json!({ "path": db2_path.display().to_string(), "create_if_missing": true, "activate": true })),
                )
                .await
                .status,
                200
            );
            let imp_db2 = http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": hh_db2.display().to_string(), "threads": 2 })),
            )
            .await;
            assert_eq!(imp_db2.status, 200);
            assert_eq!(imp_db2.json()["hands_inserted"], 2);

            let al_db2 = http_request(addr, "GET", "/api/aliases", None).await.json();
            assert_eq!(al_db2["aliases"].as_array().unwrap().len(), 1);
            assert_eq!(al_db2["aliases"][0]["matched_members"], 1, "only HeroPS is in DB 2");
            assert_eq!(al_db2["aliases"][0]["total_hands"], 1, "HeroPS has exactly 1 hand in DB 2");

            // Graph query on DB 2 with global alias must return 1 hand (HeroPS's +1.5bb win, NOT DecoyOne's fold!)
            let gr = http_request(
                addr,
                "POST",
                "/api/players/graph",
                Some(&serde_json::json!({
                    "subject": { "kind": "alias", "alias_id": alias_id }
                })),
            )
            .await;
            assert_eq!(gr.status, 200);
            assert_eq!(gr.json()["total_hands"], 1);
            assert!(gr.json()["net_bb"].as_f64().unwrap() > 1.0, "HeroPS won blinds in DB 2");

            // 5. Export `.pdpack.json` with aliases -> import into brand-new `config_fresh.sqlite`!
            let exp = http_request(
                addr,
                "POST",
                "/api/config/export",
                Some(&serde_json::json!({
                    "include_all_popups": false,
                    "include_custom_stats": false,
                    "include_sizing_buckets": false,
                    "include_research_presets": false,
                    "include_aliases": true,
                    "output_path": pack_path.display().to_string()
                })),
            )
            .await;
            assert_eq!(exp.status, 200);
            assert_eq!(exp.json()["aliases_count"], 1);

            srv_handle.abort();
            let _ = srv_handle.await;
        }

        // --- SESSION 3: Fresh machine (`config_fresh.sqlite`) imports `.pdpack.json` -> alias transfers intact! ---
        {
            let (addr, srv_handle) = spawn_test_server(None, cfg_path_fresh).await;
            assert_eq!(
                http_request(
                    addr,
                    "POST",
                    "/api/databases",
                    Some(&serde_json::json!({ "path": db1_path.display().to_string(), "create_if_missing": false, "activate": true })),
                )
                .await
                .status,
                200
            );
            assert_eq!(
                http_request(addr, "GET", "/api/aliases", None)
                    .await
                    .json()["aliases"]
                    .as_array()
                    .unwrap()
                    .len(),
                0
            );
            let imp_pack = http_request(
                addr,
                "POST",
                "/api/config/import",
                Some(&serde_json::json!({
                    "file_path": pack_path.display().to_string(),
                    "import_aliases": true
                })),
            )
            .await;
            assert_eq!(imp_pack.status, 200);
            assert_eq!(imp_pack.json()["aliases_imported"], 1);

            let restored = http_request(addr, "GET", "/api/aliases", None).await.json();
            assert_eq!(restored["aliases"].as_array().unwrap().len(), 1);
            assert_eq!(restored["aliases"][0]["name"], "My MultiRoom");
            assert_eq!(restored["aliases"][0]["matched_members"], 2);
            assert_eq!(restored["aliases"][0]["total_hands"], 2);

            srv_handle.abort();
            let _ = srv_handle.await;
        }

        mock_handle.abort();
    }

    #[tokio::test]
    async fn inspect_stat_pagination_beyond_50_and_batch_summaries_beyond_200() {
        let dir = TempDir::new("pager_220");
        let db_path = dir.0.join("pager_220.pddb");
        let cfg_path = dir.0.join("config.sqlite");
        let hh_path = dir.0.join("mtt_220.txt");

        let total_hands: usize = 220;
        let mut hh_buf = String::with_capacity(total_hands * 850);
        for i in 0..total_hands {
            let hand_num = 880_000_000u64 + i as u64;
            let mins = i % 60;
            let hours = (i / 60) % 24;
            hh_buf.push_str(&format!(
                "PokerStars Hand #{hand_num}: Tournament #9990001, $10+$1 USD Hold'em No Limit - Level I (100/200) - 2026/11/20 {hours:02}:{mins:02}:00 ET\n\
Table '9990001 1' 6-max Seat #1 is the button\n\
Seat 1: HeroPager (10000 in chips)\n\
Seat 2: VillPager (10000 in chips)\n\
HeroPager: posts the ante 25\n\
VillPager: posts the ante 25\n\
HeroPager: posts small blind 100\n\
VillPager: posts big blind 200\n\
*** HOLE CARDS ***\n\
Dealt to HeroPager [Ah Kd]\n\
HeroPager: raises 300 to 500\n\
VillPager: calls 300\n\
*** FLOP *** [As 7d 2c]\n\
VillPager: checks\n\
HeroPager: bets 400\n\
VillPager: folds\n\
Uncalled bet (400) returned to HeroPager\n\
HeroPager collected 1050 from pot\n\
*** SUMMARY ***\n\
Total pot 1050 | Rake 0\n\
Board [As 7d 2c]\n\
Seat 1: HeroPager (button) (small blind) collected (1050)\n\
Seat 2: VillPager (big blind) folded on the Flop\n\n"
            ));
        }
        std::fs::write(&hh_path, hh_buf).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_path.display().to_string(),
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );
        let imp = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({ "path": hh_path.display().to_string(), "threads": 2 })),
        )
        .await;
        assert_eq!(imp.status, 200);
        assert_eq!(imp.json()["hands_inserted"], total_hands as u64);

        let players = http_request(addr, "GET", "/api/players?q=HeroPager&limit=5", None)
            .await
            .json();
        let hero_pid = players["players"][0]["player_id"].as_u64().unwrap();

        // Page through all 220 hands with limit=50 -> 50, 50, 50, 50, 20 with ZERO duplicates/skips
        let mut seen = std::collections::HashSet::new();
        let mut all_uids = Vec::new();
        let mut offset = 0usize;
        for expected_len in [50usize, 50, 50, 50, 20] {
            let r = http_request(
                addr,
                "POST",
                "/api/stats/inspect",
                Some(&serde_json::json!({
                    "stat_id": "VPIP",
                    "subject": { "kind": "player", "player_id": hero_pid },
                    "hand_set": "action",
                    "limit": 50,
                    "offset": offset,
                    "hands_only": offset > 0
                })),
            )
            .await;
            assert_eq!(r.status, 200);
            let j = r.json();
            assert_eq!(j["hands"]["total_count"].as_u64().unwrap(), total_hands as u64);
            let items = j["hands"]["items"].as_array().unwrap();
            assert_eq!(items.len(), expected_len, "page at offset {offset}");
            for item in items {
                let uid = item["hand_uid"].as_u64().unwrap();
                assert!(seen.insert(uid), "duplicate hand_uid {uid} across pages");
                all_uids.push(uid);
            }
            offset += items.len();
        }
        assert_eq!(all_uids.len(), total_hands);

        // Single large page (limit=1000 > old 500 clamp) returns all 220 hands at once
        let big = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "VPIP",
                "subject": { "kind": "player", "player_id": hero_pid },
                "hand_set": "action",
                "limit": 1000,
                "offset": 0,
                "hands_only": true
            })),
        )
        .await;
        assert_eq!(big.status, 200);
        assert_eq!(big.json()["hands"]["items"].as_array().unwrap().len(), total_hands);

        // Batch hand summaries accepts >200 uids without truncating at old 200 cap
        let sums = http_request(
            addr,
            "POST",
            "/api/hands/summaries",
            Some(&serde_json::json!({
                "hand_uids": all_uids,
                "target_player_id": hero_pid
            })),
        )
        .await;
        assert_eq!(sums.status, 200);
        assert_eq!(sums.json()["items"].as_array().unwrap().len(), total_hands);

        srv_handle.abort();
    }

    #[tokio::test]
    async fn async_compact_job_progress_merges_segments_and_reclaims_rolled_back_hands() {
        let dir = TempDir::new("async_compact_e2e");
        let db_path = dir.0.join("compact_multi.pddb");
        let cfg_path = dir.0.join("config.sqlite");

        // Create 4 separate hand files -> 4 segments; roll back upload #2 -> 1 tombstoned segment
        let make_hh = |base_num: u64, count: usize| {
            let mut s = String::new();
            for i in 0..count {
                let n = base_num + i as u64;
                s.push_str(&format!(
                    "PokerStars Hand #{n}: Tournament #7770001, $10+$1 USD Hold'em No Limit - Level I (100/200) - 2026/11/22 10:{:02}:00 ET\n\
Table '7770001 1' 6-max Seat #1 is the button\n\
Seat 1: HeroCmp (10000 in chips)\n\
Seat 2: VillCmp (10000 in chips)\n\
HeroCmp: posts small blind 100\n\
VillCmp: posts big blind 200\n\
*** HOLE CARDS ***\n\
Dealt to HeroCmp [As Kd]\n\
HeroCmp: raises 300 to 500\n\
VillCmp: folds\n\
Uncalled bet (300) returned to HeroCmp\n\
HeroCmp collected 400 from pot\n\
*** SUMMARY ***\n\
Total pot 400 | Rake 0\n\
Seat 1: HeroCmp (button) (small blind) collected (400)\n\
Seat 2: VillCmp (big blind) folded before Flop\n\n",
                    i % 60
                ));
            }
            s
        };

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_path.display().to_string(),
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );

        let mut upload_ids = Vec::new();
        for batch_idx in 0..4u64 {
            let hh = dir.0.join(format!("batch_{batch_idx}.txt"));
            std::fs::write(&hh, make_hh(550_000_000 + batch_idx * 100, 15)).unwrap();
            let imp = http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": hh.display().to_string(), "threads": 2 })),
            )
            .await;
            assert_eq!(imp.status, 200);
            upload_ids.push(imp.json()["upload_id"].as_u64().unwrap());
        }

        // Roll back upload #2 (15 hands tombstoned)
        let ups_list = http_request(addr, "GET", "/api/uploads", None).await;
        assert_eq!(ups_list.status, 200);
        let db_uuid = ups_list.json()["db_uuid"].as_str().unwrap().to_string();
        let rb = http_request(
            addr,
            "POST",
            &format!("/api/uploads/{}/rollback", upload_ids[1]),
            Some(&serde_json::json!({ "expected_db_uuid": db_uuid })),
        )
        .await;
        assert_eq!(rb.status, 200);
        assert_eq!(rb.json()["rolled_back"], true);

        // Start async compaction job via /api/compact/start
        let start = http_request(addr, "POST", "/api/compact/start", None).await;
        assert_eq!(start.status, 200);
        let job_id = start.json()["job_id"].as_str().unwrap().to_string();

        // Poll until completion (<= 5s)
        let mut final_status = serde_json::Value::Null;
        for _ in 0..100 {
            let st = http_request(addr, "GET", &format!("/api/compact/jobs/{job_id}"), None).await;
            assert_eq!(st.status, 200);
            let j = st.json();
            if j["status"].as_str() != Some("running") {
                final_status = j;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
        assert_eq!(final_status["status"], "done");
        assert_eq!(final_status["phase"], "done");
        assert_eq!(final_status["segments_total"], 4);
        assert_eq!(final_status["segments_after"], 1);
        assert_eq!(final_status["hands_kept"], 45);
        assert_eq!(final_status["hands_purged"], 15);

        // Verify list_compact_jobs includes our job and active DB now shows 1 segment & 0 tombstoned hands
        let jobs = http_request(addr, "GET", "/api/compact/jobs", None).await.json();
        assert!(jobs["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["job_id"] == job_id));
        let dbs = http_request(addr, "GET", "/api/databases", None).await.json();
        let active_db = dbs["databases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["is_active"] == true)
            .unwrap();
        assert_eq!(active_db["active_segments"], 1);
        assert_eq!(active_db["total_hands"], 45);
        assert_eq!(active_db["tombstoned_hands"], 0);

        srv_handle.abort();
    }

    #[tokio::test]
    async fn inspect_stat_single_pass_and_cache_invalidation() {
        let dir = TempDir::new("inspect_cache_v5025");
        let db_path = dir.0.join("inspect_cache.pddb");
        let cfg_path = dir.0.join("config.sqlite");
        let make_hh = |base_num: u64, count: usize| {
            let mut s = String::new();
            for i in 0..count {
                let n = base_num + i as u64;
                s.push_str(&format!(
                    "PokerStars Hand #{n}: Tournament #8880001, $10+$1 USD Hold'em No Limit - Level I (100/200) - 2026/11/25 11:{:02}:00 ET\n\
Table '8880001 1' 6-max Seat #1 is the button\n\
Seat 1: HeroCache (10000 in chips)\n\
Seat 2: VillCache (10000 in chips)\n\
HeroCache: posts small blind 100\n\
VillCache: posts big blind 200\n\
*** HOLE CARDS ***\n\
Dealt to HeroCache [As Kd]\n\
HeroCache: raises 300 to 500\n\
VillCache: calls 300\n\
*** FLOP *** [Ah 7d 2c]\n\
VillCache: checks\n\
HeroCache: bets 400\n\
VillCache: folds\n\
Uncalled bet (400) returned to HeroCache\n\
HeroCache collected 1000 from pot\n\
*** SUMMARY ***\n\
Total pot 1000 | Rake 0\n\
Seat 1: HeroCache (button) (small blind) collected (1000)\n\
Seat 2: VillCache (big blind) folded on the Flop\n\n",
                    i % 60
                ));
            }
            s
        };

        let f1 = dir.0.join("b1.txt");
        let f2 = dir.0.join("b2.txt");
        std::fs::write(&f1, make_hh(55000001, 10)).unwrap();
        std::fs::write(&f2, make_hh(55000101, 5)).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_path.display().to_string(),
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": f1.display().to_string() })),
            )
            .await
            .status,
            200
        );

        // 1. Cold single-pass inspect returns exact 10/10 CBET_FLOP + 10 hands
        let req_body = serde_json::json!({
            "stat_id": "CBET_FLOP",
            "subject": { "kind": "all" },
            "hand_set": "action",
            "limit": 50,
            "offset": 0
        });
        let r1 = http_request(addr, "POST", "/api/stats/inspect", Some(&req_body)).await;
        assert_eq!(r1.status, 200);
        let j1 = r1.json();
        assert_eq!(j1["stat"]["actions"], 10);
        assert_eq!(j1["stat"]["opps"], 10);
        assert_eq!(j1["hands"]["total_count"], 10);
        assert_eq!(j1["hands"]["items"].as_array().unwrap().len(), 10);

        // 2. Second identical call hits `inspect_stat_cache` and returns bit-for-bit identical payload
        let r2 = http_request(addr, "POST", "/api/stats/inspect", Some(&req_body)).await;
        assert_eq!(r2.status, 200);
        assert_eq!(r2.json(), j1);

        // 3. Ingesting 5 more hands changes `db_snapshot_sig` -> cache auto-invalidates -> 15/15!
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": f2.display().to_string() })),
            )
            .await
            .status,
            200
        );
        let r3 = http_request(addr, "POST", "/api/stats/inspect", Some(&req_body)).await;
        assert_eq!(r3.status, 200);
        let j3 = r3.json();
        assert_eq!(j3["stat"]["actions"], 15);
        assert_eq!(j3["stat"]["opps"], 15);
        assert_eq!(j3["hands"]["total_count"], 15);
        assert_eq!(j3["hands"]["items"].as_array().unwrap().len(), 15);

        srv_handle.abort();
    }

    #[tokio::test]
    async fn e2e_v5026_nested_folders_pots_report_custom_popup_and_auto_import() {
        let tmp = TempDir::new("v5026_e2e");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let db1_path = tmp.0.join("hero_main.pddb");
        let db2_path = tmp.0.join("other_db.pddb");
        let watch_dir = tmp.0.join("gg_drop_folder");
        std::fs::create_dir_all(&watch_dir).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path.clone()).await;

        // 1. Create and activate DB1
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db1_path.display().to_string(),
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );

        // 2. AUTO-IMPORT: drop an anonymous GG/PokerStars "Hero" hand into watch folder with Hero -> HeroAlpha rename!
        let gg_hand_1 = "\
PokerStars Hand #990001001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/28 12:00:00 UTC
Table 'Drop1' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: VilA ($100.00 in chips)
Seat 3: VilB ($100.00 in chips)
VilA: posts small blind $0.50
VilB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [As Ks]
Hero: raises $2.00 to $3.00
VilA: calls $2.50
VilB: calls $2.00
*** FLOP *** [Ah Kd 4c]
VilA: checks
VilB: checks
Hero: bets $6.00
VilA: calls $6.00
VilB: calls $6.00
*** TURN *** [Ah Kd 4c] [7d]
VilA: checks
VilB: checks
Hero: bets $20.00
VilA: calls $20.00
VilB: folds
*** RIVER *** [Ah Kd 4c 7d] [2s]
VilA: checks
Hero: bets $35.00
VilA: folds
Uncalled bet ($35.00) returned to Hero
Hero collected $65.00 from pot
*** SUMMARY ***
Total pot $67.00 | Rake $2.00
Board [Ah Kd 4c 7d 2s]
";
        let drop_file = watch_dir.join("session1.txt");
        std::fs::write(&drop_file, gg_hand_1).unwrap();

        let add_wf = http_request(
            addr,
            "POST",
            "/api/auto-import/folders",
            Some(&serde_json::json!({
                "path": watch_dir.display().to_string(),
                "label": "GG Drop",
                "enabled": true,
                "target_db_path": db1_path.display().to_string(),
                "rename_hero_to": "HeroAlpha",
                "store_raw_text": true
            })),
        )
        .await;
        assert_eq!(add_wf.status, 200);
        assert_eq!(add_wf.json()["config"]["enabled"], true);

        let scan1 = http_request(
            addr,
            "POST",
            "/api/auto-import/scan-now",
            Some(&serde_json::json!({ "force_immediate": true })),
        )
        .await;
        assert_eq!(scan1.status, 200);
        assert_eq!(scan1.json()["ran"], true);
        assert_eq!(scan1.json()["hands_inserted"], 1);
        assert_eq!(scan1.json()["files_processed"], 1);

        // Second immediate scan on unchanged file -> 0 files processed!
        let scan2 = http_request(
            addr,
            "POST",
            "/api/auto-import/scan-now",
            Some(&serde_json::json!({ "force_immediate": true })),
        )
        .await;
        assert_eq!(scan2.status, 200);
        assert_eq!(scan2.json()["hands_inserted"], 0);
        assert_eq!(scan2.json()["files_processed"], 0);

        // Append a second all-in preflop hand to the SAME file -> incremental import adds strictly +1 hand!
        let gg_hand_2 = "\n\
PokerStars Hand #990001002: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/28 12:05:00 UTC
Table 'Drop1' 6-max Seat #1 is the button
Seat 1: Hero ($50.00 in chips)
Seat 2: VilA ($50.00 in chips)
Hero: posts small blind $0.50
VilA: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Qc Qd]
Hero: raises $49.50 to $50.00 and is all-in
VilA: calls $49.00 and is all-in
*** FLOP *** [Ac 9h 2d]
*** TURN *** [Ac 9h 2d] [5s]
*** RIVER *** [Ac 9h 2d 5s] [3c]
*** SHOW DOWN ***
Hero: shows [Qc Qd] (a pair of Queens)
VilA: shows [As Kh] (a pair of Aces)
VilA collected $98.00 from pot
*** SUMMARY ***
Total pot $100.00 | Rake $2.00
Board [Ac 9h 2d 5s 3c]
";
        std::fs::write(&drop_file, format!("{gg_hand_1}{gg_hand_2}")).unwrap();
        let scan3 = http_request(
            addr,
            "POST",
            "/api/auto-import/scan-now",
            Some(&serde_json::json!({ "force_immediate": true })),
        )
        .await;
        assert_eq!(scan3.status, 200);
        assert_eq!(scan3.json()["hands_inserted"], 1);
        assert_eq!(scan3.json()["hands_deduped"], 1);

        // Verify Hero was renamed to HeroAlpha!
        let players = http_request(addr, "GET", "/api/players?q=HeroAlpha", None).await;
        assert_eq!(players.status, 200);
        let plist = players.json()["players"].as_array().unwrap().clone();
        assert_eq!(plist.len(), 1, "Hero must be renamed to HeroAlpha: {plist:?}");
        assert_eq!(plist[0]["name"], "HeroAlpha");
        let hero_pid = plist[0]["player_id"].as_u64().unwrap();

        // 3. NATIVE POTS REPORT + SPOT TAG FILTERS + SAVE IN NESTED FOLDER + PORTABLE EXPORT/IMPORT
        let pots_req = serde_json::json!({
            "subject": { "kind": "player", "player_id": hero_pid },
            "stack_edges_bb": [30.0, 75.0],
            "pot_edges_bb": [20.0, 80.0],
            "save": true,
            "title": "Hero Pots Audit",
            "folder": "Postflop/Spots",
            "save_preset_name": "Spot Template 1",
            "save_preset_folder": "Templates/Spots"
        });
        let pr = http_request(addr, "POST", "/api/research/pots-report", Some(&pots_req)).await;
        assert_eq!(pr.status, 200);
        let pj = pr.json();
        assert_eq!(pj["report"]["matched_hands"], 2);
        let saved_run_id = pj["saved_run_id"].as_i64().unwrap();
        let saved_preset_id = pj["saved_preset"]["preset_id"].as_i64().unwrap();
        assert_eq!(pj["saved_preset"]["folder"], "Templates/Spots");
        // Check canonical Spot Tag filters:
        // hand 1 is 3-way flop with net +36 bb (`net_gt_30`, `way3_flop`), hand 2 is `allin_pf`!
        let stas_rows = pj["report"]["by_stas_filters"].as_array().unwrap();
        let net_gt_30 = stas_rows.iter().find(|r| r["key"] == "net_gt_30").unwrap();
        let way3 = stas_rows.iter().find(|r| r["key"] == "way3_flop").unwrap();
        let allin_pf = stas_rows.iter().find(|r| r["key"] == "allin_pf").unwrap();
        assert_eq!(net_gt_30["hands"], 1, "hand 1 (+36 bb net) must hit Spot >30 bb filter");
        assert_eq!(way3["hands"], 1, "hand 1 must hit Spot 3-way flop");
        assert_eq!(allin_pf["hands"], 1, "hand 2 must hit Spot all-in preflop");
        assert_eq!(pj["report"]["top_won"].as_array().unwrap().len(), 1);
        assert_eq!(pj["report"]["top_lost"].as_array().unwrap().len(), 1);

        // Filter specifically for Won >= 20 bb postflop (HM2 preset!) -> strictly hand 1!
        let hm2_won = http_request(
            addr,
            "POST",
            "/api/research/pots-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "saw_flop": "only",
                "allin_preflop": "exclude",
                "min_won_bb": 20.0
            })),
        )
        .await;
        assert_eq!(hm2_won.status, 200);
        assert_eq!(hm2_won.json()["report"]["matched_hands"], 1);

        // Verify canonical Stas tag JSON names (`net_2_13`, `net_gt_30`, `way3_flop`) AND legacy alias `inv_2_13`!
        let stas_net = http_request(
            addr,
            "POST",
            "/api/research/pots-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "stas_tags": ["net_2_13"]
            })),
        )
        .await;
        assert_eq!(stas_net.status, 200);
        assert_eq!(stas_net.json()["report"]["matched_hands"], 0);

        let stas_inv_alias = http_request(
            addr,
            "POST",
            "/api/research/pots-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "stas_tags": ["inv_2_13"]
            })),
        )
        .await;
        assert_eq!(stas_inv_alias.status, 200, "legacy alias inv_2_13 must remain deserializable");
        assert_eq!(stas_inv_alias.json()["report"]["matched_hands"], 0);

        let stas_gt30 = http_request(
            addr,
            "POST",
            "/api/research/pots-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "stas_tags": ["net_gt_30"]
            })),
        )
        .await;
        assert_eq!(stas_gt30.status, 200);
        assert_eq!(stas_gt30.json()["report"]["matched_hands"], 1);

        let stas_3w = http_request(
            addr,
            "POST",
            "/api/research/pots-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "stas_tags": ["way3_flop"]
            })),
        )
        .await;
        assert_eq!(stas_3w.status, 200);
        assert_eq!(stas_3w.json()["report"]["matched_hands"], 1);

        // Tournament hash backfill endpoint smoke check
        let bf = http_request(addr, "POST", "/api/databases/backfill-tournaments", None).await;
        assert_eq!(bf.status, 200);
        assert_eq!(bf.json()["ok"], true);

        // Uncapped paginated hands endpoint: page 1 (limit=1) -> total_count=2, has_more=true; page 2 -> has_more=false; drill=way3_flop -> 1 hand!
        let hands_p1 = http_request(
            addr,
            "POST",
            "/api/research/pots-report/hands",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "sort": "won_desc",
                "offset": 0,
                "limit": 1
            })),
        )
        .await;
        assert_eq!(hands_p1.status, 200);
        let hp1 = hands_p1.json();
        assert_eq!(hp1["total_count"], 2);
        assert_eq!(hp1["has_more"], true);
        assert_eq!(hp1["items"].as_array().unwrap().len(), 1);
        let uid1 = hp1["items"][0]["hand_uid"].as_u64().unwrap();

        let hands_p2 = http_request(
            addr,
            "POST",
            "/api/research/pots-report/hands",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "sort": "won_desc",
                "offset": 1,
                "limit": 1
            })),
        )
        .await;
        assert_eq!(hands_p2.status, 200);
        let hp2 = hands_p2.json();
        assert_eq!(hp2["total_count"], 2);
        assert_eq!(hp2["has_more"], false);
        assert_eq!(hp2["items"].as_array().unwrap().len(), 1);
        assert_ne!(hp2["items"][0]["hand_uid"].as_u64().unwrap(), uid1);

        let hands_drill = http_request(
            addr,
            "POST",
            "/api/research/pots-report/hands",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "drill": { "kind": "stas_tag", "tag": "way3_flop" },
                "sort": "pot_desc",
                "offset": 0,
                "limit": 50
            })),
        )
        .await;
        assert_eq!(hands_drill.status, 200);
        assert_eq!(hands_drill.json()["total_count"], 1);
        assert_eq!(hands_drill.json()["has_more"], false);

        // 4. NESTED FOLDERS CRUD: create child, cascade rename, safe delete (moves items up!)
        let cf = http_request(
            addr,
            "POST",
            "/api/research/folders",
            Some(&serde_json::json!({ "scope": "runs", "folder": "Postflop/Spots/Deep" })),
        )
        .await;
        assert_eq!(cf.status, 200);

        let rf = http_request(
            addr,
            "PUT",
            "/api/research/folders",
            Some(&serde_json::json!({
                "scope": "runs",
                "old_folder": "Postflop/Spots",
                "new_folder": "Postflop/Renamed"
            })),
        )
        .await;
        assert_eq!(rf.status, 200);
        let run_after_rename = http_request(addr, "GET", &format!("/api/research/{saved_run_id}"), None).await;
        assert_eq!(run_after_rename.json()["folder"], "Postflop/Renamed");

        let df = http_request(
            addr,
            "DELETE",
            "/api/research/folders",
            Some(&serde_json::json!({
                "scope": "runs",
                "folder": "Postflop/Renamed"
            })),
        )
        .await;
        assert_eq!(df.status, 200);
        // Deleting "Postflop/Renamed" must move its saved report UP to "Postflop" (never delete it!)
        let run_after_del = http_request(addr, "GET", &format!("/api/research/{saved_run_id}"), None).await;
        assert_eq!(run_after_del.status, 200);
        assert_eq!(run_after_del.json()["folder"], "Postflop");

        // Move run to root ""
        let mv = http_request(
            addr,
            "PATCH",
            &format!("/api/research/{saved_run_id}/folder"),
            Some(&serde_json::json!({ "folder": "" })),
        )
        .await;
        assert_eq!(mv.status, 200);
        assert_eq!(mv.json()["folder"], "");

        // Export computed report (.pdreport.json) and import it into an empty second DB2!
        let exp_rep = http_request(addr, "GET", &format!("/api/research/{saved_run_id}/export"), None).await;
        assert_eq!(exp_rep.status, 200);
        let rep_json = exp_rep.json();
        assert_eq!(rep_json["format"], "hand2note5-research-report/v1");

        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db2_path.display().to_string(),
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );
        // Also confirm target-DB isolation: auto-import bound to DB1 does NOT import into DB2!
        let scan_db2 = http_request(
            addr,
            "POST",
            "/api/auto-import/scan-now",
            Some(&serde_json::json!({ "force_immediate": true })),
        )
        .await;
        assert_eq!(scan_db2.status, 200);
        assert_eq!(scan_db2.json()["hands_inserted"], 0);

        let imp_rep = http_request(
            addr,
            "POST",
            "/api/research/import",
            Some(&serde_json::json!({
                "report": rep_json,
                "folder": "Shared/FromFriend"
            })),
        )
        .await;
        assert_eq!(imp_rep.status, 200);
        assert_eq!(imp_rep.json()["folder"], "Shared/FromFriend");
        assert_eq!(imp_rep.json()["title"], "Hero Pots Audit");

        // 5. OPEN CUSTOM POPUP CRUD (POST + PUT) + TRANSITIVE AUTO-BUNDLED CUSTOM STAT EXPORT
        let create_cs1 = http_request(
            addr,
            "POST",
            "/api/stats/custom",
            Some(&serde_json::json!({
                "stat_id": "MY_TEST_EXPR",
                "name": "My Test Expr",
                "group": "Custom",
                "kind": "expression",
                "expression": { "formula": "Value(VPIP) + Value(PFR)" }
            })),
        )
        .await;
        assert_eq!(create_cs1.status, 200, "create_cs1: {}", String::from_utf8_lossy(&create_cs1.body));

        let create_cs2 = http_request(
            addr,
            "POST",
            "/api/stats/custom",
            Some(&serde_json::json!({
                "stat_id": "MY_TEST_EXPR_DERIVED",
                "name": "My Derived Expr",
                "group": "Custom",
                "kind": "expression",
                "expression": { "formula": "Value(MY_TEST_EXPR) / 2" }
            })),
        )
        .await;
        assert_eq!(create_cs2.status, 200, "create_cs2: {}", String::from_utf8_lossy(&create_cs2.body));

        let create_pop = http_request(
            addr,
            "POST",
            "/api/popups",
            Some(&serde_json::json!({
                "name": "Agent Custom Popup",
                "pages": [{
                    "id": "p1",
                    "title": "Main",
                    "path": "Main",
                    "tab_id": 1,
                    "rows": 2,
                    "cols": 2,
                    "cells": [
                        {
                            "row": 0, "col": 0, "row_span": 1, "col_span": 2,
                            "content": { "kind": "text", "text": "Header", "text_kind": "plain" },
                            "style": {}
                        },
                        {
                            "row": 1, "col": 0, "row_span": 1, "col_span": 1,
                            "content": { "kind": "bound_stat", "stat_key": "MY_TEST_EXPR_DERIVED" },
                            "style": {}
                        },
                        {
                            "row": 1, "col": 1, "row_span": 1, "col_span": 1,
                            "content": { "kind": "bound_stat", "stat_key": "UNKNOWN_STAT_XYZ" },
                            "style": {}
                        }
                    ]
                }]
            })),
        )
        .await;
        assert_eq!(create_pop.status, 200);
        let pop_id = create_pop.json()["popup"]["popup_id"].as_i64().unwrap();
        assert_eq!(
            create_pop.json()["warnings"].as_array().unwrap().len(),
            1,
            "unknown stat warning must be returned"
        );

        // Duplicate name on POST /api/popups MUST return 409 Conflict (never silently overwrite!)
        let dup_pop = http_request(
            addr,
            "POST",
            "/api/popups",
            Some(&serde_json::json!({
                "name": "Agent Custom Popup",
                "pages": [{
                    "id": "p1",
                    "title": "Main",
                    "path": "Main",
                    "tab_id": 1,
                    "rows": 1,
                    "cols": 1,
                    "cells": []
                }]
            })),
        )
        .await;
        assert_eq!(dup_pop.status, 409, "duplicate popup name on POST must return 409 Conflict");

        // Update via PUT /api/popups/{id} removing the unknown stat
        let upd_pop = http_request(
            addr,
            "PUT",
            &format!("/api/popups/{pop_id}"),
            Some(&serde_json::json!({
                "name": "Agent Custom Popup v2",
                "pages": [{
                    "id": "p1",
                    "title": "Main",
                    "path": "Main",
                    "tab_id": 1,
                    "rows": 2,
                    "cols": 2,
                    "cells": [
                        {
                            "row": 0, "col": 0, "row_span": 1, "col_span": 2,
                            "content": { "kind": "bound_stat", "stat_key": "MY_TEST_EXPR_DERIVED" },
                            "style": {}
                        }
                    ]
                }]
            })),
        )
        .await;
        assert_eq!(upd_pop.status, 200);
        assert_eq!(upd_pop.json()["popup"]["name"], "Agent Custom Popup v2");
        assert_eq!(upd_pop.json()["warnings"].as_array().unwrap().len(), 0);

        // Export ONLY that popup with `include_custom_stats: false` -> BOTH MY_TEST_EXPR_DERIVED AND MY_TEST_EXPR MUST auto-bundle!
        // Also export our saved foldered preset and verify its folder round-trips in `.pdpack.json`!
        let exp_pack = http_request(
            addr,
            "POST",
            "/api/config/export",
            Some(&serde_json::json!({
                "popup_ids": [pop_id],
                "include_all_popups": false,
                "include_custom_stats": false,
                "include_sizing_buckets": false,
                "include_research_presets": true,
                "preset_ids": [saved_preset_id],
                "include_aliases": false
            })),
        )
        .await;
        assert_eq!(exp_pack.status, 200);
        let epj = exp_pack.json();
        assert_eq!(epj["popups_count"], 1);
        assert_eq!(
            epj["custom_stats_count"], 2,
            "referenced custom stat + its transitive expression dependency must auto-bundle on single-popup export!"
        );
        assert_eq!(epj["pack"]["research_presets"][0]["folder"], "Templates/Spots");

        srv_handle.abort();
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn bulochka_cabinet_sync_school_dedup_and_missing_hand_import() {
        let mark_pushed: Arc<std::sync::Mutex<Option<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(None));
        let mark_pushed_srv = mark_pushed.clone();
        let uploaded_zip_text: Arc<std::sync::Mutex<String>> =
            Arc::new(std::sync::Mutex::new(String::new()));
        let uploaded_zip_srv = uploaded_zip_text.clone();

        let missing_cabinet_hand_raw = "\
PokerStars Hand #9100009999: Tournament #777001, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/11/27 14:15:00 UTC [2026/11/27 14:15:00 UTC]
Table '777001 1' 6-max Seat #1 is the button
Seat 1: SchoolHero (5000 in chips)
Seat 2: VilA (5000 in chips)
Seat 3: VilB (5000 in chips)
VilA: posts small blind 25
VilB: posts big blind 50
*** HOLE CARDS ***
Dealt to SchoolHero [Ah Kd]
SchoolHero: raises 50 to 100
VilA: folds
VilB: calls 50
*** FLOP *** [As 7d 2c]
VilB: checks
SchoolHero: checks
*** TURN *** [As 7d 2c] [9h]
VilB: checks
SchoolHero: checks
*** RIVER *** [As 7d 2c 9h] [3s]
VilB: checks
SchoolHero: checks
*** SHOW DOWN ***
VilB: shows [Qh Jc] (high card Ace)
SchoolHero: shows [Ah Kd] (a pair of Aces)
SchoolHero collected 225 from pot
*** SUMMARY ***
Total pot 225 | Rake 0
Board [As 7d 2c 9h 3s]
Seat 1: SchoolHero (button) showed [Ah Kd] and won (225)
Seat 2: VilA (small blind) folded before Flop
Seat 3: VilB (big blind) showed [Qh Jc] and lost
";
        let missing_raw_srv = missing_cabinet_hand_raw.to_string();

        // 2026-11-28 12:00:00 UTC = 15:00 MSK watermark
        let last_hand_at_ms = chrono::DateTime::parse_from_rfc3339("2026-11-28T12:00:00Z")
            .unwrap()
            .timestamp()
            * 1000;

        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_base = format!("http://{mock_addr}");
        let mock_base_for_url = mock_base.clone();

        let mock_app = Router::new()
            .route(
                "/api/v1/me",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "auth_kind": "api_key",
                        "key_last4": "7777",
                        "hands_left": 150000,
                        "hands_held": 0,
                        "eval_left": null,
                        "credits_balance": 20,
                        "credits_held": 0,
                        "plan": { "kind": "school", "name": "AcademyDemo", "expires_at": "2026-12-31T00:00:00Z", "renews": true },
                        "coach_mode": false,
                        "trial": { "active": false, "ask_models_allowed": [] }
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet",
                get(move || async move {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "role": "student",
                        "target": "schoolhero",
                        "label": "SchoolHero",
                        "school_auto_upload": true,
                        "total_hands": 12000,
                        "first_day": "2026-11-27",
                        "last_day": "2026-11-28",
                        "last_hand_at": last_hand_at_ms,
                        "days": { "2026-11-27": 800, "2026-11-28": 400 },
                        "months": [
                            { "month": "2026-11", "count_10": 2, "count_20": 0, "version_10": "sha:v1", "version_20": "" }
                        ],
                        "updated_at": last_hand_at_ms
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet/mistakes",
                get(move |axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>| {
                    let raw_m = missing_raw_srv.clone();
                    async move {
                        // Simulate bulochka.gg's 3.5 MB byte-cap pagination: return 1 item per page
                        // with `has_more: true, next_offset: 1` even though client requested `limit=200`!
                        // Also tag 9100001001 as `"GGPoker"` while local DB has `Room::PokerStars` to verify
                        // room-agnostic dedup fallback for translated school auto-upload hands.
                        let off: usize = params
                            .get("offset")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        let (mistakes_arr, has_more, next_offset) = if off == 0 {
                            (
                                vec![serde_json::json!({
                                    "hand_id": "9100001001",
                                    "room": "GGPoker",
                                    "nick": "SchoolHero",
                                    "flag_key": "fk_1001",
                                    "done": true,
                                    "starred": true,
                                    "zone": "<10%",
                                    "hero_action": "check",
                                    "models_consensus": "raise",
                                    "hero_action_prob_avg": 0.05,
                                    "hero_dec_index": 1,
                                    "topic": "RvBB",
                                    "decision": "cbet_ip",
                                    "tournament_type": "fz",
                                    "bounty": false,
                                    "spot": { "street": "flop", "pot_bb": 4.5, "to_call_bb": 0.0 },
                                    "models": [
                                        { "model": "Glum", "fold": 0.0, "check": 0.05, "call": 0.0, "raise": 0.95, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.1, 0.75, 0.1, 0.0, 0.0] }
                                    ]
                                })],
                                true,
                                serde_json::json!(1),
                            )
                        } else {
                            (
                                vec![serde_json::json!({
                                    "hand_id": "9100009999",
                                    "room": "PokerStars",
                                    "nick": "SchoolHero",
                                    "flag_key": "fk_9999",
                                    "done": false,
                                    "starred": false,
                                    "zone": "<10%",
                                    "hero_action": "check",
                                    "models_consensus": "raise",
                                    "hero_action_prob_avg": 0.04,
                                    "hero_dec_index": 1,
                                    "topic": "RvBB",
                                    "decision": "cbet_ip",
                                    "tournament_type": "fz",
                                    "bounty": false,
                                    "spot": { "street": "flop", "pot_bb": 4.5, "to_call_bb": 0.0 },
                                    "models": [
                                        { "model": "Glum", "fold": 0.0, "check": 0.04, "call": 0.0, "raise": 0.96, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.1, 0.76, 0.1, 0.0, 0.0] }
                                    ],
                                    "hand_history": raw_m
                                })],
                                false,
                                serde_json::Value::Null,
                            )
                        };
                        axum::Json(serde_json::json!({
                            "ok": true,
                            "month": "2026-11",
                            "threshold": "20",
                            "total": 2,
                            "offset": off,
                            "returned": mistakes_arr.len(),
                            "has_more": has_more,
                            "next_offset": next_offset,
                            "size_lo": [0.0, 0.308, 0.444, 0.767, 1.104],
                            "size_hi": [0.308, 0.444, 0.767, 1.104, 9.99],
                            "mistakes": mistakes_arr
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/cabinet/marks",
                post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let slot = mark_pushed_srv.clone();
                    async move {
                        *slot.lock().unwrap() = Some(body);
                        axum::Json(serde_json::json!({ "ok": true }))
                    }
                }),
            )
            .route(
                "/api/v1/uploads/url",
                post(move || {
                    let base = mock_base_for_url.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "id": "up_school_1",
                            "files": [{ "upload_url": format!("{base}/mock-school-put") }]
                        }))
                    }
                }),
            )
            .route(
                "/mock-school-put",
                axum::routing::put(move |body: axum::body::Bytes| {
                    let slot = uploaded_zip_srv.clone();
                    async move {
                        let cursor = std::io::Cursor::new(body.to_vec());
                        if let Ok(mut zr) = zip::ZipArchive::new(cursor) {
                            if let Ok(mut f) = zr.by_index(0) {
                                use std::io::Read as _;
                                let mut s = String::new();
                                let _ = f.read_to_string(&mut s);
                                *slot.lock().unwrap() = s;
                            }
                        }
                        axum::http::StatusCode::OK
                    }
                }),
            )
            .route(
                "/api/v1/uploads/{id}/start",
                post(|| async { axum::Json(serde_json::json!({ "ok": true, "status": "queued" })) }),
            );

        let mock_handle = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        let tmp = TempDir::new("bulochka_cabinet_e2e");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let db_path = tmp.0.join("school_hero.pddb");
        let hh_file = tmp.0.join("local_hands.txt");
        // Local DB has:
        // 1) Hand #9100001001 on 2026-11-27 (already analyzed by school auto-upload!)
        // 2) Hand #9100001002 on 2026-11-28 10:00 UTC (before 12:00 UTC watermark -> already covered by cabinet!)
        // 3) Hand #9100001003 on 2026-11-28 16:00 UTC (fresh evening hand AFTER watermark -> NEW!)
        let local_hh = "\
PokerStars Hand #9100001001: Tournament #777001, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/11/27 18:00:00 UTC [2026/11/27 18:00:00 UTC]
Table '777001 1' 6-max Seat #1 is the button
Seat 1: SchoolHero (5000 in chips)
Seat 2: VilA (5000 in chips)
Seat 3: VilB (5000 in chips)
VilA: posts small blind 25
VilB: posts big blind 50
*** HOLE CARDS ***
Dealt to SchoolHero [As Ks]
SchoolHero: raises 50 to 100
VilA: folds
VilB: calls 50
*** FLOP *** [Ac 7d 2h]
VilB: checks
SchoolHero: checks
*** TURN *** [Ac 7d 2h] [9c]
VilB: checks
SchoolHero: checks
*** RIVER *** [Ac 7d 2h 9c] [3d]
VilB: checks
SchoolHero: checks
*** SHOW DOWN ***
VilB: shows [Qh Jc] (high card Ace)
SchoolHero: shows [As Ks] (a pair of Aces)
SchoolHero collected 225 from pot
*** SUMMARY ***
Total pot 225 | Rake 0
Board [Ac 7d 2h 9c 3d]

PokerStars Hand #9100001002: Tournament #777002, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/11/28 10:00:00 UTC [2026/11/28 10:00:00 UTC]
Table '777002 1' 6-max Seat #1 is the button
Seat 1: SchoolHero (5000 in chips)
Seat 2: VilA (5000 in chips)
Seat 3: VilB (5000 in chips)
VilA: posts small blind 25
VilB: posts big blind 50
*** HOLE CARDS ***
Dealt to SchoolHero [Qs Qd]
SchoolHero: raises 50 to 100
VilA: folds
VilB: folds
Uncalled bet (50) returned to SchoolHero
SchoolHero collected 125 from pot
*** SUMMARY ***
Total pot 125 | Rake 0

PokerStars Hand #9100001003: Tournament #777003, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/11/28 16:00:00 UTC [2026/11/28 16:00:00 UTC]
Table '777003 1' 6-max Seat #1 is the button
Seat 1: SchoolHero (5000 in chips)
Seat 2: VilA (5000 in chips)
Seat 3: VilB (5000 in chips)
VilA: posts small blind 25
VilB: posts big blind 50
*** HOLE CARDS ***
Dealt to SchoolHero [Js Jd]
SchoolHero: raises 50 to 100
VilA: folds
VilB: folds
Uncalled bet (50) returned to SchoolHero
SchoolHero collected 125 from pot
*** SUMMARY ***
Total pot 125 | Rake 0
";
        std::fs::write(&hh_file, local_hh).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_path.display().to_string(),
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": hh_file.display().to_string() })),
            )
            .await
            .status,
            200
        );
        let pl = http_request(addr, "GET", "/api/players?q=SchoolHero", None).await;
        let hero_pid = pl.json()["players"][0]["player_id"].as_u64().unwrap();

        // Connect school key against mock upstream
        let conn = http_request(
            addr,
            "POST",
            "/api/bulochka/connect",
            Some(&serde_json::json!({
                "api_key": "vyk_school_test_key_0123456789abcdef",
                "base_url": mock_base
            })),
        )
        .await;
        assert_eq!(conn.status, 200);

        // 1. BEFORE cabinet sync: school account MUST block accidental re-upload!
        let prev_before = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/preview",
            Some(&serde_json::json!({ "subject": { "kind": "player", "player_id": hero_pid } })),
        )
        .await;
        assert_eq!(prev_before.status, 200);
        assert_eq!(prev_before.json()["cabinet_sync_required"], true);
        assert_eq!(prev_before.json()["will_send"], 0);

        // 2. Sync cabinet -> matches local 9100001001 AND auto-imports missing 9100009999!
        let sync1 = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/sync-cabinet",
            Some(&serde_json::json!({})),
        )
        .await;
        assert_eq!(sync1.status, 200);
        let sj1 = sync1.json();
        assert_eq!(sj1["supports_cabinet_api"], true);
        assert_eq!(sj1["months_synced"], 1);
        assert_eq!(sj1["mistakes_fetched"], 2);
        assert_eq!(sj1["mistakes_matched_local"], 2);
        assert_eq!(sj1["hands_imported"], 1);
        assert_eq!(sj1["mistakes_unmatched"], 0);

        // 3. Second sync is incremental -> 0 months re-downloaded!
        let sync2 = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/sync-cabinet",
            Some(&serde_json::json!({})),
        )
        .await;
        assert_eq!(sync2.status, 200);
        assert_eq!(sync2.json()["months_synced"], 0);

        // 4. Local mistakes now include BOTH synced hands, preserving done/starred!
        let mistakes = http_request(
            addr,
            "GET",
            &format!("/api/bulochka/vychitka/mistakes?hero_player_id={hero_pid}&zone=all"),
            None,
        )
        .await;
        assert_eq!(mistakes.status, 200);
        let m_items = mistakes.json()["items"].as_array().unwrap().clone();
        assert_eq!(m_items.len(), 2);
        let m_1001 = m_items
            .iter()
            .find(|x| x["eval"]["hand_id"] == "9100001001")
            .unwrap();
        assert_eq!(m_1001["reviewed"], true);
        assert_eq!(m_1001["starred"], true);
        let uid_1001 = m_1001["hand_uid"].as_u64().unwrap();

        // 5. AFTER cabinet sync: preview excludes 9100001001, 9100009999 (already_sent) AND 9100001002 (covered by cabinet day+watermark),
        // leaving ONLY fresh evening hand 9100001003!
        let prev_after = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/preview",
            Some(&serde_json::json!({ "subject": { "kind": "player", "player_id": hero_pid } })),
        )
        .await;
        assert_eq!(prev_after.status, 200);
        let pa = prev_after.json();
        assert_eq!(pa["cabinet_sync_required"], false);
        assert_eq!(pa["already_in_cabinet"], 1, "9100001002 before watermark must be protected as already_in_cabinet");
        assert_eq!(pa["new_to_send"], 1, "only fresh evening hand 9100001003 should be sent");
        assert_eq!(pa["will_send"], 1);

        // 6. Start upload -> MUST send ONLY 9100001003 with its REAL room_hand_id (never internal hand_uid)!
        let start = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/start",
            Some(&serde_json::json!({ "subject": { "kind": "player", "player_id": hero_pid } })),
        )
        .await;
        assert_eq!(start.status, 200);
        assert_eq!(start.json()["hands_sent_total"], 1);
        let sent_hh = uploaded_zip_text.lock().unwrap().clone();
        assert!(
            sent_hh.contains("PokerStars Hand #9100001003:"),
            "exported HH must preserve real room_hand_id 9100001003: {sent_hh}"
        );

        // 7. Marking reviewed/starred locally pushes flag_key back to /api/v1/cabinet/marks!
        let mk = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/mark",
            Some(&serde_json::json!({
                "hand_uid": uid_1001,
                "hero_player_id": hero_pid,
                "reviewed": false,
                "starred": true
            })),
        )
        .await;
        assert_eq!(mk.status, 200);
        // Brief yield for background tokio::spawn POST /api/v1/cabinet/marks
        for _ in 0..20 {
            if mark_pushed.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let pushed = mark_pushed
            .lock()
            .unwrap()
            .clone()
            .expect("expected background push to /api/v1/cabinet/marks");
        assert_eq!(pushed["flag_key"], "fk_1001");
        assert_eq!(pushed["done"], false);
        assert_eq!(pushed["starred"], true);
        assert_eq!(pushed["month"], "2026-11");

        mock_handle.abort();
        srv_handle.abort();
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn bulochka_processing_status_foreign_cabinet_guard_and_study_set_e2e() {
        use axum::routing::{get, post};
        use axum::Router;
        use tokio::net::TcpListener;

        let upload_polls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let upload_polls_srv = upload_polls.clone();
        let eval_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let eval_calls_srv = eval_calls.clone();

        let last_hand_at_ms = chrono::DateTime::parse_from_rfc3339("2026-11-28T12:00:00Z")
            .unwrap()
            .timestamp()
            * 1000;

        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_base = format!("http://{mock_addr}");
        let mock_base_for_url = mock_base.clone();

        let mock_app = Router::new()
            .route(
                "/api/v1/me",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "auth_kind": "api_key",
                        "key_last4": "8888",
                        "hands_left": 5000,
                        "hands_held": 0,
                        "eval_left": null,
                        "credits_balance": 20,
                        "credits_held": 0,
                        "plan": { "kind": "school", "name": "AcademyDemo", "expires_at": "2026-12-31T00:00:00Z", "renews": true },
                        "coach_mode": false,
                        "limits": {
                            "upload_max_files": 50,
                            "upload_max_file_bytes": 314572800,
                            "upload_max_hands": 100000,
                            "evaluate_price_hands": 20,
                            "evaluate_min_age_minutes": 0,
                            "evaluate_rate_per_minute": 60
                        },
                        "trial": { "active": false, "ask_models_allowed": [] }
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet",
                get(move || async move {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "role": "student",
                        "target": "schoolhero",
                        "label": "SchoolHero",
                        "school_auto_upload": true,
                        "total_hands": 900,
                        "first_day": "2026-11-27",
                        "last_day": "2026-11-28",
                        "last_hand_at": last_hand_at_ms,
                        "days": { "2026-11-27": 500, "2026-11-28": 400 },
                        "months": [
                            { "month": "2026-11", "count_10": 1, "count_20": 0, "version_10": "v1", "version_20": "" }
                        ],
                        "updated_at": last_hand_at_ms
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet/mistakes",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "total": 1,
                        "has_more": false,
                        "size_lo": [0.0, 0.308, 0.444, 0.767, 1.104],
                        "size_hi": [0.308, 0.444, 0.767, 1.104, 9.99],
                        "mistakes": [
                            {
                                "hand_id": "9200001001",
                                "room": "PokerStars",
                                "nick": "SchoolHero",
                                "flag_key": "fk_9201",
                                "zone": "<10%",
                                "hero_action": "fold",
                                "models_consensus": "raise",
                                "hero_action_prob_avg": 0.04,
                                "hero_dec_index": 0,
                                "spot": { "street": "preflop", "pot_bb": 1.5, "to_call_bb": 1.0 },
                                "models": [
                                    { "model": "Glum", "fold": 0.04, "check": 0.0, "call": 0.06, "raise": 0.90, "allin": 0.0 }
                                ]
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/api/v1/uploads/url",
                post(move || {
                    let base = mock_base_for_url.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "id": "up_proc_1",
                            "files": [{ "upload_url": format!("{base}/mock-put-proc") }]
                        }))
                    }
                }),
            )
            .route(
                "/mock-put-proc",
                axum::routing::put(|| async { axum::http::StatusCode::OK }),
            )
            .route(
                "/api/v1/uploads/{id}/start",
                post(|| async { axum::Json(serde_json::json!({ "ok": true, "status": "queued" })) }),
            )
            .route(
                "/api/v1/uploads/{id}",
                get(move || {
                    let polls = upload_polls_srv.clone();
                    async move {
                        let n = polls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if n == 0 {
                            axum::Json(serde_json::json!({
                                "status": "processing",
                                "hands_parsed": 0,
                                "mistakes_count": 0,
                                "charged_hands": 0
                            }))
                        } else {
                            axum::Json(serde_json::json!({
                                "status": "done",
                                "hands_parsed": 1,
                                "mistakes_count": 0,
                                "charged_hands": 1
                            }))
                        }
                    }
                }),
            )
            .route(
                "/api/v1/uploads/{id}/mistakes",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "total": 0,
                        "has_more": false,
                        "size_lo": [0.0, 0.308, 0.444, 0.767, 1.104],
                        "size_hi": [0.308, 0.444, 0.767, 1.104, 9.99],
                        "mistakes": []
                    }))
                }),
            )
            .route(
                "/api/v1/hands/evaluate",
                post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let calls = eval_calls_srv.clone();
                    async move {
                        let idx = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let hh = body["hand_history"].as_str().unwrap_or("");
                        if hh.contains("9200002001") {
                            axum::Json(serde_json::json!({
                                "ok": true,
                                "hand_id": "9200002001",
                                "charged": 20,
                                "hands_left": 4980u64.saturating_sub(u64::from(idx) * 20),
                                "size_lo": [0.0, 0.308, 0.444, 0.767, 1.104],
                                "size_hi": [0.308, 0.444, 0.767, 1.104, 9.99],
                                "decisions": [
                                    {
                                        "street": "preflop",
                                        "pot_bb": 1.5,
                                        "to_call_bb": 1.0,
                                        "hero_action": "raise",
                                        "models_consensus": "raise",
                                        "zone": "ok",
                                        "hero_dec_index": 0,
                                        "hero_action_prob_avg": 0.90,
                                        "models": [
                                            { "model": "Glum", "fold": 0.05, "check": 0.0, "call": 0.05, "raise": 0.90, "allin": 0.0, "raise_size_pot": 0.50 },
                                            { "model": "TylerRM", "fold": 0.05, "check": 0.0, "call": 0.05, "raise": 0.90, "allin": 0.0, "raise_size_pot": 0.50 }
                                        ]
                                    },
                                    {
                                        "street": "river",
                                        "pot_bb": 8.5,
                                        "to_call_bb": 0.0,
                                        "hero_action": "fold",
                                        "models_consensus": "raise",
                                        "zone": "<10%",
                                        "hero_dec_index": 1,
                                        "hero_action_prob_avg": 0.05,
                                        "topic": "River CBet",
                                        "models": [
                                            { "model": "Glum", "fold": 0.10, "check": 0.20, "call": 0.0, "raise": 0.70, "allin": 0.0, "raise_size_pot": 0.50 },
                                            { "model": "TylerRM", "fold": 0.10, "check": 0.20, "call": 0.0, "raise": 0.70, "allin": 0.0, "raise_size_pot": 0.50 }
                                        ]
                                    }
                                ]
                            }))
                        } else {
                            axum::Json(serde_json::json!({
                                "ok": true,
                                "hand_id": "9200002002",
                                "charged": 20,
                                "hands_left": 4980u64.saturating_sub(u64::from(idx) * 20),
                                "size_lo": [0.0, 0.308, 0.444, 0.767, 1.104],
                                "size_hi": [0.308, 0.444, 0.767, 1.104, 9.99],
                                "decisions": [
                                    {
                                        "street": "river",
                                        "pot_bb": 10.0,
                                        "to_call_bb": 3.0,
                                        "hero_action": "fold",
                                        "models_consensus": "fold",
                                        "zone": "ok",
                                        "hero_dec_index": 1,
                                        "hero_action_prob_avg": 0.60,
                                        "topic": "River Defend",
                                        "models": [
                                            { "model": "Glum", "fold": 0.60, "check": 0.0, "call": 0.40, "raise": 0.0, "allin": 0.0 },
                                            { "model": "TylerRM", "fold": 0.60, "check": 0.0, "call": 0.40, "raise": 0.0, "allin": 0.0 }
                                        ]
                                    }
                                ]
                            }))
                        }
                    }
                }),
            );

        let mock_handle = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        let tmp = TempDir::new("bulochka_study_e2e");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let db_path = tmp.0.join("mixed_players.pddb");
        let hh_file = tmp.0.join("hands.txt");

        let hands_txt = "\
PokerStars Hand #9200001001: Tournament #888001, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/11/27 18:00:00 UTC [2026/11/27 18:00:00 UTC]
Table '888001 1' 6-max Seat #1 is the button
Seat 1: SchoolHero (5000 in chips)
Seat 2: VilA (5000 in chips)
Seat 3: VilB (5000 in chips)
VilA: posts small blind 25
VilB: posts big blind 50
*** HOLE CARDS ***
Dealt to SchoolHero [As Ks]
SchoolHero: raises 50 to 100
VilA: folds
VilB: folds
Uncalled bet (50) returned to SchoolHero
SchoolHero collected 125 from pot
*** SUMMARY ***
Total pot 125 | Rake 0

PokerStars Hand #9200001002: Tournament #888002, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/11/28 16:00:00 UTC [2026/11/28 16:00:00 UTC]
Table '888002 1' 6-max Seat #1 is the button
Seat 1: SchoolHero (5000 in chips)
Seat 2: VilA (5000 in chips)
Seat 3: VilB (5000 in chips)
VilA: posts small blind 25
VilB: posts big blind 50
*** HOLE CARDS ***
Dealt to SchoolHero [Kd Kh]
SchoolHero: raises 50 to 100
VilA: folds
VilB: folds
Uncalled bet (50) returned to SchoolHero
SchoolHero collected 125 from pot
*** SUMMARY ***
Total pot 125 | Rake 0

PokerStars Hand #9200002001: Tournament #888003, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/11/27 19:00:00 UTC [2026/11/27 19:00:00 UTC]
Table '888003 1' 6-max Seat #1 is the button
Seat 1: ForeignOp (5000 in chips)
Seat 2: VilA (5000 in chips)
Seat 3: VilB (5000 in chips)
VilA: posts small blind 25
VilB: posts big blind 50
*** HOLE CARDS ***
Dealt to ForeignOp [Ah Qd]
ForeignOp: raises 50 to 100
VilA: folds
VilB: calls 50
*** FLOP *** [Ac 7d 2h]
VilB: checks
ForeignOp: checks
*** TURN *** [Ac 7d 2h] [9c]
VilB: checks
ForeignOp: checks
*** RIVER *** [Ac 7d 2h 9c] [3d]
VilB: checks
ForeignOp: bets 100
VilB: folds
Uncalled bet (100) returned to ForeignOp
ForeignOp collected 225 from pot
*** SUMMARY ***
Total pot 225 | Rake 0
Board [Ac 7d 2h 9c 3d]

PokerStars Hand #9200002002: Tournament #888004, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/11/28 08:00:00 UTC [2026/11/28 08:00:00 UTC]
Table '888004 1' 6-max Seat #1 is the button
Seat 1: ForeignOp (5000 in chips)
Seat 2: VilA (5000 in chips)
Seat 3: VilB (5000 in chips)
VilA: posts small blind 25
VilB: posts big blind 50
*** HOLE CARDS ***
Dealt to ForeignOp [Th 9h]
ForeignOp: raises 50 to 100
VilA: folds
VilB: calls 50
*** FLOP *** [Ts 7s 2c]
VilB: checks
ForeignOp: checks
*** TURN *** [Ts 7s 2c] [4d]
VilB: checks
ForeignOp: checks
*** RIVER *** [Ts 7s 2c 4d] [Jd]
VilB: bets 150
ForeignOp: folds
Uncalled bet (150) returned to VilB
VilB collected 225 from pot
*** SUMMARY ***
Total pot 225 | Rake 0
Board [Ts 7s 2c 4d Jd]
";
        std::fs::write(&hh_file, hands_txt).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_path.display().to_string(),
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": hh_file.display().to_string() })),
            )
            .await
            .status,
            200
        );

        let pl_school = http_request(addr, "GET", "/api/players?q=SchoolHero", None).await;
        let school_pid = pl_school.json()["players"][0]["player_id"].as_u64().unwrap();
        let pl_foreign = http_request(addr, "GET", "/api/players?q=ForeignOp", None).await;
        let foreign_pid = pl_foreign.json()["players"][0]["player_id"].as_u64().unwrap();

        let fh = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "VPIP",
                "subject": { "kind": "player", "player_id": foreign_pid },
                "hand_set": "opp",
                "limit": 10,
                "hands_only": true
            })),
        )
        .await;
        assert_eq!(fh.status, 200);
        let f_items = fh.json()["hands"]["items"].as_array().unwrap().clone();
        assert_eq!(f_items.len(), 2);
        let foreign_uids: Vec<u64> = f_items
            .iter()
            .map(|x| x["hand_uid"].as_u64().unwrap())
            .collect();

        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/bulochka/connect",
                Some(&serde_json::json!({
                    "api_key": "vyk_study_e2e_key_0123456789abcdef",
                    "base_url": mock_base
                })),
            )
            .await
            .status,
            200
        );

        // 1. Sync cabinet -> records SchoolHero identity on BulochkaCabinetState.
        let sync_cab = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/sync-cabinet",
            Some(&serde_json::json!({})),
        )
        .await;
        assert_eq!(sync_cab.status, 200);

        // 2. Foreign opponent on covered school dates (both full-player & explicit spot hand_uids)
        //    must NEVER be suppressed as already_in_cabinet!
        let fp_full = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": foreign_pid }
            })),
        )
        .await;
        assert_eq!(fp_full.status, 200);
        assert_eq!(fp_full.json()["is_cabinet_owner"], false);
        assert_eq!(fp_full.json()["already_in_cabinet"], 0);
        assert_eq!(fp_full.json()["will_send"], 2);

        let fp_spot = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": foreign_pid },
                "hand_uids": [foreign_uids[0]]
            })),
        )
        .await;
        assert_eq!(fp_spot.status, 200);
        assert_eq!(fp_spot.json()["is_cabinet_owner"], false);
        assert_eq!(fp_spot.json()["already_in_cabinet"], 0);
        assert_eq!(fp_spot.json()["will_send"], 1);

        // 3. Start `mistakes` study set for SchoolHero -> poll `processing` (active) -> `done` syncs study set.
        let m_start = http_request(
            addr,
            "POST",
            "/api/bulochka/study-sets/start",
            Some(&serde_json::json!({
                "name": "SchoolHero Mistakes Spot",
                "mode": "mistakes",
                "subject": { "kind": "player", "player_id": school_pid }
            })),
        )
        .await;
        assert_eq!(m_start.status, 200);
        let m_set_id = m_start.json()["set"]["set_id"].as_str().unwrap().to_string();

        let s_proc = http_request(addr, "POST", "/api/bulochka/vychitka/sync/up_proc_1", None).await;
        assert_eq!(s_proc.status, 200);
        assert_eq!(s_proc.json()["status"], "processing");

        // While `"processing"`, preview must count it in `active_uploads_count` and `in_progress_hands`!
        let p_during = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": school_pid }
            })),
        )
        .await;
        assert_eq!(p_during.status, 200);
        assert_eq!(p_during.json()["active_uploads_count"], 1);
        assert_eq!(p_during.json()["in_progress_hands"], 1);

        let s_done = http_request(addr, "POST", "/api/bulochka/vychitka/sync/up_proc_1", None).await;
        assert_eq!(s_done.status, 200);
        assert_eq!(s_done.json()["status"], "done");
        let m_detail = http_request(
            addr,
            "GET",
            &format!("/api/bulochka/study-sets/{m_set_id}"),
            None,
        )
        .await;
        assert_eq!(m_detail.status, 200);
        let md = m_detail.json();
        assert_eq!(md["set"]["status"], "done");
        assert_eq!(md["summary"]["pending_hands"], 0);
        assert_eq!(md["summary"]["ok_hands"], 1);
        assert_eq!(md["summary"]["evaluated_hands"], 1);
        assert_eq!(md["items"][0]["status"], "done");
        assert_eq!(md["items"][0]["worst_zone"], "ok");

        // 4. Study-sets preview & start (`study_all`, focus_street = "river") on ForeignOp!
        let sp = http_request(
            addr,
            "POST",
            "/api/bulochka/study-sets/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": foreign_pid },
                "hand_uids": foreign_uids,
                "focus_street": "river"
            })),
        )
        .await;
        assert_eq!(sp.status, 200);
        assert_eq!(sp.json()["is_cabinet_owner"], false);
        assert_eq!(sp.json()["recommended_mode"], "study_all");
        assert_eq!(sp.json()["eligible_hands"], 2);
        assert_eq!(sp.json()["to_evaluate_hands"], 2);
        assert_eq!(sp.json()["study_all_cost_hands"], 40);

        let st = http_request(
            addr,
            "POST",
            "/api/bulochka/study-sets/start",
            Some(&serde_json::json!({
                "name": "Foreign River Spot",
                "mode": "study_all",
                "subject": { "kind": "player", "player_id": foreign_pid },
                "hand_uids": foreign_uids,
                "focus_street": "river",
                "stat_id": "river_cbet"
            })),
        )
        .await;
        assert_eq!(st.status, 200);
        let study_set_id = st.json()["set"]["set_id"].as_str().unwrap().to_string();

        // Wait for background paced /evaluate runner (10ms localhost pacing) to reach `done`.
        let mut detail_json = serde_json::Value::Null;
        for _ in 0..80 {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            let d = http_request(
                addr,
                "GET",
                &format!("/api/bulochka/study-sets/{study_set_id}"),
                None,
            )
            .await;
            assert_eq!(d.status, 200);
            detail_json = d.json();
            if detail_json["set"]["status"] == "done" {
                break;
            }
        }
        assert_eq!(detail_json["set"]["status"], "done");
        let sum = &detail_json["summary"];
        assert_eq!(sum["evaluated_hands"], 2);
        assert_eq!(sum["ok_hands"], 1);
        assert_eq!(sum["zone_lt10_hands"], 1);
        assert_eq!(sum["target_street_decisions"], 2);
        assert_eq!(sum["decision_samples"], 2);
        assert_eq!(sum["raise_size_samples"], 1);
        assert!((sum["avg_raise_size_pot_pct"].as_f64().unwrap() - 50.0).abs() < 0.1);

        let freqs = sum["action_frequencies"].as_array().unwrap();
        let mean_of = |act: &str| -> f64 {
            freqs
                .iter()
                .find(|x| x["action"] == act)
                .unwrap()["mean_pct"]
                .as_f64()
                .unwrap()
        };
        assert!((mean_of("fold") - 35.0).abs() < 0.1);
        assert!((mean_of("check") - 10.0).abs() < 0.1);
        assert!((mean_of("call") - 20.0).abs() < 0.1);
        assert!((mean_of("raise") - 35.0).abs() < 0.1);
        assert!((mean_of("allin") - 0.0).abs() < 0.1);

        // 5. Virtual `__single_evals__` lists both evaluated hands; DELETE removes study set without deleting evals!
        let se_before = http_request(
            addr,
            "GET",
            &format!("/api/bulochka/study-sets/__single_evals__?hero_player_id={foreign_pid}"),
            None,
        )
        .await;
        assert_eq!(se_before.status, 200);
        assert_eq!(se_before.json()["items"].as_array().unwrap().len(), 2);

        let del = http_request(
            addr,
            "DELETE",
            &format!("/api/bulochka/study-sets/{study_set_id}"),
            None,
        )
        .await;
        assert_eq!(del.status, 200);
        assert_eq!(del.json()["deleted"], true);

        let ls = http_request(addr, "GET", "/api/bulochka/study-sets", None).await;
        assert_eq!(ls.status, 200);
        assert!(
            !ls.json()["sets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["set_id"] == study_set_id),
            "deleted study set must disappear from list"
        );

        let se_after = http_request(
            addr,
            "GET",
            &format!("/api/bulochka/study-sets/__single_evals__?hero_player_id={foreign_pid}"),
            None,
        )
        .await;
        assert_eq!(se_after.status, 200);
        assert_eq!(se_after.json()["items"].as_array().unwrap().len(), 2);

        mock_handle.abort();
        srv_handle.abort();
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn bulochka_global_cabinet_works_across_different_db_and_no_db() {
        let mark_pushed: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let mark_pushed_srv = mark_pushed.clone();

        let hand_hero_raw = "\
PokerStars Hand #9300001001: Tournament #888101, $20+$2 USD Hold'em No Limit - Level IV (50/100) - 2026/11/28 16:00:00 UTC [2026/11/28 16:00:00 UTC]
Table '888101 1' 6-max Seat #1 is the button
Seat 1: Hero888 (5000 in chips)
Seat 2: Opp1 (5000 in chips)
Seat 3: Opp2 (5000 in chips)
Opp1: posts small blind 50
Opp2: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero888 [Ah Kd]
Hero888: raises 100 to 200
Opp1: folds
Opp2: calls 100
*** FLOP *** [As 7d 2c]
Opp2: checks
Hero888: checks
*** TURN *** [As 7d 2c] [9h]
Opp2: checks
Hero888: checks
*** RIVER *** [As 7d 2c 9h] [3s]
Opp2: checks
Hero888: checks
*** SHOW DOWN ***
Opp2: shows [Qh Jc] (high card Ace)
Hero888: shows [Ah Kd] (a pair of Aces)
Hero888 collected 450 from pot
*** SUMMARY ***
Total pot 450 | Rake 0
Board [As 7d 2c 9h 3s]
Seat 1: Hero888 (button) showed [Ah Kd] and won (450)
Seat 2: Opp1 (small blind) folded before Flop
Seat 3: Opp2 (big blind) showed [Qh Jc] and lost
";

        let hand_alt_raw = "\
PokerStars Hand #9300001002: Tournament #888102, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/11/27 11:00:00 UTC [2026/11/27 11:00:00 UTC]
Table '888102 1' 6-max Seat #1 is the button
Seat 1: HeroAlt (5000 in chips)
Seat 2: OppA (5000 in chips)
Seat 3: OppB (5000 in chips)
OppA: posts small blind 25
OppB: posts big blind 50
*** HOLE CARDS ***
Dealt to HeroAlt [Qc Qd]
HeroAlt: raises 50 to 100
OppA: folds
OppB: calls 50
*** FLOP *** [Ks 8d 2c]
OppB: checks
HeroAlt: checks
*** TURN *** [Ks 8d 2c] [4h]
OppB: checks
HeroAlt: checks
*** RIVER *** [Ks 8d 2c 4h] [9s]
OppB: checks
HeroAlt: checks
*** SHOW DOWN ***
OppB: shows [Kc Jc] (a pair of Kings)
HeroAlt: shows [Qc Qd] (a pair of Queens)
OppB collected 225 from pot
*** SUMMARY ***
Total pot 225 | Rake 0
Board [Ks 8d 2c 4h 9s]
Seat 1: HeroAlt (button) showed [Qc Qd] and lost
Seat 2: OppA (small blind) folded before Flop
Seat 3: OppB (big blind) showed [Kc Jc] and won (225)
";

        let raw1 = hand_hero_raw.to_string();
        let raw2 = hand_alt_raw.to_string();
        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_base = format!("http://{mock_addr}");

        let mock_app = Router::new()
            .route(
                "/api/v1/me",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "auth_kind": "api_key",
                        "key_last4": "cdef",
                        "hands_left": 50000,
                        "hands_held": 0,
                        "credits_balance": 15,
                        "credits_held": 0,
                        "plan": { "kind": "pro", "name": "Pro", "expires_at": "2026-12-31T00:00:00Z", "renews": true },
                        "coach_mode": false
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "role": "street",
                        "target": "hero888",
                        "label": "Hero888",
                        "school_auto_upload": false,
                        "total_hands": 75595,
                        "first_day": "2026-11-27",
                        "last_day": "2026-11-28",
                        "last_hand_at": 1795881600000i64,
                        "days": { "2026-11-27": 400, "2026-11-28": 500 },
                        "months": [
                            { "month": "2026-11", "count_10": 1, "count_20": 2, "version_10": "v1", "version_20": "v1" }
                        ]
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet/mistakes",
                get(move || {
                    let r1 = raw1.clone();
                    let r2 = raw2.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "ok": true,
                            "month": "2026-11",
                            "threshold": "20",
                            "total": 2,
                            "offset": 0,
                            "returned": 2,
                            "has_more": false,
                            "next_offset": serde_json::Value::Null,
                            "size_lo": [0.0, 0.308, 0.444, 0.767, 1.104],
                            "size_hi": [0.308, 0.444, 0.767, 1.104, 9.99],
                            "mistakes": [
                                {
                                    "hand_id": "9300001001",
                                    "room": "PokerStars",
                                    "nick": "Hero888",
                                    "flag_key": "fk_cab_1",
                                    "done": false,
                                    "starred": false,
                                    "zone": "<10%",
                                    "hero_action": "check",
                                    "models_consensus": "raise",
                                    "hero_action_prob_avg": 0.04,
                                    "hero_dec_index": 1,
                                    "topic": "RvBB",
                                    "decision": "cbet_ip",
                                    "spot": { "street": "flop", "pot_bb": 4.5, "to_call_bb": 0.0 },
                                    "models": [
                                        { "model": "Glum", "fold": 0.0, "check": 0.04, "call": 0.0, "raise": 0.96, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.1, 0.8, 0.1, 0.0, 0.0] }
                                    ],
                                    "hand_history": r1
                                },
                                {
                                    "hand_id": "9300001002",
                                    "room": "PokerStars",
                                    "nick": "HeroAlt",
                                    "flag_key": "fk_cab_2",
                                    "done": false,
                                    "starred": false,
                                    "zone": "10-20%",
                                    "hero_action": "check",
                                    "models_consensus": "raise",
                                    "hero_action_prob_avg": 0.14,
                                    "hero_dec_index": 1,
                                    "topic": "RvBB",
                                    "decision": "cbet_ip",
                                    "spot": { "street": "flop", "pot_bb": 4.5, "to_call_bb": 0.0 },
                                    "models": [
                                        { "model": "Glum", "fold": 0.0, "check": 0.14, "call": 0.0, "raise": 0.86, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.1, 0.7, 0.1, 0.0, 0.0] }
                                    ],
                                    "hand_history": r2
                                }
                            ]
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/cabinet/marks",
                post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let slot = mark_pushed_srv.clone();
                    async move {
                        slot.lock().unwrap().push(body);
                        axum::Json(serde_json::json!({ "ok": true }))
                    }
                }),
            )
            .route(
                "/api/v1/ask",
                post(|axum::Json(_body): axum::Json<serde_json::Value>| async {
                    axum::Json(serde_json::json!({
                        "id": "ask_cab_1",
                        "thread": "thr_cab_1",
                        "price_credits": 1,
                        "status": "running"
                    }))
                }),
            )
            .route(
                "/api/v1/ask/{id}",
                get(|axum::extract::Path(id): axum::extract::Path<String>| async move {
                    axum::Json(serde_json::json!({
                        "id": id,
                        "thread": "thr_cab_1",
                        "status": "done",
                        "answer": "Cabinet ask answer",
                        "answered_by": "Gemini 4 Neon"
                    }))
                }),
            );

        let mock_handle = tokio::spawn(async move {
            axum::serve(mock_listener, mock_app).await.unwrap();
        });

        let tmp = TempDir::new("bulochka_global_cab");
        let cfg_path = tmp.0.join("global_config.sqlite");
        // 1. Start server with ZERO active databases!
        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;

        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/bulochka/connect",
                Some(&serde_json::json!({ "api_key": "vyk_global_test_key_0123456789abcdef", "base_url": mock_base })),
            )
            .await
            .status,
            200
        );

        let sync0 = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/sync-cabinet",
            Some(&serde_json::json!({})),
        )
        .await;
        assert_eq!(sync0.status, 200, "sync failed with no DB: {}", String::from_utf8_lossy(&sync0.body));
        let sj = sync0.json();
        assert_eq!(sj["ok"], true);
        assert_eq!(sj["mistakes_fetched"], 2);
        assert_eq!(sj["cabinet"]["synced_mistakes_total"], 2);

        let cab_st = http_request(addr, "GET", "/api/bulochka/vychitka/cabinet", None).await;
        assert_eq!(cab_st.status, 200);
        assert_eq!(cab_st.json()["cabinet"]["synced_mistakes_total"], 2);

        let cab_list = http_request(
            addr,
            "GET",
            "/api/bulochka/vychitka/mistakes?scope=cabinet&zone=20",
            None,
        )
        .await;
        assert_eq!(cab_list.status, 200);
        let lj = cab_list.json();
        assert_eq!(lj["total"], 2);
        let items = lj["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["hero_name"], "Hero888");
        assert_eq!(items[0]["cabinet_hand_id"], "9300001001");
        assert_eq!(items[1]["hero_name"], "HeroAlt");

        let filtered_alt = http_request(
            addr,
            "GET",
            "/api/bulochka/vychitka/mistakes?scope=cabinet&zone=20&hero_nick=HeroAlt",
            None,
        )
        .await;
        assert_eq!(filtered_alt.status, 200);
        assert_eq!(filtered_alt.json()["total"], 1);

        let cab_hand = http_request(addr, "GET", "/api/bulochka/cabinet/hands/9300001001", None).await;
        assert_eq!(cab_hand.status, 200);
        let hj = cab_hand.json();
        assert!(hj["steps"].as_array().unwrap().len() >= 5);
        assert!(hj["boards"].as_array().unwrap()[0].as_array().unwrap().len() == 5);
        assert!(hj["seats"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["player_name"] == "Hero888" && s["is_target"] == true));

        let cab_hstate = http_request(
            addr,
            "GET",
            "/api/bulochka/cabinet/hands/9300001001/state",
            None,
        )
        .await;
        assert_eq!(cab_hstate.status, 200);
        let hsj = cab_hstate.json();
        assert_eq!(hsj["eligibility"]["can_ask"], true);
        assert_eq!(hsj["eval"]["decisions"].as_array().unwrap().len(), 1);
        assert_eq!(hsj["eval_meta"]["reviewed"], false);

        let mk = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/mark",
            Some(&serde_json::json!({
                "cabinet_hand_id": "9300001001",
                "reviewed": true,
                "starred": true
            })),
        )
        .await;
        assert_eq!(mk.status, 200);
        assert_eq!(mk.json()["updated"], true);
        for _ in 0..20 {
            if !mark_pushed.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let pushed = mark_pushed.lock().unwrap().clone();
        assert!(!pushed.is_empty());
        assert_eq!(pushed[0]["flag_key"], "fk_cab_1");
        assert_eq!(pushed[0]["done"], true);
        assert_eq!(pushed[0]["starred"], true);

        let ask = http_request(
            addr,
            "POST",
            "/api/bulochka/cabinet/hands/9300001001/ask",
            Some(&serde_json::json!({ "question": "Check or cbet?" })),
        )
        .await;
        assert_eq!(ask.status, 200);
        let ask_id = ask.json()["ask_id"].as_str().unwrap().to_string();
        let ask_st = http_request(addr, "GET", &format!("/api/bulochka/ask/{ask_id}"), None).await;
        assert_eq!(ask_st.status, 200);
        assert_eq!(ask_st.json()["status"], "done");
        assert_eq!(ask_st.json()["answer_md"], "Cabinet ask answer");

        // 2. Open an unrelated database with ONLY ForeignOpp (neither Hero888 nor HeroAlt exists in DB!).
        let other_db_path = tmp.0.join("other_mining.pddb");
        let other_hh = tmp.0.join("other.txt");
        fs::write(
            &other_hh,
            "\
PokerStars Hand #9990001001: Tournament #555001, $5+$0.50 USD Hold'em No Limit - Level II (15/30) - 2026/11/28 10:00:00 UTC [2026/11/28 10:00:00 UTC]
Table '555001 1' 6-max Seat #1 is the button
Seat 1: ForeignOpp (5000 in chips)
Seat 2: ForeignSB (5000 in chips)
Seat 3: ForeignBB (5000 in chips)
ForeignSB: posts small blind 15
ForeignBB: posts big blind 30
*** HOLE CARDS ***
Dealt to ForeignOpp [Ac Ad]
ForeignOpp: raises 30 to 60
ForeignSB: folds
ForeignBB: folds
Uncalled bet (30) returned to ForeignOpp
ForeignOpp collected 75 from pot
*** SUMMARY ***
Total pot 75 | Rake 0
Seat 1: ForeignOpp (button) collected (75)
Seat 2: ForeignSB (small blind) folded before Flop
Seat 3: ForeignBB (big blind) folded before Flop
",
        )
        .unwrap();

        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": other_db_path.display().to_string(),
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": other_hh.display().to_string() })),
            )
            .await
            .status,
            200
        );
        let pl_other = http_request(addr, "GET", "/api/players?q=ForeignOpp", None).await;
        let other_pid = pl_other.json()["players"][0]["player_id"].as_u64().unwrap();

        // Cabinet mistakes remain 100% visible across DB switch and unrelated player filter!
        let cab_after_db = http_request(
            addr,
            "GET",
            "/api/bulochka/vychitka/mistakes?scope=cabinet&zone=20",
            None,
        )
        .await;
        assert_eq!(cab_after_db.status, 200);
        let cab_after_json = cab_after_db.json();
        assert_eq!(cab_after_json["total"], 2);
        assert_eq!(cab_after_json["items"][0]["reviewed"], true);
        assert_eq!(cab_after_json["items"][0]["starred"], true);

        // DB-scoped query for ForeignOpp stays isolated at 0.
        let db_scoped = http_request(
            addr,
            "GET",
            &format!("/api/bulochka/vychitka/mistakes?scope=db&hero_player_id={other_pid}"),
            None,
        )
        .await;
        assert_eq!(db_scoped.status, 200);
        assert_eq!(db_scoped.json()["total"], 0);

        mock_handle.abort();
        srv_handle.abort();
    }

    // VYA-2: the pre-upload cabinet refresh must override a stale global cabinet state.
    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn vychitka_start_uses_fresh_cabinet_over_stale_global_state() {
        use axum::extract::Path as AxumPath;
        let tmp = TempDir::new("pd_server_fresh_cabinet_refresh");
        let db_dir = tmp.0.join("vh.pddb");
        let cfg_dir = tmp.0.join("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.sqlite");

        let cab_json = Arc::new(std::sync::Mutex::new(serde_json::json!({
            "role": "street", "target": "vychhero", "label": "vychhero",
            "school_auto_upload": true, "total_hands": 1, "last_day": "2026-12-01",
            "days": { "2026-12-01": 1 }
        })));
        let cab_cl = cab_json.clone();
        let puts: Arc<std::sync::Mutex<Vec<Vec<String>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let puts_cl = puts.clone();
        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_base = format!("http://{}", mock_listener.local_addr().unwrap());
        let mb2 = mock_base.clone();
        let mock_app = Router::new()
            .route("/api/v1/me", get(|| async { axum::Json(serde_json::json!({"ok": true,"auth_kind":"api_key","key_last4":"4242","hands_left":10000,"eval_left":100})) }))
            .route("/api/v1/cabinet", get(move || { let c = cab_cl.clone(); async move { axum::Json(c.lock().unwrap().clone()) } }))
            .route("/api/v1/uploads/url", post(move || {
                let mb = mb2.clone();
                async move { axum::Json(serde_json::json!({"id": "up_1", "files": [{"name":"a.zip","upload_url": format!("{mb}/put/up_1")}]})) }
            }))
            .route("/put/{id}", axum::routing::put(move |body: axum::body::Bytes| {
                let slot = puts_cl.clone();
                async move {
                    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(body.to_vec())).unwrap();
                    let mut text = String::new();
                    std::io::Read::read_to_string(&mut archive.by_index(0).unwrap(), &mut text).unwrap();
                    let found: Vec<String> = text.lines().filter_map(|l| l.strip_prefix("PokerStars Hand #").and_then(|r| r.split(':').next()).map(|s| s.to_string())).collect();
                    slot.lock().unwrap().push(found);
                    axum::http::StatusCode::OK
                }
            }))
            .route("/api/v1/uploads/{id}/start", post(|AxumPath(id): AxumPath<String>| async move { axum::Json(serde_json::json!({"id": id, "status":"queued"})) }))
            .route("/api/v1/uploads/{id}/mistakes", get(|| async { axum::Json(serde_json::json!({"total":0,"mistakes":[]})) }))
            .route("/api/v1/uploads/{id}", get(|AxumPath(id): AxumPath<String>| async move {
                axum::Json(serde_json::json!({"id": id,"status":"done","hands":1,"mistakes":0,"charged":1,"hands_left":9999}))
            }));
        let _mh = tokio::spawn(async move { let _ = axum::serve(mock_listener, mock_app).await; });

        let (addr, _srv) = spawn_test_server(None, cfg_path).await;
        assert_eq!(http_request(addr, "POST", "/api/databases", Some(&serde_json::json!({"path": db_dir.display().to_string(),"create_if_missing": true,"activate": true}))).await.status, 200);
        let mk = |id: u32, ts: &str| format!("PokerStars Hand #{id}: Tournament #77700001, $10+$1 USD Hold'em No Limit - Level I (50/100) - {ts} UTC
Table '77700001 1' 6-max Seat #1 is the button
Seat 1: VychHero (10000 in chips)
Seat 2: VychOpp (10000 in chips)
VychHero: posts small blind 50
VychOpp: posts big blind 100
*** HOLE CARDS ***
Dealt to VychHero [As Kd]
VychHero: raises 150 to 250
VychOpp: folds
Uncalled bet (150) returned to VychHero
VychHero collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
");
        for (id, ts) in [(88700001u32, "2026/12/01 10:00:00"), (88700002, "2026/12/02 10:00:00"), (88700003, "2026/12/03 10:00:00")] {
            let p = tmp.0.join(format!("h{id}.txt"));
            std::fs::write(&p, mk(id, ts)).unwrap();
            let imp = http_request(addr, "POST", "/api/import", Some(&serde_json::json!({"path": p.display().to_string(),"store_raw_text": false,"threads": 1}))).await;
            assert_eq!(imp.status, 200);
        }
        let hero_pid = http_request(addr, "GET", "/api/players?q=vychhero", None).await.json()["players"][0]["player_id"].as_u64().unwrap();
        let subj = serde_json::json!({"kind":"player","player_id": hero_pid});
        let conn = http_request(addr, "POST", "/api/bulochka/connect", Some(&serde_json::json!({"api_key":"vyk_probe_token_0000004242","base_url": mock_base}))).await;
        assert_eq!(conn.status, 200);
        // One manual sync writes the global cabinet state (covers 12-01 only).
        let sc = http_request(addr, "POST", "/api/bulochka/vychitka/sync-cabinet", Some(&serde_json::json!({}))).await;
        assert_eq!(sc.status, 200);

        // The cabinet now also covers 2026-12-02 (e.g. a web upload after the last sync).
        *cab_json.lock().unwrap() = serde_json::json!({
            "role": "street", "target": "vychhero", "label": "vychhero",
            "school_auto_upload": true, "total_hands": 2, "last_day": "2026-12-02",
            "days": { "2026-12-01": 1, "2026-12-02": 1 }
        });
        let st = http_request(addr, "POST", "/api/bulochka/vychitka/start", Some(&serde_json::json!({"subject": subj}))).await;
        assert_eq!(st.status, 200);
        let exp_id = pd_model::compute_hand_dedup_key(pd_model::Room::PokerStars, "88700003").to_string();
        assert_eq!(*puts.lock().unwrap(), vec![vec![exp_id]]);
        assert_eq!(st.json()["hands_sent_total"], 1);
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn bulochka_v5040_upgrade_populates_empty_global_cabinet_despite_legacy_pddb_month_versions() {
        let hand_hero_raw = "\
PokerStars Hand #9300002001: Tournament #888201, $20+$2 USD Hold'em No Limit - Level IV (50/100) - 2026/11/28 16:00:00 UTC [2026/11/28 16:00:00 UTC]
Table '888201 1' 6-max Seat #1 is the button
Seat 1: Hero888 (5000 in chips)
Seat 2: Opp1 (5000 in chips)
Seat 3: Opp2 (5000 in chips)
Opp1: posts small blind 50
Opp2: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero888 [Ah Kd]
Hero888: raises 100 to 200
Opp1: folds
Opp2: calls 100
*** FLOP *** [As 7d 2c]
Opp2: checks
Hero888: checks
*** TURN *** [As 7d 2c] [9h]
Opp2: checks
Hero888: checks
*** RIVER *** [As 7d 2c 9h] [3s]
Opp2: checks
Hero888: checks
*** SHOW DOWN ***
Opp2: shows [Qh Jc] (high card Ace)
Hero888: shows [Ah Kd] (a pair of Aces)
Hero888 collected 450 from pot
*** SUMMARY ***
Total pot 450 | Rake 0
Board [As 7d 2c 9h 3s]
Seat 1: Hero888 (button) showed [Ah Kd] and won (450)
Seat 2: Opp1 (small blind) folded before Flop
Seat 3: Opp2 (big blind) showed [Qh Jc] and lost
";

        let hand_alt_raw = "\
PokerStars Hand #9300002002: Tournament #888202, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/11/27 11:00:00 UTC [2026/11/27 11:00:00 UTC]
Table '888202 1' 6-max Seat #1 is the button
Seat 1: HeroAlt (5000 in chips)
Seat 2: OppA (5000 in chips)
Seat 3: OppB (5000 in chips)
OppA: posts small blind 25
OppB: posts big blind 50
*** HOLE CARDS ***
Dealt to HeroAlt [Qc Qd]
HeroAlt: raises 50 to 100
OppA: folds
OppB: calls 50
*** FLOP *** [Ks 8d 2c]
OppB: checks
HeroAlt: checks
*** TURN *** [Ks 8d 2c] [4h]
OppB: checks
HeroAlt: checks
*** RIVER *** [Ks 8d 2c 4h] [9s]
OppB: checks
HeroAlt: checks
*** SHOW DOWN ***
OppB: shows [Kc Jc] (a pair of Kings)
HeroAlt: shows [Qc Qd] (a pair of Queens)
OppB collected 225 from pot
*** SUMMARY ***
Total pot 225 | Rake 0
Board [Ks 8d 2c 4h 9s]
Seat 1: HeroAlt (button) showed [Qc Qd] and lost
Seat 2: OppA (small blind) folded before Flop
Seat 3: OppB (big blind) showed [Kc Jc] and won (225)
";

        let raw1 = hand_hero_raw.to_string();
        let raw2 = hand_alt_raw.to_string();
        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_base = format!("http://{mock_addr}");

        let mock_app = Router::new()
            .route(
                "/api/v1/me",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "auth_kind": "api_key",
                        "key_last4": "cdef",
                        "hands_left": 50000,
                        "hands_held": 0,
                        "credits_balance": 15,
                        "credits_held": 0,
                        "plan": { "kind": "pro", "name": "Pro", "expires_at": "2026-12-31T00:00:00Z", "renews": true },
                        "coach_mode": false
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "role": "street",
                        "target": "hero888",
                        "label": "Hero888",
                        "school_auto_upload": false,
                        "total_hands": 75595,
                        "first_day": "2026-11-27",
                        "last_day": "2026-11-28",
                        "last_hand_at": 1795881600000i64,
                        "days": { "2026-11-27": 400, "2026-11-28": 500 },
                        "months": [
                            { "month": "2026-11", "count_10": 1, "count_20": 2, "version_10": "v1", "version_20": "v1" }
                        ]
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet/mistakes",
                get(move || {
                    let r1 = raw1.clone();
                    let r2 = raw2.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "ok": true,
                            "month": "2026-11",
                            "threshold": "20",
                            "total": 2,
                            "offset": 0,
                            "returned": 2,
                            "has_more": false,
                            "next_offset": serde_json::Value::Null,
                            "size_lo": [0.0, 0.308, 0.444, 0.767, 1.104],
                            "size_hi": [0.308, 0.444, 0.767, 1.104, 9.99],
                            "mistakes": [
                                {
                                    "hand_id": "9300002001",
                                    "room": "PokerStars",
                                    "nick": "Hero888",
                                    "flag_key": "fk_upg_1",
                                    "done": false,
                                    "starred": false,
                                    "zone": "<10%",
                                    "hero_action": "check",
                                    "models_consensus": "raise",
                                    "hero_action_prob_avg": 0.04,
                                    "hero_dec_index": 1,
                                    "topic": "RvBB",
                                    "decision": "cbet_ip",
                                    "spot": { "street": "flop", "pot_bb": 4.5, "to_call_bb": 0.0 },
                                    "models": [
                                        { "model": "Glum", "fold": 0.0, "check": 0.04, "call": 0.0, "raise": 0.96, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.1, 0.8, 0.1, 0.0, 0.0] }
                                    ],
                                    "hand_history": r1
                                },
                                {
                                    "hand_id": "9300002002",
                                    "room": "PokerStars",
                                    "nick": "HeroAlt",
                                    "flag_key": "fk_upg_2",
                                    "done": false,
                                    "starred": false,
                                    "zone": "10-20%",
                                    "hero_action": "check",
                                    "models_consensus": "raise",
                                    "hero_action_prob_avg": 0.14,
                                    "hero_dec_index": 1,
                                    "topic": "RvBB",
                                    "decision": "cbet_ip",
                                    "spot": { "street": "flop", "pot_bb": 4.5, "to_call_bb": 0.0 },
                                    "models": [
                                        { "model": "Glum", "fold": 0.0, "check": 0.14, "call": 0.0, "raise": 0.86, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.1, 0.7, 0.1, 0.0, 0.0] }
                                    ],
                                    "hand_history": r2
                                }
                            ]
                        }))
                    }
                }),
            );

        let mock_handle = tokio::spawn(async move {
            axum::serve(mock_listener, mock_app).await.unwrap();
        });

        let tmp = TempDir::new("bulochka_v5040_upg");
        let legacy_db_path = tmp.0.join("legacy_v5040.pddb");
        {
            let db = pd_storage::Database::open_or_create(&legacy_db_path).unwrap();
            let now_ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            let legacy_cab = serde_json::json!({
                "role": "street",
                "target": "hero888",
                "label": "Hero888",
                "school_auto_upload": false,
                "total_hands": 75595,
                "first_day": "2026-11-27",
                "last_day": "2026-11-28",
                "last_hand_at_ms": 1795881600000i64,
                "days": { "2026-11-27": 400, "2026-11-28": 500 },
                "month_versions": { "2026-11": "1:v1|2:v1" },
                "synced_mistakes_total": 2,
                "last_synced_at": now_ts,
                "supports_cabinet_api": true,
                "key_last4": "cdef",
                "player_scope": serde_json::Value::Null,
                "matched_hero_pids": [],
                "matched_hero_nicks": ["HeroAlt", "Hero888"]
            });
            db.set_db_setting("bulochka_cabinet_state", &legacy_cab.to_string())
                .unwrap();
        }

        let cfg_path = tmp.0.join("global_config.sqlite");
        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;

        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": legacy_db_path.display().to_string(),
                    "create_if_missing": false,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/bulochka/connect",
                Some(&serde_json::json!({
                    "api_key": "vyk_global_test_key_0123456789abcdef",
                    "base_url": mock_base
                })),
            )
            .await
            .status,
            200
        );

        let cab_pre = http_request(addr, "GET", "/api/bulochka/vychitka/cabinet", None).await;
        assert_eq!(cab_pre.status, 200);
        let cab_pre_j = cab_pre.json();
        assert_eq!(cab_pre_j["cabinet"]["last_synced_at"], 0);
        assert_eq!(cab_pre_j["cabinet"]["synced_mistakes_total"], 0);

        let sync1 = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/sync-cabinet",
            Some(&serde_json::json!({ "force": false })),
        )
        .await;
        assert_eq!(sync1.status, 200);
        let s1j = sync1.json();
        assert_eq!(s1j["ok"], true);
        assert_eq!(s1j["months_synced"], 1);
        assert_eq!(s1j["mistakes_fetched"], 2);
        assert_eq!(s1j["cabinet"]["synced_mistakes_total"], 2);

        let list1 = http_request(
            addr,
            "GET",
            "/api/bulochka/vychitka/mistakes?scope=cabinet&zone=20",
            None,
        )
        .await;
        assert_eq!(list1.status, 200);
        assert_eq!(list1.json()["total"], 2);

        let sync2 = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/sync-cabinet",
            Some(&serde_json::json!({ "force": false })),
        )
        .await;
        assert_eq!(sync2.status, 200);
        let s2j = sync2.json();
        assert_eq!(s2j["ok"], true);
        assert_eq!(s2j["months_synced"], 0);
        assert_eq!(s2j["mistakes_fetched"], 0);
        assert_eq!(s2j["cabinet"]["synced_mistakes_total"], 2);

        let list2 = http_request(
            addr,
            "GET",
            "/api/bulochka/vychitka/mistakes?scope=cabinet&zone=20",
            None,
        )
        .await;
        assert_eq!(list2.status, 200);
        assert_eq!(list2.json()["total"], 2);

        mock_handle.abort();
        srv_handle.abort();
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn bulochka_global_study_sets_cross_db_no_db_and_legacy_migration() {
        let eval_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let eval_calls_srv = eval_calls.clone();
        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_base = format!("http://{mock_addr}");
        let mock_app = axum::Router::new()
            .route(
                "/api/v1/me",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "plan": { "kind": "pro" },
                        "hands_left": 5000,
                        "credits_balance": 20,
                        "coach_mode": false
                    }))
                }),
            )
            .route(
                "/api/v1/hands/evaluate",
                post(move || {
                    let cnt = eval_calls_srv.clone();
                    async move {
                        cnt.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        axum::Json(serde_json::json!({
                            "ok": true,
                            "hand_id": "9400001001",
                            "charged": 20,
                            "hands_left": 4980,
                            "decisions": []
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/ask",
                post(|| async {
                    axum::Json(serde_json::json!({
                        "id": "ask_study_global_1",
                        "thread": "thr_study_global_1",
                        "price_credits": 1,
                        "status": "running"
                    }))
                }),
            )
            .route(
                "/api/v1/ask/{id}",
                get(|axum::extract::Path(id): axum::extract::Path<String>| async move {
                    axum::Json(serde_json::json!({
                        "id": id,
                        "thread": "thr_study_global_1",
                        "status": "done",
                        "answer": "Global study ask answer",
                        "answered_by": "Gemini 4 Neon"
                    }))
                }),
            );
        let mock_handle = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        let tmp = TempDir::new("bulochka_global_study");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let db_a_path = tmp.0.join("legacy_a.pddb");
        let db_b_path = tmp.0.join("clean_b.pddb");

        let hh1 = "\
PokerStars Hand #9400001001: Tournament #888101, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/11/29 18:00:00 UTC [2026/11/29 18:00:00 UTC]
Table '888101 1' 6-max Seat #1 is the button
Seat 1: LegacyHero (5000 in chips)
Seat 2: VilA (5000 in chips)
Seat 3: VilB (5000 in chips)
VilA: posts small blind 25
VilB: posts big blind 50
*** HOLE CARDS ***
Dealt to LegacyHero [As Ks]
LegacyHero: raises 50 to 100
VilA: folds
VilB: calls 50
*** FLOP *** [Ac 7d 2h]
VilB: checks
LegacyHero: bets 100
VilB: folds
Uncalled bet (100) returned to LegacyHero
LegacyHero collected 225 from pot
*** SUMMARY ***
Total pot 225 | Rake 0
Board [Ac 7d 2h]";
        let hh2 = "\
PokerStars Hand #9400001002: Tournament #888102, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/11/30 18:00:00 UTC [2026/11/30 18:00:00 UTC]
Table '888102 1' 6-max Seat #1 is the button
Seat 1: OtherHero (5000 in chips)
Seat 2: VilA (5000 in chips)
Seat 3: VilB (5000 in chips)
VilA: posts small blind 25
VilB: posts big blind 50
*** HOLE CARDS ***
Dealt to OtherHero [Qh Qd]
OtherHero: raises 50 to 100
VilA: folds
VilB: folds
Uncalled bet (50) returned to OtherHero
OtherHero collected 125 from pot
*** SUMMARY ***
Total pot 125 | Rake 0";

        let eval1_payload = serde_json::json!({
            "hand_id": "9400001001",
            "source": "evaluate",
            "model_ver": 91,
            "size_lo": [0.0, 0.308, 0.444, 0.767, 1.104],
            "size_hi": [0.308, 0.444, 0.767, 1.104, 9.99],
            "decisions": [
                {
                    "street": "flop",
                    "pot_bb": 4.5,
                    "to_call_bb": 0.0,
                    "hero_action": "raise",
                    "models_consensus": "raise",
                    "zone": "<10%",
                    "hero_dec_index": 1,
                    "hero_action_prob_avg": 0.07,
                    "topic": "Flop CBet Legacy",
                    "models": [
                        { "model": "Glum", "fold": 0.1, "check": 0.83, "call": 0.0, "raise": 0.07, "allin": 0.0 }
                    ]
                }
            ]
        });
        let eval2_payload = serde_json::json!({
            "hand_id": "9400001002",
            "source": "evaluate",
            "model_ver": 91,
            "decisions": [
                {
                    "street": "preflop",
                    "pot_bb": 1.5,
                    "to_call_bb": 1.0,
                    "hero_action": "raise",
                    "models_consensus": "raise",
                    "zone": "ok",
                    "hero_dec_index": 0,
                    "hero_action_prob_avg": 0.92,
                    "topic": "RFI",
                    "models": [
                        { "model": "Glum", "fold": 0.04, "check": 0.0, "call": 0.04, "raise": 0.92, "allin": 0.0 }
                    ]
                }
            ]
        });

        let uid_a_in_b;
        let pid_a_in_b;
        {
            let mut db_a = pd_storage::Database::open_or_create(&db_a_path).unwrap();
            let (parsed_a, _) = crate::importer::process_hand_chunk(vec![hh1.into(), hh2.into()], true, 1);
            let recpt = db_a.ingest_hands("legacy_seed.txt", parsed_a, vec![]).unwrap();
            assert_eq!(recpt.hands_inserted, 2);
            let pid1 = db_a
                .resolve_player_id(pd_model::Room::PokerStars, "LegacyHero")
                .unwrap()
                .unwrap();
            let pid2 = db_a
                .resolve_player_id(pd_model::Room::PokerStars, "OtherHero")
                .unwrap()
                .unwrap();

            db_a.upsert_bulochka_hand_eval(&pd_storage::BulochkaHandEvalRecord {
                hand_uid: 1,
                hero_player_id: pid1,
                source: "evaluate".to_string(),
                worst_zone: "<10%".to_string(),
                primary_topic: "Flop CBet Legacy".to_string(),
                primary_street: "flop".to_string(),
                hero_dec_index: 1,
                min_hero_prob: 0.07,
                reviewed: false,
                starred: false,
                payload_json: eval1_payload.to_string(),
                updated_at: 1_796_000_100,
            })
            .unwrap();
            db_a.upsert_bulochka_hand_eval(&pd_storage::BulochkaHandEvalRecord {
                hand_uid: 2,
                hero_player_id: pid2,
                source: "evaluate".to_string(),
                worst_zone: "ok".to_string(),
                primary_topic: "RFI".to_string(),
                primary_street: "preflop".to_string(),
                hero_dec_index: 0,
                min_hero_prob: 0.92,
                reviewed: false,
                starred: false,
                payload_json: eval2_payload.to_string(),
                updated_at: 1_796_000_200,
            })
            .unwrap();
            db_a.upsert_bulochka_study_set(&pd_storage::BulochkaStudySetRecord {
                set_id: "study_legacy_1".to_string(),
                name: "Legacy Spot · Flop".to_string(),
                mode: "study_all".to_string(),
                subject_label: "LegacyHero (pokerstars)".to_string(),
                hero_player_id: pid1,
                alias_id: None,
                focus_street: "flop".to_string(),
                stat_id: "cbet_f".to_string(),
                remote_upload_id: String::new(),
                status: "done".to_string(),
                total_hands: 1,
                done_hands: 1,
                cached_hands: 1,
                failed_hands: 0,
                charged_hands: 0,
                error_text: String::new(),
                created_at: 1_796_000_100,
                updated_at: 1_796_000_100,
            })
            .unwrap();
            db_a.replace_bulochka_study_set_hands(
                "study_legacy_1",
                &[pd_storage::BulochkaStudySetHandRecord {
                    set_id: "study_legacy_1".to_string(),
                    ord: 0,
                    hand_uid: 1,
                    hero_player_id: pid1,
                    status: "done".to_string(),
                    error_text: String::new(),
                }],
            )
            .unwrap();
        }

        {
            let mut db_b = pd_storage::Database::open_or_create(&db_b_path).unwrap();
            let (parsed_b, _) = crate::importer::process_hand_chunk(vec![hh1.into()], true, 1);
            let recpt = db_b.ingest_hands("clean_b_seed.txt", parsed_b, vec![]).unwrap();
            assert_eq!(recpt.hands_inserted, 1);
            uid_a_in_b = recpt.first_hand_uid.unwrap();
            pid_a_in_b = db_b
                .resolve_player_id(pd_model::Room::PokerStars, "LegacyHero")
                .unwrap()
                .unwrap();
        }

        {
            let mut cfg = pd_storage::GlobalConfigStore::open_or_create(&cfg_path).unwrap();
            cfg.set_recent_dbs(&[
                db_a_path.display().to_string(),
                db_b_path.display().to_string(),
            ])
            .unwrap();
        }

        // Start server with NO active DB at all!
        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/bulochka/connect",
                Some(&serde_json::json!({
                    "api_key": "vyk_global_study_key_0123456789abcdef",
                    "base_url": mock_base
                })),
            )
            .await
            .status,
            200
        );

        // 1. No DB loaded -> `list_study_sets` auto-migrates inactive `legacy_a.pddb` & returns `"Legacy Spot · Flop"`!
        let ls = http_request(addr, "GET", "/api/bulochka/study-sets", None).await;
        assert_eq!(ls.status, 200);
        let sets_arr = ls.json()["sets"].as_array().unwrap().clone();
        assert_eq!(sets_arr.len(), 1);
        assert_eq!(sets_arr[0]["set_id"], "study_legacy_1");
        assert_eq!(sets_arr[0]["name"], "Legacy Spot · Flop");

        let detail = http_request(addr, "GET", "/api/bulochka/study-sets/study_legacy_1", None).await;
        assert_eq!(detail.status, 200);
        assert_eq!(detail.json()["summary"]["evaluated_hands"], 1);
        assert_eq!(detail.json()["summary"]["zone_lt10_hands"], 1);
        let first_item = &detail.json()["items"][0];
        assert_eq!(first_item["hero_name"], "LegacyHero");
        let eval_key = first_item["eval_key"].as_str().unwrap().to_string();

        // 2. Virtual `__single_evals__` returns ALL 2 migrated `/evaluate` hands across players/DBs with no DB open!
        let singles = http_request(addr, "GET", "/api/bulochka/study-sets/__single_evals__", None).await;
        assert_eq!(singles.status, 200);
        assert_eq!(singles.json()["items"].as_array().unwrap().len(), 2);

        // 3. Global `/study-hands/{eval_key}` opens replayer, state, mark, and ask with NO DB loaded!
        let sh = http_request(addr, "GET", &format!("/api/bulochka/study-hands/{eval_key}"), None).await;
        assert_eq!(sh.status, 200);
        assert!(sh.json()["steps"].as_array().unwrap().len() >= 5);
        assert!(sh.json()["seats"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["player_name"] == "LegacyHero" && s["is_target"] == true));

        let sh_st = http_request(addr, "GET", &format!("/api/bulochka/study-hands/{eval_key}/state"), None).await;
        assert_eq!(sh_st.status, 200);
        assert_eq!(sh_st.json()["eligibility"]["can_ask"], true);
        assert_eq!(sh_st.json()["eval"]["decisions"][0]["topic"], "Flop CBet Legacy");

        let mk = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/mark",
            Some(&serde_json::json!({
                "study_eval_key": eval_key,
                "reviewed": true,
                "starred": true
            })),
        )
        .await;
        assert_eq!(mk.status, 200);
        assert_eq!(mk.json()["updated"], true);

        let sh_st2 = http_request(addr, "GET", &format!("/api/bulochka/study-hands/{eval_key}/state"), None).await;
        assert_eq!(sh_st2.json()["eval_meta"]["reviewed"], true);
        assert_eq!(sh_st2.json()["eval_meta"]["starred"], true);

        let ask = http_request(
            addr,
            "POST",
            &format!("/api/bulochka/study-hands/{eval_key}/ask"),
            Some(&serde_json::json!({ "question": "Check river sizing?" })),
        )
        .await;
        assert_eq!(ask.status, 200);
        let ask_id = ask.json()["ask_id"].as_str().unwrap().to_string();
        assert_eq!(ask_id, "ask_study_global_1");
        let ask_poll = http_request(addr, "GET", &format!("/api/bulochka/ask/{ask_id}"), None).await;
        assert_eq!(ask_poll.status, 200);
        assert_eq!(ask_poll.json()["status"], "done");
        assert_eq!(ask_poll.json()["answer_md"], "Global study ask answer");

        // 4. Activate clean DB B (0 study sets / 0 evals) -> cross-DB eval lookup & zero double charge!
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_b_path.display().to_string(),
                    "create_if_missing": false,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );

        let b_hand_st = http_request(
            addr,
            "GET",
            &format!("/api/bulochka/hands/{uid_a_in_b}?target_player_id={pid_a_in_b}"),
            None,
        )
        .await;
        assert_eq!(b_hand_st.status, 200);
        assert_eq!(b_hand_st.json()["eval"]["decisions"][0]["topic"], "Flop CBet Legacy");

        let b_eval = http_request(
            addr,
            "POST",
            &format!("/api/bulochka/hands/{uid_a_in_b}/evaluate"),
            Some(&serde_json::json!({ "target_player_id": pid_a_in_b })),
        )
        .await;
        assert_eq!(b_eval.status, 200);
        assert_eq!(b_eval.json()["cached_locally"], true);
        assert_eq!(b_eval.json()["charged"], 0);
        assert_eq!(eval_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 5. Deleting migrated set must NOT resurrect!
        let del = http_request(addr, "DELETE", "/api/bulochka/study-sets/study_legacy_1", None).await;
        assert_eq!(del.status, 200);
        assert_eq!(del.json()["deleted"], true);
        let ls_after = http_request(addr, "GET", "/api/bulochka/study-sets", None).await;
        assert_eq!(ls_after.status, 200);
        assert!(ls_after.json()["sets"].as_array().unwrap().is_empty());

        mock_handle.abort();
        srv_handle.abort();
    }

    #[tokio::test]
    async fn stat_builder_preview_custom_crud_and_add_stat_to_popup_end_to_end() {
        let tmp = TempDir::new("sb_e2e");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let db_path = tmp.0.join("sb_test.pddb");
        let hh_file = tmp.0.join("sample_ps.txt");
        fs::write(&hh_file, SAMPLE_PS_HANDS).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;

        let create_db = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_path.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(create_db.status, 200);

        let imp = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({
                "path": hh_file.display().to_string(),
                "store_raw_text": true,
                "threads": 2
            })),
        )
        .await;
        assert_eq!(imp.status, 200);

        // 1. Live Preview with `->` arrows, multi-step preflop line on Flop stat, and exact `action_total`/`miss_total`
        let prev = http_request(
            addr,
            "POST",
            "/api/stats/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "all" },
                "mode": "plain",
                "plain": {
                    "id": "SB_PREVIEW_TEST",
                    "scope": "Flop",
                    "pot_types": ["Srp"],
                    "players_mode": "hu",
                    "line_dsl": "pre:H.r -> pre:O1.c",
                    "line_anchor": "Suffix",
                    "action_kinds": ["bet"]
                }
            })),
        )
        .await;
        assert_eq!(
            prev.status,
            200,
            "preview failed: {}",
            String::from_utf8_lossy(&prev.body)
        );
        let pj = prev.json();
        let st_actions = pj["stat"]["actions"].as_u64().unwrap();
        let st_opps = pj["stat"]["opps"].as_u64().unwrap();
        let act_tot = pj["action_total"].as_u64().unwrap();
        let miss_tot = pj["miss_total"].as_u64().unwrap();
        assert_eq!(act_tot, st_actions);
        assert_eq!(act_tot + miss_tot, st_opps);
        assert!(st_opps > 0, "expected real flop opps in sample hands, got {pj}");

        // Preview also accepts board_textures + hand_classes without error
        let prev_rich = http_request(
            addr,
            "POST",
            "/api/stats/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "all" },
                "mode": "plain",
                "plain": {
                    "scope": "Flop",
                    "game_format": "cash",
                    "board_textures": ["rainbow"],
                    "hand_classes": ["top_pair", "overpair", "flush_draw"],
                    "action_kinds": ["bet"]
                }
            })),
        )
        .await;
        assert_eq!(prev_rich.status, 200);

        // 2. Save custom plain stat + dependent custom expression stat
        let save_plain = http_request(
            addr,
            "POST",
            "/api/stats/custom",
            Some(&serde_json::json!({
                "stat_id": "CUSTOM_SB_CBET",
                "name": "Custom Flop CBet",
                "group": "Flop",
                "kind": "plain",
                "plain": {
                    "scope": "Flop",
                    "is_pfa": true,
                    "line_dsl": "pre:H.r -> pre:O1.c",
                    "line_anchor": "Suffix",
                    "action_kinds": ["bet"]
                }
            })),
        )
        .await;
        assert_eq!(save_plain.status, 200);
        assert_eq!(save_plain.json()["stat_id"], "CUSTOM_SB_CBET");

        let save_expr = http_request(
            addr,
            "POST",
            "/api/stats/custom",
            Some(&serde_json::json!({
                "stat_id": "CUSTOM_SB_EXPR",
                "name": "Custom CBet Complement",
                "group": "Custom",
                "kind": "expression",
                "expression": { "formula": "100 - Value(CUSTOM_SB_CBET)" }
            })),
        )
        .await;
        assert_eq!(save_expr.status, 200);

        // 3. Add to new default popup `"Мои статы"` (`popup_id: null`), verify idempotency
        let add1 = http_request(
            addr,
            "POST",
            "/api/popups/add-stat",
            Some(&serde_json::json!({
                "stat_id": "CUSTOM_SB_CBET",
                "label": "My CBet Label"
            })),
        )
        .await;
        assert_eq!(
            add1.status,
            200,
            "add-stat 1 failed: {}",
            String::from_utf8_lossy(&add1.body)
        );
        let a1j = add1.json();
        let my_pop_id = a1j["popup_id"].as_i64().unwrap();
        assert_eq!(a1j["popup_name"], "Мои статы");
        assert_eq!(a1j["already_present"], false);

        let add_dup = http_request(
            addr,
            "POST",
            "/api/popups/add-stat",
            Some(&serde_json::json!({
                "popup_id": my_pop_id,
                "page_id": a1j["page_id"],
                "stat_id": "CUSTOM_SB_CBET",
                "label": "My CBet Updated"
            })),
        )
        .await;
        assert_eq!(add_dup.status, 200);
        assert_eq!(add_dup.json()["already_present"], true);

        // Also add CUSTOM_SB_EXPR onto the same page
        let add_expr = http_request(
            addr,
            "POST",
            "/api/popups/add-stat",
            Some(&serde_json::json!({
                "popup_id": my_pop_id,
                "page_id": a1j["page_id"],
                "stat_id": "CUSTOM_SB_EXPR"
            })),
        )
        .await;
        assert_eq!(add_expr.status, 200);
        assert_eq!(add_expr.json()["already_present"], false);

        // 4. Evaluate `"Мои статы"` popup and inspect custom stat cell
        let eval_pop = http_request(
            addr,
            "POST",
            &format!("/api/popups/{my_pop_id}/evaluate"),
            Some(&serde_json::json!({
                "subject": { "kind": "all" }
            })),
        )
        .await;
        assert_eq!(eval_pop.status, 200);
        let cells = eval_pop.json()["cells"].as_object().unwrap().clone();
        assert!(
            cells.values().any(|c| c["stat_id"] == "CUSTOM_SB_CBET" && c["no_data"] == false),
            "CUSTOM_SB_CBET cell must compute real value: {cells:?}"
        );
        assert!(
            cells.values().any(|c| c["stat_id"] == "CUSTOM_SB_EXPR" && c["no_data"] == false),
            "CUSTOM_SB_EXPR cell must compute real value: {cells:?}"
        );

        let insp = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "CUSTOM_SB_CBET",
                "subject": { "kind": "all" },
                "hand_set": "action"
            })),
        )
        .await;
        assert_eq!(insp.status, 200);
        assert!(insp.json()["stat"]["opps"].as_u64().unwrap() > 0);

        // 5. Append `"My Custom Tab"` onto an existing popup while preserving its existing page(s)
        let starter_res = http_request(addr, "POST", "/api/popups/starter", None).await;
        assert_eq!(starter_res.status, 200);
        let starter_id = starter_res.json()["popup_id"].as_i64().unwrap();
        let orig_pages = starter_res.json()["page_count"].as_u64().unwrap();

        let add_tab = http_request(
            addr,
            "POST",
            "/api/popups/add-stat",
            Some(&serde_json::json!({
                "popup_id": starter_id,
                "new_page_title": "My Custom Tab",
                "stat_id": "CUSTOM_SB_CBET"
            })),
        )
        .await;
        assert_eq!(add_tab.status, 200);
        assert_eq!(add_tab.json()["popup_id"], starter_id);
        assert_eq!(add_tab.json()["page_title"], "My Custom Tab");

        let detail_after = http_request(addr, "GET", &format!("/api/popups/{starter_id}"), None).await;
        assert_eq!(detail_after.status, 200);
        assert_eq!(
            detail_after.json()["pages"].as_array().unwrap().len() as u64,
            orig_pages + 1,
            "existing starter pages must be preserved when adding custom tab"
        );

        srv_handle.abort();
    }

    #[tokio::test]
    async fn external_config_sqlite_writes_auto_sync_into_running_server_caches() {
        let tmp = TempDir::new("ext_cfg_sync");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let db_path = tmp.0.join("sync_test.pddb");
        let hh_file = tmp.0.join("sample_ps.txt");
        fs::write(&hh_file, SAMPLE_PS_HANDS).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path.clone()).await;

        let create_db = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_path.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(create_db.status, 200);

        let imp = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({
                "path": hh_file.display().to_string(),
                "store_raw_text": true,
                "threads": 2
            })),
        )
        .await;
        assert_eq!(imp.status, 200);

        // Warm caches (`list_popups`, `list_custom_stats`, `evaluate_popup`, `inspect_stat`)
        let pop_res = http_request(
            addr,
            "POST",
            "/api/popups/add-stat",
            Some(&serde_json::json!({
                "new_popup_name": "Sync Target",
                "new_page_title": "Main",
                "stat_id": "VPIP"
            })),
        )
        .await;
        assert_eq!(pop_res.status, 200);
        let pop_id = pop_res.json()["popup_id"].as_i64().unwrap();

        assert_eq!(http_request(addr, "GET", "/api/popups", None).await.status, 200);
        assert_eq!(http_request(addr, "GET", "/api/stats/custom", None).await.status, 200);
        let eval1 = http_request(
            addr,
            "POST",
            &format!("/api/popups/{pop_id}/evaluate"),
            Some(&serde_json::json!({ "subject": { "kind": "all" } })),
        )
        .await;
        assert_eq!(eval1.status, 200);

        // External process (e.g. offline `pokerdesk.dll`) mutates `config.sqlite` directly!
        {
            let mut ext_cfg = pd_storage::GlobalConfigStore::open_or_create(&cfg_path).unwrap();
            let spec_json = serde_json::json!({
                "kind": "plain",
                "plain": {
                    "scope": "Flop",
                    "pot_types": ["Srp"],
                    "players_mode": "hu",
                    "line_dsl": "pre:H.r -> pre:O1.c",
                    "line_anchor": "Suffix",
                    "action_kinds": ["bet"]
                }
            })
            .to_string();
            ext_cfg
                .upsert_custom_stat("EXT_OFFLINE_CBET", "External Offline CBet", "Custom", &spec_json)
                .unwrap();

            let mut reg = pd_stats::default_registry();
            pd_stats::compile_custom_stats_two_pass(&mut reg, &[("EXT_OFFLINE_CBET", &spec_json)]);

            let rec = ext_cfg.get_popup(pop_id).unwrap().unwrap();
            let mut pop: pd_h2n::ImportedPopup = serde_json::from_str(&rec.layout_json).unwrap();
            pd_h2n::apply_stat_to_popup(
                &mut pop,
                false,
                None,
                Some("Main"),
                "EXT_OFFLINE_CBET",
                "External CBet",
                None,
                &reg,
            )
            .unwrap();
            let new_layout = serde_json::to_string(&pop).unwrap();
            ext_cfg
                .update_popup_by_id(pop_id, &pop.name, &rec.source, &new_layout, &rec.theme_json)
                .unwrap();

            let mut pop2 = pd_h2n::new_empty_custom_popup("Offline Created Popup");
            pd_h2n::apply_stat_to_popup(
                &mut pop2,
                true,
                None,
                Some("Page 1"),
                "EXT_OFFLINE_CBET",
                "External CBet",
                None,
                &reg,
            )
            .unwrap();
            ext_cfg
                .create_popup("Offline Created Popup", "custom", &serde_json::to_string(&pop2).unwrap(), "{}")
                .unwrap();
        }

        // Running server immediately sees external edits with ZERO restart:
        let custom_list = http_request(addr, "GET", "/api/stats/custom", None).await;
        assert_eq!(custom_list.status, 200);
        assert!(
            custom_list.json()["stats"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["stat_id"] == "EXT_OFFLINE_CBET"),
            "external custom stat must appear immediately via GET /api/stats/custom"
        );

        let popups_list = http_request(addr, "GET", "/api/popups", None).await;
        assert_eq!(popups_list.status, 200);
        assert!(
            popups_list.json()["popups"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["name"] == "Offline Created Popup"),
            "external popup must appear immediately via GET /api/popups"
        );

        let eval2 = http_request(
            addr,
            "POST",
            &format!("/api/popups/{pop_id}/evaluate"),
            Some(&serde_json::json!({ "subject": { "kind": "all" } })),
        )
        .await;
        assert_eq!(eval2.status, 200);
        let cells2 = eval2.json()["cells"].as_object().unwrap().clone();
        assert!(
            cells2
                .values()
                .any(|c| c["stat_id"] == "EXT_OFFLINE_CBET" && c["no_data"] == false),
            "warmed popup_eval_cache must invalidate on external SQLite write: {cells2:?}"
        );

        let insp = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "EXT_OFFLINE_CBET",
                "subject": { "kind": "all" },
                "hand_set": "action"
            })),
        )
        .await;
        assert_eq!(insp.status, 200);
        assert!(insp.json()["stat"]["opps"].as_u64().unwrap() > 0);

        srv_handle.abort();
    }

    #[tokio::test]
    async fn wave3a_evaluate_popup_no_hands_injection_and_exact_totals() {
        let tmp = TempDir::new("w3a_pop_no_hands");
        let cfg_path = tmp.0.join("config.sqlite");
        let db_path = tmp.0.join("w3a.pddb");
        let hh_file = tmp.0.join("sample.txt");
        fs::write(&hh_file, SAMPLE_PS_HANDS).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path.clone()).await;

        let create_db = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_path.display().to_string(),
                "create_if_missing": true
            })),
        )
        .await;
        assert_eq!(create_db.status, 200);

        let imp = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({
                "path": hh_file.display().to_string(),
                "store_raw_text": true,
                "threads": 2
            })),
        )
        .await;
        assert_eq!(imp.status, 200);
        assert_eq!(imp.json()["hands_inserted"], 3);

        // Create a popup containing ONLY a postflop stat (CBET_FLOP) — no HandsCounter!
        let add_pop = http_request(
            addr,
            "POST",
            "/api/popups/add-stat",
            Some(&serde_json::json!({
                "new_popup_name": "PostflopOnly",
                "new_page_title": "FlopTab",
                "stat_id": "CBET_FLOP"
            })),
        )
        .await;
        assert_eq!(add_pop.status, 200);
        let popup_id = add_pop.json()["popup_id"].as_i64().unwrap();

        // Direct invariant check: collect_popup_stat_ids must NOT inject "HANDS".
        let check_state =
            AppState::new_with_config_path(ServerConfig::default(), cfg_path.clone()).unwrap();
        let cached = check_state.load_cached_popup(popup_id).unwrap();
        let collected = crate::handlers_popups::collect_popup_stat_ids(&cached, None);
        assert!(
            !collected.iter().any(|s| s.eq_ignore_ascii_case("HANDS")),
            "collect_popup_stat_ids must not inject HANDS unconditionally: {collected:?}"
        );
        assert_eq!(collected, vec!["CBET_FLOP".to_string()]);

        let pl = http_request(addr, "GET", "/api/players?q=Hero", None).await;
        let hero_id = pl.json()["players"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "Hero")
            .unwrap()["player_id"]
            .as_u64()
            .unwrap();

        // Unfiltered evaluate: exact O(1) total_hands == 3 + exact CBET_FLOP cell (1/2 = 50%).
        let ev_unfiltered = http_request(
            addr,
            "POST",
            &format!("/api/popups/{popup_id}/evaluate"),
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_id }
            })),
        )
        .await;
        assert_eq!(ev_unfiltered.status, 200);
        let ev_u_j = ev_unfiltered.json();
        assert_eq!(ev_u_j["total_hands"], 3);
        let cells_u = ev_u_j["cells"].as_object().unwrap();
        assert!(
            cells_u
                .values()
                .any(|c| c["stat_id"] == "CBET_FLOP" && c["actions"] == 1 && c["opps"] == 2),
            "expected CBET_FLOP 1/2 in unfiltered cells: {cells_u:?}"
        );

        // Filtered evaluate (high stakes): falls back to HANDS for exact filtered total_hands == 0.
        let ev_filtered_zero = http_request(
            addr,
            "POST",
            &format!("/api/popups/{popup_id}/evaluate"),
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_id },
                "filter": { "min_bb": 5.0 }
            })),
        )
        .await;
        assert_eq!(ev_filtered_zero.status, 200);
        assert_eq!(ev_filtered_zero.json()["total_hands"], 0);

        // Filtered evaluate (Hero on BTN): exact filtered total_hands == 3.
        let ev_filtered_btn = http_request(
            addr,
            "POST",
            &format!("/api/popups/{popup_id}/evaluate"),
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_id },
                "filter": { "positions": ["BTN"] }
            })),
        )
        .await;
        assert_eq!(ev_filtered_btn.status, 200);
        assert_eq!(ev_filtered_btn.json()["total_hands"], 3);

        srv_handle.abort();
    }

    #[test]
    fn wave3a_cache_epoch_and_delete_vs_opening_conflict() {
        let tmp = TempDir::new("w3a_epoch_del");
        let cfg_path = tmp.0.join("config.sqlite");
        let db1 = tmp.0.join("active.pddb");
        let db2 = tmp.0.join("victim.pddb");

        let state = AppState::new_with_config_path(ServerConfig::default(), cfg_path.clone()).unwrap();
        state.open_or_create_db(&db1, true, true).unwrap();
        state.open_or_create_db(&db2, true, false).unwrap();

        let e0 = state.cache_epoch.load(Ordering::Acquire);
        state.invalidate_popup_caches();
        let e1 = state.cache_epoch.load(Ordering::Acquire);
        assert!(e1 > e0, "invalidate_popup_caches must bump cache_epoch");

        // External config write invalidates caches and advances `cache_epoch` via `sync_external_config_changes()`.
        {
            let mut ext_cfg = pd_storage::GlobalConfigStore::open_or_create(&cfg_path).unwrap();
            let pop = make_synthetic_popup("ExternalEpochTest");
            ext_cfg
                .create_popup("ExternalEpochTest", "custom", &serde_json::to_string(&pop).unwrap(), "{}")
                .unwrap();
        }
        state.sync_external_config_changes();
        let e2 = state.cache_epoch.load(Ordering::Acquire);
        assert!(e2 > e1, "sync_external_config_changes must bump cache_epoch on external write");

        // Deleting a DB whose normalized path is currently in `opening_db_paths` must fail with 409 Conflict.
        let norm_db2 = AppState::normalize_db_path(&db2);
        {
            let mut opening = state.opening_db_paths.lock().unwrap();
            opening.insert(norm_db2.clone());
        }
        let err = state.delete_database(&db2).unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::CONFLICT);
        assert!(db2.join("manifest.json").is_file(), "victim.pddb must remain intact after 409");

        {
            let mut opening = state.opening_db_paths.lock().unwrap();
            opening.remove(&norm_db2);
        }
        let _freed = state.delete_database(&db2).unwrap();
        assert!(!db2.exists(), "victim.pddb should be deleted once opening finishes");
    }

    #[tokio::test]
    async fn wave3a_stats_by_player_summary_fast_path_matches_stat_engine() {
        let tmp = TempDir::new("w3a_by_player_fp");
        let cfg_path = tmp.0.join("config.sqlite");
        let db_path = tmp.0.join("by_player.pddb");
        let hh_file = tmp.0.join("sample.txt");
        fs::write(&hh_file, SAMPLE_PS_HANDS).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({ "path": db_path.display().to_string(), "create_if_missing": true })),
            )
            .await
            .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": hh_file.display().to_string(), "threads": 2 })),
            )
            .await
            .status,
            200
        );

        let fast_res = http_request(
            addr,
            "POST",
            "/api/stats/by-player",
            Some(&serde_json::json!({
                "stat_ids": ["HANDS", "BB_PER_100", "EV_BB_PER_100"]
            })),
        )
        .await;
        assert_eq!(fast_res.status, 200);
        let fast_j = fast_res.json();

        // Adding VPIP bypasses summary fast-path and computes via `StatEngine::compute_per_player_cancellable`.
        let full_res = http_request(
            addr,
            "POST",
            "/api/stats/by-player",
            Some(&serde_json::json!({
                "stat_ids": ["HANDS", "BB_PER_100", "EV_BB_PER_100", "VPIP"]
            })),
        )
        .await;
        assert_eq!(full_res.status, 200);
        let full_j = full_res.json();

        let fp_rows = fast_j["players"].as_array().unwrap();
        let ex_rows = full_j["players"].as_array().unwrap();
        assert_eq!(fp_rows.len(), ex_rows.len());
        assert_eq!(fp_rows.len(), 3);

        for (fp, ex) in fp_rows.iter().zip(ex_rows.iter()) {
            assert_eq!(fp["player_id"], ex["player_id"]);
            assert_eq!(fp["hands"], ex["hands"]);
            for key in ["HANDS", "BB_PER_100", "EV_BB_PER_100"] {
                let fc = &fp["stats"][key];
                let ec = &ex["stats"][key];
                assert_eq!(fc["actions"], ec["actions"], "actions mismatch on {key}");
                assert_eq!(fc["opps"], ec["opps"], "opps mismatch on {key}");
                assert!(
                    (fc["value"].as_f64().unwrap() - ec["value"].as_f64().unwrap()).abs() < 1e-9,
                    "value mismatch on {key}: {fc:?} vs {ec:?}"
                );
                assert!(
                    (fc["net_bb_total"].as_f64().unwrap() - ec["net_bb_total"].as_f64().unwrap()).abs() < 1e-9,
                    "net_bb_total mismatch on {key}"
                );
                assert!(
                    (fc["ev_from_node_bb_total"].as_f64().unwrap()
                        - ec["ev_from_node_bb_total"].as_f64().unwrap())
                    .abs()
                        < 1e-9,
                    "ev_from_node_bb_total mismatch on {key}"
                );
            }
        }

        srv_handle.abort();
    }

    #[tokio::test]
    async fn wave3a_python_script_timeout_kills_child_cleanly() {
        let py_ok = crate::handlers_research::launch_python(|executable| {
            std::process::Command::new(executable)
                .arg("--version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
        })
        .is_ok_and(|s| s.success());
        if !py_ok {
            eprintln!("SKIP: python executable not found on PATH");
            return;
        }

        let tmp = TempDir::new("w3a_py_timeout");
        let cfg_path = tmp.0.join("config.sqlite");
        let db_path = tmp.0.join("py_to.pddb");
        let py_file = tmp.0.join("sleep_long.py");
        fs::write(&py_file, "import time\ntime.sleep(30)\nprint('SHOULD_NOT_FINISH')\n").unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({ "path": db_path.display().to_string(), "create_if_missing": true })),
            )
            .await
            .status,
            200
        );

        let t0 = std::time::Instant::now();
        let res = http_request(
            addr,
            "POST",
            "/api/research/run-script",
            Some(&serde_json::json!({
                "script_path": py_file.display().to_string(),
                "timeout_secs": 1
            })),
        )
        .await;
        let elapsed = t0.elapsed();
        assert_eq!(res.status, 400);
        let msg = res.json()["error"]["message"].as_str().unwrap_or("").to_string();
        assert!(msg.contains("timed out after 1 seconds"), "unexpected timeout message: {msg}");
        assert!(
            elapsed < Duration::from_secs(5),
            "python timeout took too long ({elapsed:?}), child was not killed cleanly"
        );

        srv_handle.abort();
    }

    #[tokio::test]
    async fn auditor_popup_eval_gen_isolation_cache_hit_and_config_sync() {
        let tmp = TempDir::new("auditor_gen_sync");
        let cfg_path = tmp.0.join("config.sqlite");
        let db_path = tmp.0.join("auditor_gen.pddb");
        let hh_file = tmp.0.join("sample.txt");
        fs::write(&hh_file, SAMPLE_PS_HANDS).unwrap();

        let state = AppState::new_with_config_path(
            ServerConfig {
                host: "127.0.0.1".into(),
                port: 0,
                initial_db: None,
                ui_dist_dir: None,
                ..Default::default()
            },
            cfg_path.clone(),
        )
        .unwrap();
        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({ "path": db_path.display().to_string(), "create_if_missing": true })),
            )
            .await
            .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": hh_file.display().to_string(), "threads": 2 })),
            )
            .await
            .status,
            200
        );

        let add_pop = http_request(
            addr,
            "POST",
            "/api/popups/add-stat",
            Some(&serde_json::json!({
                "new_popup_name": "AuditorGenPopup",
                "new_page_title": "Main",
                "stat_id": "VPIP"
            })),
        )
        .await;
        assert_eq!(add_pop.status, 200);
        let p1 = add_pop.json()["popup_id"].as_i64().unwrap();

        let db_scope_key = crate::dto::strip_windows_unc_prefix_str(
            &AppState::normalize_db_path(&db_path).display().to_string(),
        );
        let eval_all = http_request(
            addr,
            "POST",
            &format!("/api/popups/{p1}/evaluate"),
            Some(&serde_json::json!({ "subject": { "kind": "all" }, "client_scope": "win-1" })),
        )
        .await;
        assert_eq!(eval_all.status, 200);

        let (c1, t1) = state.next_popup_eval_gen_scoped(&db_scope_key, p1, "win-1");
        let (c2, t2) = state.next_popup_eval_gen_scoped(&db_scope_key, p1 + 999, "win-1");
        assert_eq!(
            c1.load(Ordering::Relaxed),
            t1,
            "next_popup_eval_gen_scoped on another popup must not advance p1"
        );

        let eval_hit = http_request(
            addr,
            "POST",
            &format!("/api/popups/{p1}/evaluate"),
            Some(&serde_json::json!({ "subject": { "kind": "all" }, "client_scope": "win-1" })),
        )
        .await;
        assert_eq!(eval_hit.status, 200);
        assert_eq!(
            c1.load(Ordering::Relaxed),
            t1,
            "cache-hit evaluation must not bump popup_eval_gens[p1]"
        );

        let eval_miss = http_request(
            addr,
            "POST",
            &format!("/api/popups/{p1}/evaluate"),
            Some(&serde_json::json!({
                "subject": { "kind": "room", "rooms": ["pokerstars"] },
                "client_scope": "win-1"
            })),
        )
        .await;
        assert_eq!(eval_miss.status, 200);
        assert_eq!(
            c1.load(Ordering::Relaxed),
            t1 + 1,
            "cache-miss evaluation must advance popup_eval_gens[p1] for matching client_scope"
        );
        assert_eq!(
            c2.load(Ordering::Relaxed),
            t2,
            "cache-miss on p1 must not touch popup_eval_gens[p2]"
        );

        {
            let mut ext_cfg = pd_storage::GlobalConfigStore::open_or_create(&cfg_path).unwrap();
            let pop = make_synthetic_popup("AuditorExternalSyncPopup");
            ext_cfg
                .create_popup(
                    "AuditorExternalSyncPopup",
                    "custom",
                    &serde_json::to_string(&pop).unwrap(),
                    "{}",
                )
                .unwrap();
        }
        let e_before = state.cache_epoch.load(Ordering::Acquire);
        state.sync_external_config_changes();
        let e_after = state.cache_epoch.load(Ordering::Acquire);
        assert!(
            e_after > e_before,
            "sync_external_config_changes must invalidate cache_epoch after external write"
        );
        state.sync_external_config_changes();
        assert_eq!(
            state.cache_epoch.load(Ordering::Acquire),
            e_after,
            "redundant sync_external_config_changes must be a no-op"
        );

        srv_handle.abort();
    }

    #[tokio::test]
    async fn popup_editor_raw_slim_update_preserves_h2n_defs_and_duplicate_works() {
        let tmp = TempDir::new("popup_editor_raw");
        let cfg_path = tmp.0.join("config.sqlite");
        let db_path = tmp.0.join("editor_raw.pddb");
        let hh_file = tmp.0.join("sample.txt");
        fs::write(&hh_file, SAMPLE_PS_HANDS).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({ "path": db_path.display().to_string(), "create_if_missing": true })),
            )
            .await
            .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": hh_file.display().to_string(), "threads": 2 })),
            )
            .await
            .status,
            200
        );

        let mut popup = make_synthetic_popup("Editor Raw Popup");
        popup.tabs_placement = pd_h2n::PopupTabsPlacement::TopLeft;
        popup.pages[0].cols = 4;
        popup.pages[0].cells.push(ImportedCell {
            panel_idx: 0,
            row: 1,
            col: 2,
            row_span: 1,
            col_span: 2,
            label: Some("VPIP bb/100".to_string()),
            content: ImportedCellKind::BoundStat {
                stat_key: "VPIP".to_string(),
                display: None,
                display_metric: Some("bb_per_100".to_string()),
                ev_street: None,
                omit_unit: true,
            },
            style: ResolvedCellStyle {
                color_ranges: vec![pd_h2n::ResolvedColorBand {
                    from: Some(-10_000.0),
                    to: Some(10_000.0),
                    fg: "#58b878".to_string(),
                }],
                min_sample: Some(1),
                ..ResolvedCellStyle::default()
            },
            color_ranges_dependency_id: None,
            assigned_popup_id: None,
            display_options: None,
        });
        popup.pages.push(ImportedPage {
            id: "page_2".to_string(),
            title: "Postflop".to_string(),
            path: "Postflop".to_string(),
            tab_id: 2,
            rows: 2,
            cols: 2,
            cells: vec![],
            ..ImportedPage::default()
        });
        popup.filters.insert(
            777,
            pd_h2n::FilterEntity {
                header: pd_h2n::MultiEntityHeader {
                    id: 777,
                    name: "EmbeddedFilter777".to_string(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        popup.expressions.insert(
            888,
            pd_h2n::ExpressionStatEntity {
                header: pd_h2n::MultiEntityHeader {
                    id: 888,
                    name: "EmbeddedExpr888".to_string(),
                    ..Default::default()
                },
                expression: pd_h2n::StatisticalExpression {
                    formula: "Value(VPIP)".to_string(),
                    filter_ids: vec![777],
                },
                ..Default::default()
            },
        );

        let create_res = http_request(addr, "POST", "/api/popups", Some(&serde_json::to_value(&popup).unwrap())).await;
        assert_eq!(create_res.status, 200);
        let p1 = create_res.json()["popup"]["popup_id"].as_i64().unwrap();

        let other_res = http_request(
            addr,
            "POST",
            "/api/popups",
            Some(&serde_json::to_value(make_synthetic_popup("Other Popup Name")).unwrap()),
        )
        .await;
        assert_eq!(other_res.status, 200);

        let slim_res = http_request(addr, "GET", &format!("/api/popups/{p1}/raw?slim=1"), None).await;
        assert_eq!(slim_res.status, 200);
        let slim_j = slim_res.json();
        assert_eq!(slim_j["has_embedded_h2n_defs"], true);
        assert_eq!(slim_j["popup"]["filters"].as_object().unwrap().len(), 0);
        assert_eq!(slim_j["popup"]["expressions"].as_object().unwrap().len(), 0);
        assert_eq!(slim_j["popup"]["pages"].as_array().unwrap().len(), 2);
        assert_eq!(slim_j["popup"]["pages"][0]["cells"][3]["col_span"], 2);
        assert_eq!(slim_j["popup"]["pages"][0]["cells"][3]["style"]["min_sample"], 1);
        assert_eq!(
            slim_j["popup"]["pages"][0]["cells"][3]["style"]["color_ranges"][0]["fg"],
            "#58b878"
        );

        let full_res = http_request(addr, "GET", &format!("/api/popups/{p1}/raw?slim=0"), None).await;
        assert_eq!(full_res.status, 200);
        assert_eq!(full_res.json()["popup"]["filters"].as_object().unwrap().len(), 1);
        assert_eq!(full_res.json()["popup"]["expressions"].as_object().unwrap().len(), 1);

        // Collision on PUT rename must return 409 Conflict
        let mut collide_body = slim_j["popup"].clone();
        collide_body["name"] = serde_json::json!("Other Popup Name");
        let col_res = http_request(addr, "PUT", &format!("/api/popups/{p1}"), Some(&collide_body)).await;
        assert_eq!(col_res.status, 409);

        // Saving slim edited payload MUST preserve embedded H2N filters & expressions
        let mut upd_body = slim_j["popup"].clone();
        upd_body["name"] = serde_json::json!("Editor Raw Popup Updated");
        upd_body["pages"][0]["cells"][0]["content"]["text"] = serde_json::json!("UpdatedHdr");
        let upd_res = http_request(addr, "PUT", &format!("/api/popups/{p1}"), Some(&upd_body)).await;
        assert_eq!(upd_res.status, 200);

        let after_full = http_request(addr, "GET", &format!("/api/popups/{p1}/raw?slim=0"), None).await;
        assert_eq!(after_full.status, 200);
        let af_j = after_full.json();
        assert_eq!(af_j["name"], "Editor Raw Popup Updated");
        assert_eq!(af_j["popup"]["filters"]["777"]["header"]["name"], "EmbeddedFilter777");
        assert_eq!(af_j["popup"]["expressions"]["888"]["header"]["name"], "EmbeddedExpr888");
        assert_eq!(af_j["popup"]["pages"][0]["cells"][0]["content"]["text"], "UpdatedHdr");

        // Evaluate custom metric + color band on real imported hands
        let ev_res = http_request(
            addr,
            "POST",
            &format!("/api/popups/{p1}/evaluate"),
            Some(&serde_json::json!({ "subject": { "kind": "all" } })),
        )
        .await;
        assert_eq!(ev_res.status, 200);
        let ev_j = ev_res.json();
        let ev_cell = &ev_j["cells"]["page_1:1:2"];
        assert_eq!(ev_cell["no_data"], false, "unexpected no_data for page_1:1:2; full eval={ev_j:?}");
        assert_eq!(ev_cell["color"], "#58b878");

        // Duplicate popup auto-naming + preserving all pages & embedded defs
        let dup1 = http_request(addr, "POST", &format!("/api/popups/{p1}/duplicate"), None).await;
        assert_eq!(dup1.status, 200);
        let dup1_id = dup1.json()["popup_id"].as_i64().unwrap();
        assert_eq!(dup1.json()["name"], "Editor Raw Popup Updated (копия)");
        assert_eq!(dup1.json()["page_count"], 2);

        let dup1_raw = http_request(addr, "GET", &format!("/api/popups/{dup1_id}/raw?slim=0"), None).await;
        assert_eq!(dup1_raw.status, 200);
        assert_eq!(dup1_raw.json()["popup"]["filters"]["777"]["header"]["name"], "EmbeddedFilter777");

        let dup2 = http_request(addr, "POST", &format!("/api/popups/{p1}/duplicate"), None).await;
        assert_eq!(dup2.status, 200);
        assert_eq!(dup2.json()["name"], "Editor Raw Popup Updated (копия 2)");

        srv_handle.abort();
    }

    #[tokio::test]
    async fn preview_stat_rejects_unknown_filter_and_query_fields() {
        let tmp = TempDir::new("preview_strict_filter");
        let cfg_path = tmp.0.join("config.sqlite");
        let db_path = tmp.0.join("preview_strict.pddb");
        let hh_file = tmp.0.join("sample.txt");
        fs::write(&hh_file, SAMPLE_PS_HANDS).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({ "path": db_path.display().to_string(), "create_if_missing": true })),
            )
            .await
            .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": hh_file.display().to_string(), "threads": 2 })),
            )
            .await
            .status,
            200
        );

        let bad_filter = http_request(
            addr,
            "POST",
            "/api/stats/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "all" },
                "filter": { "game_type": 1 },
                "mode": "expression",
                "expression": { "id": "TEST_VPIP", "formula": "Value(VPIP)" }
            })),
        )
        .await;
        let bad_filter_text = String::from_utf8_lossy(&bad_filter.body);
        assert!(
            bad_filter.status == 400 || bad_filter.status == 422,
            "expected 400/422 for unknown 'game_type' inside filter, got {}: {bad_filter_text}",
            bad_filter.status
        );
        assert!(
            bad_filter_text.contains("game_type"),
            "error body must mention unknown field 'game_type', got: {bad_filter_text}"
        );

        let bad_query = http_request(
            addr,
            "POST",
            "/api/stats/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "all" },
                "query": { "game_type": 1 },
                "mode": "expression",
                "expression": { "id": "TEST_VPIP", "formula": "Value(VPIP)" }
            })),
        )
        .await;
        let bad_query_text = String::from_utf8_lossy(&bad_query.body);
        assert!(
            bad_query.status == 400 || bad_query.status == 422,
            "expected 400/422 for unknown 'game_type' inside query, got {}: {bad_query_text}",
            bad_query.status
        );
        assert!(
            bad_query_text.contains("game_type"),
            "error body must mention unknown field 'game_type', got: {bad_query_text}"
        );

        let valid = http_request(
            addr,
            "POST",
            "/api/stats/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "all" },
                "filter": { "game_types": ["nlh"] },
                "mode": "expression",
                "expression": { "id": "TEST_VPIP", "formula": "Value(VPIP)" }
            })),
        )
        .await;
        let valid_text = String::from_utf8_lossy(&valid.body);
        assert_eq!(valid.status, 200, "valid game_types=['nlh'] failed: {valid_text}");

        srv_handle.abort();
    }

    #[tokio::test]
    async fn live_v5042_stats_def_catalog_strict_inspect_and_expr_min_sample() {
        let tmp = TempDir::new("v5042_http");
        let cfg_path = tmp.0.join("config.sqlite");
        let db_path = tmp.0.join("v5042.pddb");
        let hh_file = tmp.0.join("sample.txt");
        fs::write(&hh_file, SAMPLE_PS_HANDS).unwrap();

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({ "path": db_path.display().to_string(), "create_if_missing": true })),
            )
            .await
            .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": hh_file.display().to_string(), "threads": 2 })),
            )
            .await
            .status,
            200
        );

        // 1. Custom stat strict validation + group preservation
        let bad_kind = http_request(
            addr,
            "POST",
            "/api/stats/custom",
            Some(&serde_json::json!({
                "stat_id": "BAD_KIND",
                "kind": "bogus",
                "plain": { "scope": "Preflop" }
            })),
        )
        .await;
        assert!(bad_kind.status == 400 || bad_kind.status == 422);

        let bad_top = http_request(
            addr,
            "POST",
            "/api/stats/custom",
            Some(&serde_json::json!({
                "stat_id": "BAD_TOP",
                "kind": "plain",
                "unexpected_top_key": true,
                "plain": { "scope": "Preflop" }
            })),
        )
        .await;
        assert!(bad_top.status == 400 || bad_top.status == 422);

        let bad_plain = http_request(
            addr,
            "POST",
            "/api/stats/custom",
            Some(&serde_json::json!({
                "stat_id": "BAD_PLAIN_KEY",
                "kind": "plain",
                "plain": { "scope": "Preflop", "bogus_plain_field": 1 }
            })),
        )
        .await;
        assert!(bad_plain.status == 400 || bad_plain.status == 422);

        let save_plain = http_request(
            addr,
            "POST",
            "/api/stats/custom",
            Some(&serde_json::json!({
                "stat_id": "CS_V5042_FLOP",
                "name": "Custom Flop Group",
                "kind": "plain",
                "group": "MyExploits",
                "plain": {
                    "scope": "Flop",
                    "action_kinds": ["bet"]
                }
            })),
        )
        .await;
        assert_eq!(save_plain.status, 200, "save custom plain: {}", String::from_utf8_lossy(&save_plain.body));

        let save_expr = http_request(
            addr,
            "POST",
            "/api/stats/custom",
            Some(&serde_json::json!({
                "stat_id": "CS_V5042_VPIP_MINUS_PFR",
                "name": "VPIP minus PFR",
                "kind": "expression",
                "group": "MyExploits",
                "expression": { "formula": "Value(VPIP) - Value(PFR)" }
            })),
        )
        .await;
        assert_eq!(save_expr.status, 200, "save custom expr: {}", String::from_utf8_lossy(&save_expr.body));

        // 2. GET /api/stats/catalog returns all 87 numeric_fields + custom group
        let cat = http_request(addr, "GET", "/api/stats/catalog", None).await;
        assert_eq!(cat.status, 200);
        let cat_j = cat.json();
        let fields = cat_j["numeric_fields"].as_array().unwrap();
        assert_eq!(fields.len(), 87, "catalog must expose all 87 canonical numeric fields");
        assert!(fields.iter().any(|v| v == "facing_effective_bet_bb"));
        assert!(fields.iter().any(|v| v == "bounty_units"));
        for expected in [
            "aggressor_starting_stack_bb",
            "max_starting_stack_behind_bb",
            "max_opp_starting_stack_bb",
            "aggressor_bounty_units",
            "aggressor_bounty_x",
        ] {
            assert!(
                fields.iter().any(|v| v == expected),
                "missing numeric field {expected}"
            );
        }
        let cs_entry = cat_j["stats"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "CS_V5042_FLOP")
            .expect("custom plain stat must appear in catalog");
        assert_eq!(cs_entry["group"], "MyExploits");

        // 3. GET /api/stats/def/{stat_id}
        let def_vpip = http_request(addr, "GET", "/api/stats/def/VPIP", None).await;
        assert_eq!(def_vpip.status, 200);
        let def_vpip_j = def_vpip.json();
        assert_eq!(def_vpip_j["id"], "VPIP");
        assert_eq!(def_vpip_j["kind"], "plain");
        assert_eq!(def_vpip_j["scope"], "hand");
        assert_eq!(def_vpip_j["is_custom"], false);
        assert!(def_vpip_j["opp"].is_object() || def_vpip_j["opp"].is_string());

        let def_rfi = http_request(addr, "GET", "/api/stats/def/RFI", None).await;
        assert_eq!(def_rfi.status, 200);
        assert_eq!(def_rfi.json()["scope"], "preflop");

        let def_plain = http_request(addr, "GET", "/api/stats/def/CS_V5042_FLOP", None).await;
        assert_eq!(def_plain.status, 200);
        let def_plain_j = def_plain.json();
        assert_eq!(def_plain_j["group"], "MyExploits");
        assert_eq!(def_plain_j["scope"], "flop");
        assert_eq!(def_plain_j["is_custom"], true);
        assert!(def_plain_j["custom_spec"].is_object());

        let def_expr = http_request(addr, "GET", "/api/stats/def/CS_V5042_VPIP_MINUS_PFR", None).await;
        assert_eq!(def_expr.status, 200);
        let def_expr_j = def_expr.json();
        assert_eq!(def_expr_j["kind"], "expression");
        assert_eq!(def_expr_j["group"], "MyExploits");
        assert_eq!(def_expr_j["formula"], "Value(VPIP) - Value(PFR)");
        assert_eq!(def_expr_j["referenced_stat_ids"], serde_json::json!(["VPIP", "PFR"]));

        let def_missing = http_request(addr, "GET", "/api/stats/def/NO_SUCH_STAT_XYZ", None).await;
        assert_eq!(def_missing.status, 404);

        // 4. POST /api/stats/inspect strict schema + showdown counts + hands_only scope/stat_skipped
        let bad_inspect = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "VPIP",
                "subject": { "kind": "all" },
                "bogus_param": 123
            })),
        )
        .await;
        assert!(bad_inspect.status == 400 || bad_inspect.status == 422);

        let insp_vpip = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "VPIP",
                "subject": { "kind": "all" }
            })),
        )
        .await;
        assert_eq!(insp_vpip.status, 200);
        let insp_vpip_j = insp_vpip.json();
        assert_eq!(insp_vpip_j["stat_skipped"], false);
        assert_eq!(insp_vpip_j["stat_scope"], "hand");
        assert!(insp_vpip_j["stat"]["won_any_pot"].as_u64().unwrap() >= 1);
        assert!(insp_vpip_j["stat"]["went_to_sd"].as_u64().unwrap() >= 1);
        assert!(insp_vpip_j["stat"]["won_at_sd"].as_u64().unwrap() >= 1);

        let insp_hands_only = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "CS_V5042_FLOP",
                "subject": { "kind": "all" },
                "hands_only": true
            })),
        )
        .await;
        assert_eq!(insp_hands_only.status, 200);
        let insp_ho_j = insp_hands_only.json();
        assert_eq!(insp_ho_j["stat_skipped"], true);
        assert_eq!(insp_ho_j["stat_scope"], "flop");

        // 5. Custom popup display_metric validation + Expression BoundStat default metric & min_sample
        let bad_pop = http_request(
            addr,
            "POST",
            "/api/popups",
            Some(&serde_json::json!({
                "name": "BadMetricPop",
                "pages": [{
                    "id": "p1",
                    "title": "Main",
                    "path": "Main",
                    "tab_id": 1,
                    "rows": 1,
                    "cols": 1,
                    "cells": [{
                        "row": 0, "col": 0, "row_span": 1, "col_span": 1,
                        "content": { "kind": "bound_stat", "stat_key": "VPIP", "display_metric": "not_a_metric" },
                        "style": {}
                    }]
                }]
            })),
        )
        .await;
        assert_eq!(bad_pop.status, 400);

        let good_pop = http_request(
            addr,
            "POST",
            "/api/popups",
            Some(&serde_json::json!({
                "name": "ExprMinSamplePop",
                "pages": [{
                    "id": "p1",
                    "title": "Main",
                    "path": "Main",
                    "tab_id": 1,
                    "rows": 1,
                    "cols": 1,
                    "cells": [{
                        "row": 0, "col": 0, "row_span": 1, "col_span": 1,
                        "content": { "kind": "bound_stat", "stat_key": "CS_V5042_VPIP_MINUS_PFR" },
                        "style": { "min_sample": 50 }
                    }]
                }]
            })),
        )
        .await;
        assert_eq!(good_pop.status, 200, "create popup: {}", String::from_utf8_lossy(&good_pop.body));
        let pop_id = good_pop.json()["popup"]["popup_id"].as_i64().unwrap();

        let eval_pop = http_request(
            addr,
            "POST",
            &format!("/api/popups/{pop_id}/evaluate"),
            Some(&serde_json::json!({ "subject": { "kind": "all" } })),
        )
        .await;
        assert_eq!(eval_pop.status, 200);
        let eval_j = eval_pop.json();
        let cell = eval_j["cells"].as_object().unwrap().values().next().unwrap();
        assert_eq!(cell["no_data"], false);
        assert!(cell["value"].as_f64().is_some());
        assert_eq!(cell["below_min_sample"], true, "expr min_sample=50 on small DB must flag below_min_sample");

        srv_handle.abort();
    }

    #[tokio::test]
    async fn security_middleware_blocks_cross_origin_dns_rebinding_and_null_origin() {
        let tmp = TempDir::new("sec_mw");
        let (addr, srv_handle) = spawn_test_server(None, tmp.0.join("cfg.sqlite")).await;

        async fn send_raw(addr: SocketAddr, raw_req: &str) -> HttpResponse {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream.write_all(raw_req.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            let split = raw
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .expect("HTTP response header/body split");
            let headers = String::from_utf8_lossy(&raw[..split]).to_string();
            let status: u16 = headers
                .lines()
                .next()
                .unwrap_or("")
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            HttpResponse {
                status,
                headers,
                body: raw[split + 4..].to_vec(),
            }
        }

        // 1. DNS rebinding Host rejected
        let r_host = send_raw(
            addr,
            "GET /api/health HTTP/1.1\r\nHost: evil.attacker.test:12345\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(r_host.status, 403);
        assert!(String::from_utf8_lossy(&r_host.body).contains("forbidden_host"));

        // 1b. Missing Host header on `/api/*` rejected (e.g. HTTP/1.0)
        let r_no_host = send_raw(
            addr,
            "GET /api/health HTTP/1.0\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(r_no_host.status, 403);
        assert!(String::from_utf8_lossy(&r_no_host.body).contains("forbidden_host"));

        // 2. Cross-origin Origin rejected
        let r_origin = send_raw(
            addr,
            &format!(
                "GET /api/health HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.com\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(r_origin.status, 403);
        assert!(String::from_utf8_lossy(&r_origin.body).contains("forbidden_origin"));

        // 3. `Origin: null` rejected
        let r_null = send_raw(
            addr,
            &format!(
                "GET /api/health HTTP/1.1\r\nHost: {addr}\r\nOrigin: null\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(r_null.status, 403);
        assert!(String::from_utf8_lossy(&r_null.body).contains("forbidden_origin"));

        // 4. `Sec-Fetch-Site: cross-site` on `/api/*` rejected
        let r_sfs = send_raw(
            addr,
            &format!(
                "GET /api/health HTTP/1.1\r\nHost: {addr}\r\nSec-Fetch-Site: cross-site\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(r_sfs.status, 403);
        assert!(String::from_utf8_lossy(&r_sfs.body).contains("forbidden_fetch_site"));

        // 5. Cross-origin Referer on `/api/*` rejected
        let r_ref = send_raw(
            addr,
            &format!(
                "GET /api/health HTTP/1.1\r\nHost: {addr}\r\nReferer: https://evil.com/x\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(r_ref.status, 403);
        assert!(String::from_utf8_lossy(&r_ref.body).contains("forbidden_referer"));

        // 6. Same-origin request passes with strict security headers and zero CORS wildcard
        let r_ok = http_request(addr, "GET", "/api/health", None).await;
        assert_eq!(r_ok.status, 200);
        let h_low = r_ok.headers.to_ascii_lowercase();
        assert!(h_low.contains("x-content-type-options: nosniff"), "headers: {h_low}");
        assert!(h_low.contains("x-frame-options: sameorigin"), "headers: {h_low}");
        assert!(h_low.contains("referrer-policy: no-referrer"), "headers: {h_low}");
        assert!(
            !h_low.contains("access-control-allow-origin"),
            "same-origin response must not emit ACAO: {h_low}"
        );

        // 7. Non-bulochka external base_url rejected with 400
        #[cfg(feature = "cloud")]
        {
            let r_bad_url = http_request(
                addr,
                "POST",
                "/api/bulochka/connect",
                Some(&serde_json::json!({
                    "api_key": "vyk_test_key_1234567890",
                    "base_url": "https://evil.attacker.com"
                })),
            )
            .await;
            assert_eq!(r_bad_url.status, 400);
        }

        srv_handle.abort();
    }

    #[tokio::test]
    async fn aliases_batch_delete_study_folders_and_popup_window_api() {
        use std::sync::Mutex;

        struct MockPopupHost {
            opened: Mutex<Vec<OpenHandWindowRequest>>,
            resized: Mutex<Vec<(u64, u32, u32, Option<String>, bool)>>,
            main_zoom: Mutex<f64>,
        }
        impl DesktopWindowHost for MockPopupHost {
            fn open_hand_window(&self, req: OpenHandWindowRequest) -> Result<u64, String> {
                self.opened.lock().unwrap().push(req);
                Ok(42)
            }
            fn set_window_always_on_top(&self, _window_id: u64, _on_top: bool) -> Result<(), String> {
                Ok(())
            }
            fn resize_window(
                &self,
                window_id: u64,
                width: u32,
                height: u32,
                mode: Option<String>,
                auto_fit: bool,
            ) -> Result<(), String> {
                self.resized
                    .lock()
                    .unwrap()
                    .push((window_id, width, height, mode, auto_fit));
                Ok(())
            }
            fn get_main_zoom(&self) -> f64 {
                *self.main_zoom.lock().unwrap()
            }
            fn set_main_zoom(&self, zoom: f64) -> Result<f64, String> {
                *self.main_zoom.lock().unwrap() = zoom;
                Ok(zoom)
            }
        }

        let tmp = TempDir::new("stage2_folders_popup");
        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, tmp.0.join("cfg.sqlite")).unwrap();
        let mock_host = Arc::new(MockPopupHost {
            opened: Mutex::new(Vec::new()),
            resized: Mutex::new(Vec::new()),
            main_zoom: Mutex::new(1.0),
        });
        state.set_window_host(mock_host.clone());

        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db_path = tmp.0.join("stage2_ui.pddb");
        let open_db = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_path.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_db.status, 200);

        let hh_file = tmp.0.join("aliases_sample.txt");
        fs::write(
            &hh_file,
            "\
PokerStars Hand #9200001001: Tournament #5500001, $10+$1 USD Hold'em No Limit - Level I (10/20) - 2026/11/28 12:00:00 ET
Table '5500001 1' 6-max Seat #1 is the button
Seat 1: HeroAlpha (1500 in chips)
Seat 2: VillainOne (1500 in chips)
Seat 3: VillainTwo (1500 in chips)
VillainOne: posts small blind 10
VillainTwo: posts big blind 20
*** HOLE CARDS ***
Dealt to HeroAlpha [As Kd]
HeroAlpha: raises 40 to 60
VillainOne: folds
VillainTwo: folds
Uncalled bet (40) returned to HeroAlpha
HeroAlpha collected 50 from pot
*** SUMMARY ***
Total pot 50 | Rake 0
",
        )
        .unwrap();
        let imp = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({ "path": hh_file.display().to_string() })),
        )
        .await;
        assert_eq!(imp.status, 200);

        // 1. Create 3 aliases and batch-delete 2
        let mut ids = Vec::new();
        for (name, pname) in [
            ("AliasOne", "HeroAlpha"),
            ("AliasTwo", "VillainOne"),
            ("AliasThree", "VillainTwo"),
        ] {
            let cr = http_request(
                addr,
                "POST",
                "/api/aliases",
                Some(&serde_json::json!({
                    "name": name,
                    "members": [{ "room": "pokerstars", "player_name": pname }]
                })),
            )
            .await;
            assert_eq!(cr.status, 200, "create alias {name}: {}", String::from_utf8_lossy(&cr.body));
            ids.push(cr.json()["alias_id"].as_i64().unwrap());
        }

        let bdel = http_request(
            addr,
            "POST",
            "/api/aliases/batch-delete",
            Some(&serde_json::json!({ "alias_ids": [ids[0], ids[1]] })),
        )
        .await;
        assert_eq!(bdel.status, 200);
        let bj = bdel.json();
        assert_eq!(bj["deleted_count"], 2);
        assert_eq!(bj["requested_count"], 2);

        let list_al = http_request(addr, "GET", "/api/aliases", None).await.json();
        let rem = list_al["aliases"].as_array().unwrap();
        assert_eq!(rem.len(), 1);
        assert_eq!(rem[0]["alias_id"].as_i64().unwrap(), ids[2]);

        // 2. Study folders CRUD + moving a study set across folders
        #[cfg(feature = "cloud")]
        {
        {
            let store = state.bulochka_cabinet.lock().unwrap();
            store
                .upsert_global_study_set(
                    &pd_storage::BulochkaStudySetRecord {
                        set_id: "study_folder_1".to_string(),
                        name: "Folder Test Set".to_string(),
                        mode: "study_all".to_string(),
                        subject_label: "Pool".to_string(),
                        hero_player_id: 0,
                        alias_id: None,
                        focus_street: "river".to_string(),
                        stat_id: String::new(),
                        remote_upload_id: String::new(),
                        status: "done".to_string(),
                        total_hands: 1,
                        done_hands: 1,
                        cached_hands: 1,
                        failed_hands: 0,
                        charged_hands: 0,
                        error_text: String::new(),
                        created_at: 1000,
                        updated_at: 1000,
                    },
                    "",
                )
                .unwrap();
        }

        let cf = http_request(
            addr,
            "POST",
            "/api/bulochka/study-folders",
            Some(&serde_json::json!({ "folder": "MTT / Late" })),
        )
        .await;
        assert_eq!(cf.status, 200);
        assert!(cf.json()["folders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("MTT/Late")));

        let mv = http_request(
            addr,
            "PATCH",
            "/api/bulochka/study-sets/study_folder_1/folder",
            Some(&serde_json::json!({ "folder": "MTT/Late" })),
        )
        .await;
        assert_eq!(mv.status, 200);
        assert_eq!(mv.json()["updated"], true);
        assert_eq!(mv.json()["folder"], "MTT/Late");

        let ren = http_request(
            addr,
            "PUT",
            "/api/bulochka/study-folders",
            Some(&serde_json::json!({ "old_folder": "MTT/Late", "new_folder": "PLO/River" })),
        )
        .await;
        assert_eq!(ren.status, 200);
        let ren_folders = ren.json()["folders"].as_array().unwrap().clone();
        assert!(ren_folders.iter().any(|v| v.as_str() == Some("PLO/River")));
        assert!(!ren_folders.iter().any(|v| v.as_str() == Some("MTT/Late")));

        let ls1 = http_request(addr, "GET", "/api/bulochka/study-sets", None)
            .await
            .json();
        let s_item = ls1["sets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["set_id"] == "study_folder_1")
            .unwrap();
        assert_eq!(s_item["folder"], "PLO/River");

        let df = http_request(
            addr,
            "DELETE",
            "/api/bulochka/study-folders",
            Some(&serde_json::json!({ "folder": "PLO/River" })),
        )
        .await;
        assert_eq!(df.status, 200);
        assert!(!df.json()["folders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("PLO/River")));

        let ls2 = http_request(addr, "GET", "/api/bulochka/study-sets", None)
            .await
            .json();
        let s_after = ls2["sets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["set_id"] == "study_folder_1")
            .unwrap();
        assert_eq!(s_after["folder"], "");
        }

        // 3. Detached popup window API + 2400x1600 resize clamp
        let pop = http_request(
            addr,
            "POST",
            "/api/windows/popup",
            Some(&serde_json::json!({
                "popup_id": 1,
                "page_id": "main",
                "subject_kind": "all",
                "subject_label": "Pool"
            })),
        )
        .await;
        assert_eq!(pop.status, 200, "open popup window: {}", String::from_utf8_lossy(&pop.body));
        let pj = pop.json();
        assert_eq!(pj["native"], true);
        assert_eq!(pj["window_id"], 42);
        assert_eq!(pj["width"], 1160);
        assert_eq!(pj["height"], 760);
        let pq = pj["query"].as_str().unwrap();
        assert!(pq.contains("popout=popup"), "query: {pq}");
        assert!(pq.contains("popup_id=1"), "query: {pq}");
        {
            let opened = mock_host.opened.lock().unwrap();
            assert_eq!(opened.len(), 1);
            assert_eq!(opened[0].mode, "popup");
            assert_eq!(opened[0].width, 1160);
            assert_eq!(opened[0].height, 760);
            assert_eq!(opened[0].min_width, 680);
            assert_eq!(opened[0].min_height, 480);
        }

        let rsz = http_request(
            addr,
            "POST",
            "/api/windows/42/resize",
            Some(&serde_json::json!({
                "width": 2400,
                "height": 1600,
                "mode": "popup"
            })),
        )
        .await;
        assert_eq!(rsz.status, 200);
        let rj = rsz.json();
        assert_eq!(rj["width"], 2400);
        assert_eq!(rj["height"], 1600);
        {
            let resized = mock_host.resized.lock().unwrap();
            assert_eq!(resized.len(), 1);
            assert_eq!(resized[0], (42, 2400, 1600, Some("popup".to_string()), false));
        }

        srv_handle.abort();
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn bulochka_section13_cloud_sync_evals_marks_study_sets_and_409_tombstone() {
        use axum::extract::{Path as AxumPath, Query as AxumQuery, RawQuery};
        use axum::http::StatusCode;
        use axum::routing::{delete as axum_delete, get, post};
        use std::collections::HashMap;
        use std::sync::atomic::AtomicI64;
        use std::sync::Mutex;

        struct MockCloudState {
            eval_queries: Mutex<Vec<String>>,
            eval_marks_posts: Mutex<Vec<serde_json::Value>>,
            study_set_puts: Mutex<Vec<serde_json::Value>>,
            study_set_deletes: Mutex<Vec<String>>,
            evals_updated_at: AtomicI64,
            fail_deletes: std::sync::atomic::AtomicBool,
        }

        let mock_state = Arc::new(MockCloudState {
            eval_queries: Mutex::new(Vec::new()),
            eval_marks_posts: Mutex::new(Vec::new()),
            study_set_puts: Mutex::new(Vec::new()),
            study_set_deletes: Mutex::new(Vec::new()),
            evals_updated_at: AtomicI64::new(1500),
            fail_deletes: std::sync::atomic::AtomicBool::new(false),
        });

        let sample_hh1 = "\
PokerStars Hand #9200001001: Tournament #5500001, $10+$1 USD Hold'em No Limit - Level I (10/20) - 2026/11/28 12:00:00 ET
Table '5500001 1' 6-max Seat #1 is the button
Seat 1: HeroAlpha (1500 in chips)
Seat 2: VillainOne (1500 in chips)
HeroAlpha: posts small blind 10
VillainOne: posts big blind 20
*** HOLE CARDS ***
Dealt to HeroAlpha [As Kd]
HeroAlpha: raises 40 to 60
VillainOne: calls 40
*** FLOP *** [Ah 7c 2d]
VillainOne: checks
HeroAlpha: bets 60
VillainOne: folds
Uncalled bet (60) returned to HeroAlpha
HeroAlpha collected 120 from pot
*** SUMMARY ***
Total pot 120 | Rake 0
Board [Ah 7c 2d]
";
        let sample_hh3 = "\
PokerStars Hand #9200001003: Tournament #5500003, $10+$1 USD Hold'em No Limit - Level I (10/20) - 2026/11/28 13:00:00 ET
Table '5500003 1' 6-max Seat #1 is the button
Seat 1: HeroAlpha (1500 in chips)
Seat 2: VillainOne (1500 in chips)
HeroAlpha: posts small blind 10
VillainOne: posts big blind 20
*** HOLE CARDS ***
Dealt to HeroAlpha [Qh Qs]
HeroAlpha: raises 40 to 60
VillainOne: calls 40
*** FLOP *** [Qc 7d 2s]
VillainOne: checks
HeroAlpha: bets 60
VillainOne: folds
Uncalled bet (60) returned to HeroAlpha
HeroAlpha collected 120 from pot
*** SUMMARY ***
Total pot 120 | Rake 0
Board [Qc 7d 2s]
";

        let ms_cab = mock_state.clone();
        let ms_evals = mock_state.clone();
        let ms_marks = mock_state.clone();
        let ms_puts = mock_state.clone();
        let ms_del = mock_state.clone();
        let hh1_srv = sample_hh1.to_string();
        let hh3_srv = sample_hh3.to_string();

        let mock_app = Router::new()
            .route(
                "/api/v1/me",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "auth_kind": "api_key",
                        "key_last4": "8888",
                        "hands_left": 5000,
                        "hands_held": 0,
                        "eval_left": null,
                        "credits_balance": 10,
                        "credits_held": 0,
                        "plan": { "kind": "pro", "name": "Pro", "expires_at": "2026-12-31T00:00:00Z", "renews": true },
                        "coach_mode": false,
                        "trial": { "active": false, "ask_models_allowed": [] }
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet",
                get(move || {
                    let st = ms_cab.clone();
                    async move {
                        let ev_ts = st.evals_updated_at.load(Ordering::Relaxed);
                        axum::Json(serde_json::json!({
                            "ok": true,
                            "role": "user",
                            "target": "heroalpha",
                            "label": "HeroAlpha",
                            "school_auto_upload": false,
                            "total_hands": 100,
                            "first_day": "2026-11-28",
                            "last_day": "2026-11-28",
                            "last_hand_at": 1764331200000i64,
                            "days": {},
                            "months": [],
                            "updated_at": 1764331200000i64,
                            "evals_count": 3,
                            "evals_updated_at": ev_ts,
                            "study_sets_count": 1,
                            "study_sets_updated_at": 3000
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/cabinet/mistakes",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "month": "2026-11",
                        "threshold": "20",
                        "total": 0,
                        "offset": 0,
                        "returned": 0,
                        "has_more": false,
                        "next_offset": serde_json::Value::Null,
                        "size_lo": [0.0, 0.3, 0.5, 0.8, 1.2],
                        "size_hi": [0.3, 0.5, 0.8, 1.2, 9.9],
                        "mistakes": []
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet/evals",
                get(move |RawQuery(raw_q): RawQuery, AxumQuery(params): AxumQuery<HashMap<String, String>>| {
                    let st = ms_evals.clone();
                    let h1 = hh1_srv.clone();
                    let h3 = hh3_srv.clone();
                    async move {
                        st.eval_queries
                            .lock()
                            .unwrap()
                            .push(raw_q.unwrap_or_default());
                        let since = params.get("since").map(String::as_str).unwrap_or("");
                        let cursor = params.get("cursor").map(String::as_str).unwrap_or("");
                        let mk_player = || {
                            serde_json::json!({
                                "HeroAlpha": {
                                    "position": "BU",
                                    "cards": ["As", "Kd"],
                                    "decisions": [{
                                        "street": "flop",
                                        "pot_bb": 4.5,
                                        "to_call_bb": 0.0,
                                        "hero_action": "bet",
                                        "hero_action_prob": 0.85,
                                        "models": [{
                                            "model": "Glum",
                                            "fold": 0.0, "check": 0.15, "call": 0.0, "raise": 0.85, "allin": 0.0,
                                            "raise_size_pot": 0.5,
                                            "bins": [0.1, 0.75, 0.0, 0.0, 0.0]
                                        }]
                                    }]
                                }
                            })
                        };
                        if since == "1500" {
                            if cursor.is_empty() {
                                axum::Json(serde_json::json!({
                                    "ok": true,
                                    "has_more": true,
                                    "next_cursor": "cur_delta_2",
                                    "max_updated_at_ms": 2500,
                                    "evals": [{
                                        "pay_key": "pk_3",
                                        "hand_id": "9200001003",
                                        "room": "PokerStars",
                                        "hero": "HeroAlpha",
                                        "has_raw": true,
                                        "hand_history": h3,
                                        "reviewed": false,
                                        "starred": false,
                                        "updated_at_ms": 2500,
                                        "size_lo": [0.0, 0.3, 0.5, 0.8, 1.2],
                                        "size_hi": [0.3, 0.5, 0.8, 1.2, 9.9],
                                        "players": mk_player()
                                    }]
                                }))
                            } else {
                                axum::Json(serde_json::json!({
                                    "ok": true,
                                    "has_more": false,
                                    "next_cursor": serde_json::Value::Null,
                                    "max_updated_at_ms": 2500,
                                    "evals": []
                                }))
                            }
                        } else if cursor.is_empty() {
                            axum::Json(serde_json::json!({
                                "ok": true,
                                "has_more": true,
                                "next_cursor": "cur_p2",
                                "max_updated_at_ms": 1500,
                                "evals": [{
                                    "pay_key": "pk_1",
                                    "hand_id": "9200001001",
                                    "room": "PokerStars",
                                    "hero": "HeroAlpha",
                                    "has_raw": true,
                                    "hand_history": h1,
                                    "reviewed": false,
                                    "starred": false,
                                    "updated_at_ms": 1500,
                                    "size_lo": [0.0, 0.3, 0.5, 0.8, 1.2],
                                    "size_hi": [0.3, 0.5, 0.8, 1.2, 9.9],
                                    "players": mk_player()
                                }]
                            }))
                        } else {
                            axum::Json(serde_json::json!({
                                "ok": true,
                                "has_more": false,
                                "next_cursor": serde_json::Value::Null,
                                "max_updated_at_ms": 1500,
                                "evals": [{
                                    "pay_key": "pk_2",
                                    "hand_id": "9200001002",
                                    "room": "PokerStars",
                                    "hero": "HeroAlpha",
                                    "has_raw": false,
                                    "hand_history": "",
                                    "reviewed": false,
                                    "starred": false,
                                    "updated_at_ms": 1500,
                                    "size_lo": [0.0, 0.3, 0.5, 0.8, 1.2],
                                    "size_hi": [0.3, 0.5, 0.8, 1.2, 9.9],
                                    "players": mk_player()
                                }]
                            }))
                        }
                    }
                }),
            )
            .route(
                "/api/v1/cabinet/evals/marks",
                post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let st = ms_marks.clone();
                    async move {
                        st.eval_marks_posts.lock().unwrap().push(body);
                        axum::Json(serde_json::json!({ "ok": true }))
                    }
                }),
            )
            .route(
                "/api/v1/cabinet/study-sets",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "has_more": false,
                        "next_cursor": serde_json::Value::Null,
                        "max_updated_at_ms": 3000,
                        "study_sets": [{
                            "set_id": "study_cloud_1",
                            "name": "Cloud River Spot",
                            "mode": "study_all",
                            "subject_label": "Pool",
                            "focus_street": "river",
                            "stat_id": "",
                            "remote_upload_id": "",
                            "status": "done",
                            "total_hands": 1,
                            "done_hands": 1,
                            "cached_hands": 1,
                            "failed_hands": 0,
                            "charged_hands": 0,
                            "error_text": "",
                            "created_at_ms": 2000,
                            "updated_at_ms": 3000,
                            "hands": [{
                                "ord": 0,
                                "pay_key": "pk_1",
                                "eval_key": "",
                                "hand_id": "9200001001",
                                "room": "PokerStars",
                                "hero_nick": "HeroAlpha",
                                "position": "BU",
                                "hole_cards": "As Kd",
                                "board_cards": "Ah 7c 2d",
                                "timestamp_utc": 1700000000,
                                "net_bb": 5.5,
                                "status": "done",
                                "error_text": ""
                            }]
                        }]
                    }))
                })
                .put(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let st = ms_puts.clone();
                    async move {
                        let sid = body["set_id"].as_str().unwrap_or("").to_string();
                        st.study_set_puts.lock().unwrap().push(body);
                        if sid == "study_tombstone_1" {
                            (
                                StatusCode::CONFLICT,
                                axum::Json(serde_json::json!({ "error": "tombstoned" })),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                axum::Json(serde_json::json!({ "ok": true, "updated_at_ms": 5000 })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/api/v1/cabinet/study-sets/{set_id}",
                axum_delete(move |AxumPath(set_id): AxumPath<String>| {
                    let st = ms_del.clone();
                    async move {
                        if st.fail_deletes.load(Ordering::Relaxed) {
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                axum::Json(serde_json::json!({ "error": "offline" })),
                            );
                        }
                        st.study_set_deletes.lock().unwrap().push(set_id);
                        (StatusCode::OK, axum::Json(serde_json::json!({ "ok": true })))
                    }
                }),
            )
            .route(
                "/api/v1/hands/evaluate",
                post(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "cached": true,
                        "charged": 0,
                        "size_lo": [0.0, 0.3, 0.5, 0.8, 1.2],
                        "size_hi": [0.3, 0.5, 0.8, 1.2, 9.9],
                        "players": {}
                    }))
                }),
            );

        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_base = format!("http://{mock_addr}");
        let mock_handle = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        let tmp = TempDir::new("sec13_cloud_sync");
        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, tmp.0.join("cfg.sqlite")).unwrap();
        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db_path = tmp.0.join("sec13.pddb");
        let odb = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_path.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(odb.status, 200);

        // Connect API key to mock server
        let conn = http_request(
            addr,
            "POST",
            "/api/bulochka/connect",
            Some(&serde_json::json!({
                "api_key": "vyk_sec13_test_key_0001",
                "base_url": mock_base
            })),
        )
        .await;
        assert_eq!(conn.status, 200, "connect: {}", String::from_utf8_lossy(&conn.body));

        // Seed two local unsynced study sets: one clean (`study_local_1` with ms timestamp), one tombstoned (`study_tombstone_1`)
        {
            let mut store = state.bulochka_cabinet.lock().unwrap();
            for (sid, name) in [
                ("study_local_1", "Local Set One"),
                ("study_tombstone_1", "Deleted Elsewhere"),
            ] {
                store
                    .upsert_global_study_set(
                        &pd_storage::BulochkaStudySetRecord {
                            set_id: sid.to_string(),
                            name: name.to_string(),
                            mode: "study_all".to_string(),
                            subject_label: "HeroAlpha".to_string(),
                            hero_player_id: 0,
                            alias_id: None,
                            focus_street: "flop".to_string(),
                            stat_id: String::new(),
                            remote_upload_id: String::new(),
                            status: "done".to_string(),
                            total_hands: 1,
                            done_hands: 1,
                            cached_hands: 1,
                            failed_hands: 0,
                            charged_hands: 0,
                            error_text: String::new(),
                            created_at: 2000,
                            updated_at: 2000,
                        },
                        "",
                    )
                    .unwrap();
            }
            store
                .replace_global_study_set_hands(
                    "study_local_1",
                    &[pd_storage::BulochkaGlobalStudySetHandRecord {
                        set_id: "study_local_1".to_string(),
                        ord: 0,
                        eval_key: "eval:local:1".to_string(),
                        hand_uid: 1,
                        hero_player_id: 1,
                        dedup_key: 1,
                        room_hand_id: "9200001001".to_string(),
                        room: "PokerStars".to_string(),
                        hero_nick: "HeroAlpha".to_string(),
                        position: "BU".to_string(),
                        hole_cards: "As Kd".to_string(),
                        board_cards: "Ah 7c 2d".to_string(),
                        timestamp_utc: 1_700_000_000_000,
                        net_bb: 3.0,
                        raw_text: String::new(),
                        status: "done".to_string(),
                        error_text: String::new(),
                    }],
                )
                .unwrap();
        }

        // 1. Sync #1 via /api/bulochka/vychitka/sync-cabinet: pulls 2 eval pages, pulls study_cloud_1, pushes study_local_1 (200) and purges study_tombstone_1 (409)
        let sync1 = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/sync-cabinet",
            Some(&serde_json::json!({ "force": false })),
        )
        .await;
        assert_eq!(sync1.status, 200, "sync1: {}", String::from_utf8_lossy(&sync1.body));
        let s1j = sync1.json();
        assert_eq!(s1j["evals_synced"], 2);
        assert_eq!(s1j["study_sets_pulled"], 1);
        assert_eq!(s1j["study_sets_pushed"], 1);

        // Verify local sets: study_cloud_1 and study_local_1 exist; study_tombstone_1 removed locally (zero zombie!)
        let ls_sets = http_request(addr, "GET", "/api/bulochka/study-sets", None)
            .await
            .json();
        let set_ids: Vec<&str> = ls_sets["sets"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["set_id"].as_str())
            .collect();
        assert!(set_ids.contains(&"study_cloud_1"), "sets: {set_ids:?}");
        assert!(set_ids.contains(&"study_local_1"), "sets: {set_ids:?}");
        assert!(!set_ids.contains(&"study_tombstone_1"), "409 tombstone must not zombie: {set_ids:?}");

        // Verify PUT payload normalized ms -> sec UTC
        {
            let puts = mock_state.study_set_puts.lock().unwrap();
            let local_put = puts
                .iter()
                .find(|p| p["set_id"] == "study_local_1")
                .expect("expected PUT for study_local_1");
            assert_eq!(local_put["hands"][0]["timestamp_utc"].as_i64(), Some(1_700_000_000));
        }

        // 2. Bump evals_updated_at -> Sync #2 via /api/bulochka/study-sets/sync triggers delta keyset pagination and MUST preserve `since=1500` on BOTH pages!
        let queries_before = mock_state.eval_queries.lock().unwrap().len();
        mock_state.evals_updated_at.store(2500, Ordering::Relaxed);
        let sync2 = http_request(
            addr,
            "POST",
            "/api/bulochka/study-sets/sync",
            Some(&serde_json::json!({ "force": false })),
        )
        .await;
        assert_eq!(sync2.status, 200);
        let s2j = sync2.json();
        assert_eq!(s2j["evals_synced"], 1);
        {
            let queries = mock_state.eval_queries.lock().unwrap();
            let delta_queries = &queries[queries_before..];
            assert_eq!(delta_queries.len(), 2, "expected 2 delta pages: {delta_queries:?}");
            assert!(
                delta_queries[0].contains("since=1500") && !delta_queries[0].contains("cursor="),
                "page 1 query: {:?}",
                delta_queries[0]
            );
            assert!(
                delta_queries[1].contains("since=1500") && delta_queries[1].contains("cursor=cur_delta_2"),
                "page 2 must preserve since=1500: {:?}",
                delta_queries[1]
            );
        }

        // 3. Marking an eval pushes `pay_key` + `reviewed`/`starred` to POST /api/v1/cabinet/evals/marks
        let singles = http_request(addr, "GET", "/api/bulochka/study-sets/__single_evals__", None)
            .await
            .json();
        let ek1 = singles["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| {
                it["hole_cards"]
                    .as_array()
                    .and_then(|c| c.first())
                    .and_then(|c| c.as_str())
                    == Some("As")
            })
            .and_then(|it| it["eval_key"].as_str())
            .expect("pk_1 hand should exist in __single_evals__")
            .to_string();

        let mk = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/mark",
            Some(&serde_json::json!({
                "study_eval_key": ek1,
                "reviewed": true,
                "starred": true
            })),
        )
        .await;
        assert_eq!(mk.status, 200);
        assert_eq!(mk.json()["updated"], true);

        let mut got_eval_mark = None;
        for _ in 0..20 {
            if let Some(last) = mock_state.eval_marks_posts.lock().unwrap().last().cloned() {
                got_eval_mark = Some(last);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mark_payload = got_eval_mark.expect("expected POST /api/v1/cabinet/evals/marks");
        assert_eq!(mark_payload["pay_key"], "pk_1");
        assert_eq!(mark_payload["reviewed"], true);
        assert_eq!(mark_payload["starred"], true);

        // 4. Deleting `study_local_1` propagates DELETE /api/v1/cabinet/study-sets/study_local_1
        let del = http_request(
            addr,
            "DELETE",
            "/api/bulochka/study-sets/study_local_1",
            None,
        )
        .await;
        assert_eq!(del.status, 200);
        let mut got_cloud_del = false;
        for _ in 0..20 {
            if mock_state
                .study_set_deletes
                .lock()
                .unwrap()
                .iter()
                .any(|id| id == "study_local_1")
            {
                got_cloud_del = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(got_cloud_del, "expected DELETE /api/v1/cabinet/study-sets/study_local_1");

        // 5. Offline study-set delete queue: 503 leaves `study_offline_1` queued until next sync!
        {
            let store = state.bulochka_cabinet.lock().unwrap();
            store
                .upsert_global_study_set(
                    &pd_storage::BulochkaStudySetRecord {
                        set_id: "study_offline_1".to_string(),
                        name: "Offline Delete Set".to_string(),
                        mode: "study_all".to_string(),
                        subject_label: "HeroAlpha".to_string(),
                        hero_player_id: 0,
                        alias_id: None,
                        focus_street: "turn".to_string(),
                        stat_id: String::new(),
                        remote_upload_id: String::new(),
                        status: "done".to_string(),
                        total_hands: 0,
                        done_hands: 0,
                        cached_hands: 0,
                        failed_hands: 0,
                        charged_hands: 0,
                        error_text: String::new(),
                        created_at: 2100,
                        updated_at: 2100,
                    },
                    "",
                )
                .unwrap();
        }
        mock_state.fail_deletes.store(true, Ordering::Relaxed);
        let del_off = http_request(
            addr,
            "DELETE",
            "/api/bulochka/study-sets/study_offline_1",
            None,
        )
        .await;
        assert_eq!(del_off.status, 200);
        tokio::time::sleep(Duration::from_millis(80)).await;
        {
            let store = state.bulochka_cabinet.lock().unwrap();
            let pending = store.list_pending_study_set_deletes().unwrap();
            assert!(
                pending.iter().any(|s| s == "study_offline_1"),
                "503 failure must keep study_offline_1 queued: {pending:?}"
            );
        }
        mock_state.fail_deletes.store(false, Ordering::Relaxed);
        let sync3 = http_request(
            addr,
            "POST",
            "/api/bulochka/study-sets/sync",
            Some(&serde_json::json!({ "force": false })),
        )
        .await;
        assert_eq!(sync3.status, 200);
        {
            let dels = mock_state.study_set_deletes.lock().unwrap();
            assert!(
                dels.iter().any(|id| id == "study_offline_1"),
                "cloud sync must drain queued offline delete: {dels:?}"
            );
        }
        {
            let store = state.bulochka_cabinet.lock().unwrap();
            assert!(
                store.list_pending_study_set_deletes().unwrap().is_empty(),
                "pending delete queue must be empty after 200 OK flush"
            );
        }

        srv_handle.abort();
        mock_handle.abort();
    }

    #[tokio::test]
    async fn evict_idle_inactive_dbs_and_rebuild_summary_endpoint() {
        let tmp = TempDir::new("evict_and_summary");
        let db_a = tmp.0.join("db_a.pddb");
        let db_b = tmp.0.join("db_b.pddb");
        let hh_file = tmp.0.join("sample.txt");
        fs::write(
            &hh_file,
            "\
PokerStars Hand #9900001001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/28 12:00:00 UTC
Table 'Alpha' 6-max Seat #1 is the button
Seat 1: EvictHero ($100.00 in chips)
Seat 2: EvictVillain ($100.00 in chips)
EvictHero: posts small blind $0.50
EvictVillain: posts big blind $1.00
*** HOLE CARDS ***
EvictHero: folds
Uncalled bet ($0.50) returned to EvictVillain
EvictVillain collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0
",
        )
        .unwrap();

        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, tmp.0.join("cfg.sqlite")).unwrap();
        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let open_a = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_a.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_a.status, 200);
        let imp_a = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({ "path": hh_file.display().to_string() })),
        )
        .await;
        assert_eq!(imp_a.status, 200);

        // Warm the bounded popup event cache on db_a player 1
        let st_pop = http_request(addr, "POST", "/api/popups/starter", None).await;
        assert_eq!(st_pop.status, 200);
        let pid_pop = st_pop.json()["popup_id"].as_i64().unwrap();
        let ev_a = http_request(
            addr,
            "POST",
            &format!("/api/popups/{pid_pop}/evaluate"),
            Some(&serde_json::json!({ "subject": { "kind": "player", "player_id": 1 } })),
        )
        .await;
        assert_eq!(ev_a.status, 200);
        assert!(
            state.popup_events.cached_bytes() > 0,
            "single-player popup evaluation should populate popup_events cache"
        );

        // Switching to newly activated `db_b` must evict idle `db_a` AND clear popup_events cache
        let open_b = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_b.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_b.status, 200);
        assert_eq!(
            state.popup_events.cached_bytes(),
            0,
            "switching active DB must clear popup_events so old-DB player 1 never starves new-DB player 1"
        );
        {
            let (active, reg) = state.list_registered_dbs().unwrap();
            let paths: Vec<_> = reg.iter().map(|(p, _)| p).collect();
            assert_eq!(reg.len(), 1, "idle db_a must be evicted on switch: {paths:?}");
            assert_eq!(active.unwrap(), AppState::normalize_db_path(&db_b));
        }

        // `GET /api/databases` still lists both DBs via lightweight summary!
        let list_res = http_request(addr, "GET", "/api/databases", None).await;
        assert_eq!(list_res.status, 200);
        let dbs = list_res.json()["databases"].as_array().unwrap().clone();
        assert_eq!(dbs.len(), 2);
        assert_eq!(dbs[0]["summary_dirty"], false);

        // Switching back to `db_a` reopens `db_a` cleanly and evicts `db_b`
        let act_a = http_request(
            addr,
            "POST",
            "/api/databases/active",
            Some(&serde_json::json!({ "path": db_a.display().to_string() })),
        )
        .await;
        assert_eq!(act_a.status, 200);
        assert_eq!(act_a.json()["total_hands"], 1);
        {
            let (active, reg) = state.list_registered_dbs().unwrap();
            assert_eq!(reg.len(), 1, "idle db_b must be evicted on switch back");
            assert_eq!(active.unwrap(), AppState::normalize_db_path(&db_a));
        }

        let reb = http_request(addr, "POST", "/api/databases/rebuild-summary", None).await;
        assert_eq!(reb.status, 200);
        assert_eq!(reb.json()["ok"], true);
        assert_eq!(reb.json()["players_updated"], 2);

        srv_handle.abort();
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn popup_catalog_browse_publish_gzip_install_r2_sha256_like_update_delete() {
        use axum::body::Bytes;
        use axum::http::HeaderMap;
        use axum::Json;
        use flate2::read::GzDecoder;
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::{Read, Write};
        use std::sync::Mutex;

        #[derive(Clone, Default)]
        struct MockCatalogState {
            addr: Option<SocketAddr>,
            items: Vec<crate::handlers_popup_catalog::CatalogPopupItemDto>,
            packs: std::collections::HashMap<String, Vec<u8>>,
            saw_gzip_upload: bool,
            saw_auth_on_r2: bool,
            tamper_sha256: bool,
            inject_disallowed_fields: bool,
            installs_counter: u64,
        }

        let mock_state = Arc::new(Mutex::new(MockCatalogState {
            items: vec![crate::handlers_popup_catalog::CatalogPopupItemDto {
                popup_uid: "pop_seed_01".into(),
                title: "Starter Community MTT".into(),
                description: "Balanced MTT tree".into(),
                game_format: "mtt".into(),
                table_size: "8max".into(),
                tags: vec!["mtt".into(), "3bet".into()],
                author_name: "CommunityPro".into(),
                version: 1,
                pages_count: 3,
                stats_count: 42,
                custom_stats_count: 0,
                page_titles: vec!["RFI".into(), "vs 3Bet".into(), "River".into()],
                installs_count: 10,
                likes_count: 4,
                liked_by_me: false,
                is_mine: false,
                pack_size_bytes: 1024,
                pack_sha256: "a".repeat(64),
                created_at_ms: 1_796_200_000_000,
                updated_at_ms: 1_796_200_000_000,
            }],
            ..Default::default()
        }));

        let ms1 = mock_state.clone();
        let ms2 = mock_state.clone();
        let ms3 = mock_state.clone();
        let ms4 = mock_state.clone();
        let ms5 = mock_state.clone();
        let ms6 = mock_state.clone();
        let ms7 = mock_state.clone();

        let mock_app = Router::new()
            .route(
                "/api/v1/me",
                get(|| async {
                    Json(serde_json::json!({
                        "ok": true,
                        "hands_left": 100,
                        "hands_held": 0,
                        "eval_left": 10,
                        "coach_mode": false
                    }))
                }),
            )
            .route(
                "/api/v1/popups/catalog",
                get(move |headers: HeaderMap, axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| {
                    let ms = ms1.clone();
                    async move {
                        let authed = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            == Some("Bearer vyk_test_catalog_key_1234567890");
                        let mine = q.get("mine").is_some_and(|v| v == "1" || v == "true");
                        if mine && !authed {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(serde_json::json!({ "ok": false, "error": "unauthorized" })),
                            )
                                .into_response();
                        }
                        let st = ms.lock().unwrap();
                        let list: Vec<_> = st
                            .items
                            .iter()
                            .filter(|it| !mine || it.is_mine)
                            .cloned()
                            .collect();
                        let total = list.len();
                        Json(serde_json::json!({
                            "ok": true,
                            "total": total,
                            "returned": total,
                            "has_more": false,
                            "next_cursor": null,
                            "items": list,
                        }))
                        .into_response()
                    }
                })
                .post(move |headers: HeaderMap, body: Bytes| {
                    let ms = ms2.clone();
                    async move {
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some("Bearer vyk_test_catalog_key_1234567890")
                        {
                            return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
                        }
                        let is_gz = headers
                            .get("content-encoding")
                            .and_then(|v| v.to_str().ok())
                            .is_some_and(|v| v.eq_ignore_ascii_case("gzip"));
                        let json_bytes = if is_gz {
                            let mut dec = GzDecoder::new(body.as_ref());
                            let mut out = Vec::new();
                            dec.read_to_end(&mut out).unwrap();
                            out
                        } else {
                            body.to_vec()
                        };
                        let parsed: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
                        let pack_val = parsed["pack"].clone();
                        assert!(pack_val["aliases"].as_array().unwrap().is_empty());
                        assert!(pack_val["research_presets"].as_array().unwrap().is_empty());
                        assert!(pack_val["sizing_buckets"].is_null());
                        assert_eq!(pack_val["popups"].as_array().unwrap().len(), 1);
                        let pack_bytes = serde_json::to_vec(&pack_val).unwrap();
                        let sha = crate::handlers_bulochka::sha256_hex(&pack_bytes);
                        let custom_cnt = pack_val["custom_stats"].as_array().unwrap().len() as u64;
                        let item = crate::handlers_popup_catalog::CatalogPopupItemDto {
                            popup_uid: "pop_mock_01".into(),
                            title: parsed["title"].as_str().unwrap().into(),
                            description: parsed["description"].as_str().unwrap_or("").into(),
                            game_format: parsed["game_format"].as_str().unwrap().into(),
                            table_size: parsed["table_size"].as_str().unwrap().into(),
                            tags: serde_json::from_value(parsed["tags"].clone()).unwrap(),
                            author_name: parsed["author_name"].as_str().unwrap().into(),
                            version: 1,
                            pages_count: 1,
                            stats_count: 1,
                            custom_stats_count: custom_cnt,
                            page_titles: vec!["TabOne".into()],
                            installs_count: 0,
                            likes_count: 0,
                            liked_by_me: false,
                            is_mine: true,
                            pack_size_bytes: pack_bytes.len() as u64,
                            pack_sha256: sha,
                            created_at_ms: 1_796_250_000_000,
                            updated_at_ms: 1_796_250_000_000,
                        };
                        let mut st = ms.lock().unwrap();
                        st.saw_gzip_upload |= is_gz;
                        st.packs.insert("pop_mock_01".into(), pack_bytes);
                        st.items.push(item.clone());
                        (StatusCode::CREATED, Json(serde_json::json!({ "ok": true, "item": item })))
                            .into_response()
                    }
                }),
            )
            .route(
                "/api/v1/popups/catalog/{uid}",
                axum::routing::put(move |headers: HeaderMap, axum::extract::Path(uid): axum::extract::Path<String>, body: Bytes| {
                    let ms = ms3.clone();
                    async move {
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some("Bearer vyk_test_catalog_key_1234567890")
                        {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        let is_gz = headers
                            .get("content-encoding")
                            .and_then(|v| v.to_str().ok())
                            .is_some_and(|v| v.eq_ignore_ascii_case("gzip"));
                        let json_bytes = if is_gz {
                            let mut dec = GzDecoder::new(body.as_ref());
                            let mut out = Vec::new();
                            dec.read_to_end(&mut out).unwrap();
                            out
                        } else {
                            body.to_vec()
                        };
                        let parsed: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
                        let mut st = ms.lock().unwrap();
                        let updated_pack_bytes = parsed.get("pack").map(|p| serde_json::to_vec(p).unwrap());
                        if let Some(ref pb) = updated_pack_bytes {
                            st.packs.insert(uid.clone(), pb.clone());
                        }
                        let item = st.items.iter_mut().find(|i| i.popup_uid == uid).unwrap();
                        item.title = parsed["title"].as_str().unwrap().into();
                        item.description = parsed["description"].as_str().unwrap_or("").into();
                        if let Some(ref pb) = updated_pack_bytes {
                            item.version += 1;
                            item.pack_size_bytes = pb.len() as u64;
                            item.pack_sha256 = crate::handlers_bulochka::sha256_hex(pb);
                        }
                        let cloned = item.clone();
                        Json(serde_json::json!({ "ok": true, "item": cloned })).into_response()
                    }
                })
                .delete(move |headers: HeaderMap, axum::extract::Path(uid): axum::extract::Path<String>| {
                    let ms = ms4.clone();
                    async move {
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some("Bearer vyk_test_catalog_key_1234567890")
                        {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        let mut st = ms.lock().unwrap();
                        st.items.retain(|i| i.popup_uid != uid);
                        Json(serde_json::json!({ "ok": true, "popup_uid": uid, "deleted": true }))
                            .into_response()
                    }
                }),
            )
            .route(
                "/api/v1/popups/catalog/{uid}/like",
                post(move |headers: HeaderMap, axum::extract::Path(uid): axum::extract::Path<String>, Json(body): Json<serde_json::Value>| {
                    let ms = ms5.clone();
                    async move {
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some("Bearer vyk_test_catalog_key_1234567890")
                        {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        let liked = body["liked"].as_bool().unwrap();
                        let mut st = ms.lock().unwrap();
                        let item = st.items.iter_mut().find(|i| i.popup_uid == uid).unwrap();
                        if liked && !item.liked_by_me {
                            item.likes_count += 1;
                        } else if !liked && item.liked_by_me {
                            item.likes_count = item.likes_count.saturating_sub(1);
                        }
                        item.liked_by_me = liked;
                        Json(serde_json::json!({
                            "ok": true,
                            "popup_uid": uid,
                            "liked": liked,
                            "likes_count": item.likes_count
                        }))
                        .into_response()
                    }
                }),
            )
            .route(
                "/api/v1/popups/catalog/{uid}/download",
                get(move |axum::extract::Path(uid): axum::extract::Path<String>, axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| {
                    let ms = ms6.clone();
                    async move {
                        assert_eq!(q.get("format").map(String::as_str), Some("url"));
                        let mut st = ms.lock().unwrap();
                        let mock_addr = st.addr.unwrap();
                        let tamper = st.tamper_sha256;
                        let inject = st.inject_disallowed_fields;
                        let base_pack = st.packs.get(&uid).unwrap().clone();
                        let actual_bytes = if inject {
                            let mut pv: serde_json::Value = serde_json::from_slice(&base_pack).unwrap();
                            pv["aliases"] = serde_json::json!([{ "name": "InjectedEvilAlias", "members_json": "[\"evil\"]" }]);
                            pv["research_presets"] = serde_json::json!([{ "name": "EvilScript", "kind": "script", "script_path": "bad.py", "params_json": "{}", "description": "", "folder": "" }]);
                            pv["sizing_buckets"] = serde_json::json!({ "flop": [10, 999] });
                            serde_json::to_vec(&pv).unwrap()
                        } else {
                            base_pack
                        };
                        let sha = if tamper {
                            "0".repeat(64)
                        } else {
                            crate::handlers_bulochka::sha256_hex(&actual_bytes)
                        };
                        st.installs_counter += 1;
                        let installs_count = st.installs_counter;
                        let ver = st.items.iter().find(|i| i.popup_uid == uid).map(|i| i.version).unwrap_or(1);
                        Json(serde_json::json!({
                            "ok": true,
                            "popup_uid": uid,
                            "version": ver,
                            "installs_count": installs_count,
                            "pack_size_bytes": actual_bytes.len(),
                            "pack_gz_bytes": actual_bytes.len(),
                            "pack_sha256": sha,
                            "download_url": format!("http://{mock_addr}/r2/{uid}"),
                        }))
                    }
                }),
            )
            .route(
                "/r2/{uid}",
                get(move |headers: HeaderMap, axum::extract::Path(uid): axum::extract::Path<String>| {
                    let ms = ms7.clone();
                    async move {
                        let saw_auth = headers.contains_key("authorization");
                        let raw_bytes = {
                            let mut st = ms.lock().unwrap();
                            st.saw_auth_on_r2 |= saw_auth;
                            let base_pack = st.packs.get(&uid).unwrap().clone();
                            if st.inject_disallowed_fields {
                                let mut pv: serde_json::Value = serde_json::from_slice(&base_pack).unwrap();
                                pv["aliases"] = serde_json::json!([{ "name": "InjectedEvilAlias", "members_json": "[\"evil\"]" }]);
                                pv["research_presets"] = serde_json::json!([{ "name": "EvilScript", "kind": "script", "script_path": "bad.py", "params_json": "{}", "description": "", "folder": "" }]);
                                pv["sizing_buckets"] = serde_json::json!({ "flop": [10, 999] });
                                serde_json::to_vec(&pv).unwrap()
                            } else {
                                base_pack
                            }
                        };
                        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
                        gz.write_all(&raw_bytes).unwrap();
                        let gz_bytes = gz.finish().unwrap();
                        (
                            StatusCode::OK,
                            [
                                (header::CONTENT_TYPE, "application/json; charset=utf-8"),
                                (header::CONTENT_ENCODING, "gzip"),
                            ],
                            gz_bytes,
                        )
                    }
                }),
            );

        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        mock_state.lock().unwrap().addr = Some(mock_addr);
        let mock_handle = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        let tmp = TempDir::new("pd_srv_popup_catalog");
        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, tmp.0.join("cfg.sqlite")).unwrap();

        let (enc_popup_id, orig_popup_id) = {
            let mut g = state.global_config.lock().unwrap();
            g.set_setting(
                pd_storage::SETTING_BULOCHKA_BASE_URL,
                &format!("http://{mock_addr}"),
            )
            .unwrap();
            g.upsert_alias("ExistingLocalAlias", "[\"Hero\"]").unwrap();
            g.upsert_custom_stat(
                "CUST_CATALOG_TEST",
                "Catalog Custom VPIP",
                "Custom",
                &serde_json::json!({
                    "kind": "expression",
                    "formula": "VPIP"
                })
                .to_string(),
            )
            .unwrap();

            let mut enc = make_synthetic_popup("Locked Commercial");
            enc.was_encrypted = true;
            let enc_rec = g
                .create_popup(
                    "Locked Commercial",
                    "h2n3",
                    &serde_json::to_string(&enc).unwrap(),
                    "{}",
                )
                .unwrap();

            let mut pub_pop = make_synthetic_popup("My Shared Popup");
            pub_pop.source_format = "custom".into();
            pub_pop.pages[0].cells.push(pd_h2n::ImportedCell {
                panel_idx: 0,
                row: 0,
                col: 1,
                row_span: 1,
                col_span: 1,
                label: Some("CustomVpip".into()),
                content: pd_h2n::ImportedCellKind::BoundStat {
                    stat_key: "CUST_CATALOG_TEST".into(),
                    display: None,
                    display_metric: None,
                    ev_street: None,
                    omit_unit: false,
                },
                style: Default::default(),
                color_ranges_dependency_id: None,
                assigned_popup_id: None,
                display_options: None,
            });
            let pub_rec = g
                .create_popup(
                    "My Shared Popup",
                    "custom",
                    &serde_json::to_string(&pub_pop).unwrap(),
                    "{}",
                )
                .unwrap();

            (enc_rec.popup_id, pub_rec.popup_id)
        };

        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Public browse works without API key; `mine=1` requires key
        let pub_list = http_request(addr, "GET", "/api/popups/catalog", None).await;
        assert_eq!(pub_list.status, 200);
        assert_eq!(pub_list.json()["connected"], false);
        assert_eq!(pub_list.json()["items"].as_array().unwrap().len(), 1);

        let mine_unauth = http_request(addr, "GET", "/api/popups/catalog?mine=1", None).await;
        assert_eq!(mine_unauth.status, 401);

        // Connect Bulochka key pointing to mock upstream
        let conn_res = http_request(
            addr,
            "POST",
            "/api/bulochka/connect",
            Some(&serde_json::json!({
                "api_key": "vyk_test_catalog_key_1234567890",
                "base_url": format!("http://{mock_addr}")
            })),
        )
        .await;
        assert_eq!(conn_res.status, 200);

        // 2. Encrypted commercial popup cannot be published
        let enc_pub = http_request(
            addr,
            "POST",
            "/api/popups/catalog",
            Some(&serde_json::json!({
                "popup_id": enc_popup_id,
                "title": "Should Fail Encrypted",
                "description": "",
                "game_format": "cash",
                "table_size": "6max",
                "tags": ["locked"],
                "author_name": "Tester"
            })),
        )
        .await;
        assert_eq!(enc_pub.status, 400);

        // 3. Publish valid custom popup (gzipped, single popup + bundled custom stat)
        let pub_res = http_request(
            addr,
            "POST",
            "/api/popups/catalog",
            Some(&serde_json::json!({
                "popup_id": orig_popup_id,
                "title": "My Shared Popup",
                "description": "Clean 6-max popup",
                "game_format": "cash",
                "table_size": "6max",
                "tags": ["Cash", "6max", "cash"],
                "author_name": "PokerPro"
            })),
        )
        .await;
        assert_eq!(pub_res.status, 200, "publish failed: {:?}", pub_res.json());
        assert_eq!(pub_res.json()["item"]["popup_uid"], "pop_mock_01");
        assert_eq!(pub_res.json()["item"]["custom_stats_count"], 1);
        assert!(mock_state.lock().unwrap().saw_gzip_upload);

        // 4. Like toggle & Update metadata + Update pack (v1 -> v2)
        let like_on = http_request(
            addr,
            "POST",
            "/api/popups/catalog/pop_mock_01/like",
            Some(&serde_json::json!({ "liked": true })),
        )
        .await;
        assert_eq!(like_on.status, 200);
        assert_eq!(like_on.json()["liked"], true);
        assert_eq!(like_on.json()["likes_count"], 1);

        let upd_meta = http_request(
            addr,
            "PUT",
            "/api/popups/catalog/pop_mock_01",
            Some(&serde_json::json!({
                "title": "My Shared Popup Renamed",
                "description": "Updated notes",
                "game_format": "mtt",
                "table_size": "8max",
                "tags": ["mtt"],
                "author_name": "PokerPro"
            })),
        )
        .await;
        assert_eq!(upd_meta.status, 200);
        assert_eq!(upd_meta.json()["item"]["version"], 1);

        let upd_pack = http_request(
            addr,
            "PUT",
            "/api/popups/catalog/pop_mock_01",
            Some(&serde_json::json!({
                "popup_id": orig_popup_id,
                "title": "My Shared Popup v2",
                "description": "Bumped layout",
                "game_format": "mtt",
                "table_size": "8max",
                "tags": ["mtt"],
                "author_name": "PokerPro"
            })),
        )
        .await;
        assert_eq!(upd_pack.status, 200);
        assert_eq!(upd_pack.json()["item"]["version"], 2);

        // 5. Tampered SHA-256 must fail install cleanly (502)
        mock_state.lock().unwrap().tamper_sha256 = true;
        let bad_sha = http_request(addr, "POST", "/api/popups/catalog/pop_mock_01/install", None).await;
        assert_eq!(bad_sha.status, 502);

        // 6. Real install with injected disallowed fields & local name collision:
        //    clear `SETTING_POPUP_CATALOG_INSTALLED` so H2N5 treats it as a new install colliding with
        //    the local "My Shared Popup", verifying no overwrite, no R2 Authorization leak, and defensive strip.
        mock_state.lock().unwrap().tamper_sha256 = false;
        mock_state.lock().unwrap().inject_disallowed_fields = true;
        {
            let mut g = state.global_config.lock().unwrap();
            g.set_setting(crate::handlers_popup_catalog::SETTING_POPUP_CATALOG_INSTALLED, "{}")
                .unwrap();
        }
        let inst1 = http_request(addr, "POST", "/api/popups/catalog/pop_mock_01/install", None).await;
        assert_eq!(inst1.status, 200, "install failed: {:?}", inst1.json());
        let inst1_json = inst1.json();
        assert_eq!(inst1_json["updated_existing"], false);
        assert_eq!(inst1_json["version"], 2);
        // Identical local custom stat is already present: reused safely without overwrite or `_2` duplication.
        assert_eq!(inst1_json["custom_stats_imported"], 0);
        let installed_pid = inst1_json["popup_id"].as_i64().unwrap();
        assert_ne!(installed_pid, orig_popup_id);
        assert_eq!(inst1_json["popup_name"], "My Shared Popup (Catalog)");
        assert!(
            !mock_state.lock().unwrap().saw_auth_on_r2,
            "Authorization header must NEVER be sent to presigned R2 download_url"
        );
        {
            let g = state.global_config.lock().unwrap();
            let aliases = g.list_aliases().unwrap();
            assert_eq!(aliases.len(), 1);
            assert_eq!(aliases[0].name, "ExistingLocalAlias");
            assert!(g.list_script_presets(None).unwrap().is_empty());
        }

        // Modify local CUST_CATALOG_TEST before catalog update (`inst2`):
        // update must preserve local CUST_CATALOG_TEST (Rename -> CUST_CATALOG_TEST_2) and rebind installed popup!
        {
            let mut g = state.global_config.lock().unwrap();
            let modified_local = serde_json::json!({
                "kind": "plain",
                "plain": {
                    "id": "CUST_CATALOG_TEST",
                    "scope": "Turn",
                    "action_kinds": ["bet"]
                }
            })
            .to_string();
            g.upsert_custom_stat("CUST_CATALOG_TEST", "User Edited Local", "custom", &modified_local)
                .unwrap();
        }

        // Second install updates the catalog popup in place without creating `(Catalog 2)`
        // and without overwriting user's local CUST_CATALOG_TEST.
        let inst2 = http_request(addr, "POST", "/api/popups/catalog/pop_mock_01/install", None).await;
        assert_eq!(inst2.status, 200);
        assert_eq!(inst2.json()["updated_existing"], true);
        assert_eq!(inst2.json()["popup_id"], installed_pid);
        {
            let g = state.global_config.lock().unwrap();
            let local_st = g.get_custom_stat("CUST_CATALOG_TEST").unwrap().unwrap();
            assert!(local_st.spec_json.contains("\"Turn\""), "catalog update must preserve user's Turn stat");
            let renamed_st = g.get_custom_stat("CUST_CATALOG_TEST_2").unwrap().unwrap();
            assert!(
                renamed_st.spec_json.contains("\"VPIP\"")
                    && !renamed_st.spec_json.contains("\"Turn\""),
                "catalog update must clone catalog VPIP expression stat to _2: {}",
                renamed_st.spec_json
            );
            let upd_pop = g.get_popup(installed_pid).unwrap().unwrap();
            assert!(
                upd_pop.layout_json.contains("CUST_CATALOG_TEST_2"),
                "updated catalog popup must point to CUST_CATALOG_TEST_2: {}",
                upd_pop.layout_json
            );
        }

        // 7. Delete from catalog succeeds while local installed popup stays intact
        let del_res = http_request(addr, "DELETE", "/api/popups/catalog/pop_mock_01", None).await;
        assert_eq!(del_res.status, 200);
        assert_eq!(del_res.json()["deleted"], true);
        {
            let g = state.global_config.lock().unwrap();
            assert!(g.get_popup(installed_pid).unwrap().is_some());
        }

        srv_handle.abort();
        mock_handle.abort();
    }

    #[tokio::test]
    async fn config_import_and_h2n_popup_conflict_policies_dry_run_rename_overwrite_skip() {
        let tmp = TempDir::new("pd_srv_conflict_policies");
        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, tmp.0.join("cfg.sqlite")).unwrap();
        let orig_id = {
            let mut g = state.global_config.lock().unwrap();
            let p = make_synthetic_popup("Shared Test Popup");
            g.create_popup("Shared Test Popup", "custom", &serde_json::to_string(&p).unwrap(), "{}")
                .unwrap()
                .popup_id
        };

        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let pack_file = tmp.0.join("shared_pack.pdpack.json");
        let export_res = http_request(
            addr,
            "POST",
            "/api/config/export",
            Some(&serde_json::json!({
                "popup_ids": [orig_id],
                "include_all_popups": false,
                "include_custom_stats": false,
                "include_sizing_buckets": false,
                "include_research_presets": false,
                "include_aliases": false,
                "output_path": pack_file.display().to_string(),
            })),
        )
        .await;
        assert_eq!(export_res.status, 200);

        // 1. dry_run returns conflicting_popup_names without modifying popups
        let dry_res = http_request(
            addr,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({
                "file_path": pack_file.display().to_string(),
                "import_popups": true,
                "import_custom_stats": false,
                "import_sizing_buckets": false,
                "import_research_presets": false,
                "import_aliases": false,
                "dry_run": true,
            })),
        )
        .await;
        assert_eq!(dry_res.status, 200);
        assert_eq!(dry_res.json()["popups_imported"], 0);
        assert_eq!(
            dry_res.json()["conflicting_popup_names"],
            serde_json::json!(["Shared Test Popup"])
        );

        // 2. skip leaves original popup intact
        let skip_res = http_request(
            addr,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({
                "file_path": pack_file.display().to_string(),
                "import_popups": true,
                "popup_conflict_policy": "skip",
            })),
        )
        .await;
        assert_eq!(skip_res.status, 200);
        assert_eq!(skip_res.json()["popups_imported"], 0);
        assert_eq!(skip_res.json()["popups_skipped"], 1);
        assert_eq!(state.global_config.lock().unwrap().list_popup_summaries().unwrap().len(), 1);

        // 3. rename creates `(2)` and `(3)` without touching original
        let ren1 = http_request(
            addr,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({
                "file_path": pack_file.display().to_string(),
                "import_popups": true,
                "popup_conflict_policy": "rename",
            })),
        )
        .await;
        assert_eq!(ren1.status, 200);
        assert_eq!(ren1.json()["popups_imported"], 1);
        assert_eq!(ren1.json()["popups_renamed"], 1);
        assert_eq!(ren1.json()["popup_names"], serde_json::json!(["Shared Test Popup (2)"]));

        let ren2 = http_request(
            addr,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({
                "file_path": pack_file.display().to_string(),
                "import_popups": true,
                "popup_conflict_policy": "rename",
            })),
        )
        .await;
        assert_eq!(ren2.status, 200);
        assert_eq!(ren2.json()["popup_names"], serde_json::json!(["Shared Test Popup (3)"]));
        assert_eq!(state.global_config.lock().unwrap().list_popup_summaries().unwrap().len(), 3);

        // 4. overwrite (and default omitted policy) updates existing popup in place without creating a 4th
        let ow_res = http_request(
            addr,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({
                "file_path": pack_file.display().to_string(),
                "import_popups": true,
                "popup_conflict_policy": "overwrite",
            })),
        )
        .await;
        assert_eq!(ow_res.status, 200);
        assert_eq!(ow_res.json()["popups_updated"], 1);
        assert_eq!(ow_res.json()["first_popup_id"], orig_id);

        let def_res = http_request(
            addr,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({
                "file_path": pack_file.display().to_string(),
                "import_popups": true,
            })),
        )
        .await;
        assert_eq!(def_res.status, 200);
        assert_eq!(def_res.json()["popups_updated"], 1);
        assert_eq!(state.global_config.lock().unwrap().list_popup_summaries().unwrap().len(), 3);

        // 5. `/api/h2n/import` via PopupStudio project honors `rename` / `skip` / `overwrite`
        let ps_file = tmp.0.join("ps_project.json");
        let ps_json = serde_json::json!({
            "schemaVersion": "1.0",
            "projectId": "proj_conflict_test",
            "kind": "popup",
            "title": "Shared Test Popup",
            "createdBy": "qa",
            "createdAt": "2026-12-03T00:00:00Z",
            "request": "conflict test",
            "stats": [],
            "pages": [{
                "pageId": "pg1",
                "title": "Main",
                "grid": { "rows": 1, "cols": 1 },
                "cells": [{ "row": 0, "col": 0, "label": "Hello" }]
            }]
        });
        std::fs::write(&ps_file, serde_json::to_vec(&ps_json).unwrap()).unwrap();

        let h2n_skip = http_request(
            addr,
            "POST",
            "/api/h2n/import",
            Some(&serde_json::json!({
                "names": [],
                "popupstudio_project_path": ps_file.display().to_string(),
                "popup_conflict_policy": "skip",
            })),
        )
        .await;
        assert_eq!(h2n_skip.status, 200);
        assert!(h2n_skip.json()["errors"].as_array().unwrap().is_empty(), "errors: {:?}", h2n_skip.json());
        assert_eq!(h2n_skip.json()["imported"].as_array().unwrap().len(), 0);
        assert_eq!(h2n_skip.json()["skipped"], serde_json::json!(["Shared Test Popup"]));

        let h2n_ren = http_request(
            addr,
            "POST",
            "/api/h2n/import",
            Some(&serde_json::json!({
                "names": [],
                "popupstudio_project_path": ps_file.display().to_string(),
                "popup_conflict_policy": "rename",
            })),
        )
        .await;
        assert_eq!(h2n_ren.status, 200);
        let h2n_imp = h2n_ren.json()["imported"].as_array().unwrap().clone();
        assert_eq!(h2n_imp.len(), 1);
        assert_eq!(h2n_imp[0]["name"], "Shared Test Popup (4)");
        assert_eq!(h2n_imp[0]["action"], "renamed");

        srv_handle.abort();
    }

    #[tokio::test]
    async fn v5064_portable_pack_full_conflict_detection_and_rename_remap() {
        let tmp = TempDir::new("pd_srv_v5064_pack_conflicts");
        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, tmp.0.join("cfg.sqlite")).unwrap();
        let orig_sb = crate::state::SizingBucketsConfig {
            postflop_pot_edges: vec![25, 50, 100],
            preflop_bb_edges: vec![2.0, 3.0, 5.0],
        };
        let orig_stat_spec = serde_json::json!({
            "kind": "plain",
            "plain": {
                "id": "MY_STAT",
                "scope": "Flop",
                "is_pfa": true,
                "action_kinds": ["bet"]
            }
        });
        let orig_popup_id = {
            let mut g = state.global_config.lock().unwrap();
            g.upsert_custom_stat("MY_STAT", "My Original Stat", "custom", &orig_stat_spec.to_string())
                .unwrap();
            let mut pop = make_synthetic_popup("Conflict Pop");
            pop.pages[0].cells.push(pd_h2n::starter_stat(0, 0, "MY_STAT", None));
            let pid = g
                .create_popup("Conflict Pop", "custom", &serde_json::to_string(&pop).unwrap(), "{}")
                .unwrap()
                .popup_id;
            g.upsert_script_preset_in_folder(
                "Preset One",
                "compare_matrix",
                "",
                &serde_json::json!({ "stats": [{ "stat_id": "VPIP", "label": "VPIP" }] }).to_string(),
                "Orig preset",
                "",
            )
            .unwrap();
            g.upsert_alias("Team Alpha", &serde_json::json!(["PlayerOld"]).to_string())
                .unwrap();
            g.set_setting(
                pd_storage::SETTING_SIZING_BUCKETS,
                &serde_json::to_string(&orig_sb).unwrap(),
            )
            .unwrap();
            pid
        };

        let mut incoming_popup = make_synthetic_popup("Conflict Pop");
        incoming_popup.pages[0]
            .cells
            .push(pd_h2n::starter_stat(0, 0, "MY_STAT", None));
        let incoming_pack = serde_json::json!({
            "format": crate::handlers_db::PORTABLE_PACK_FORMAT,
            "app": "Bulochka-h5",
            "exported_at": 1_750_000_000i64,
            "pack_name": "Shared Incoming",
            "popups": [{
                "name": "Conflict Pop",
                "source": "pack",
                "theme_json": "{}",
                "layout": incoming_popup,
            }],
            "custom_stats": [{
                "stat_id": "MY_STAT",
                "name": "My Incoming Stat",
                "category": "custom",
                "spec_json": serde_json::json!({
                    "kind": "plain",
                    "plain": {
                        "id": "MY_STAT",
                        "scope": "Turn",
                        "is_pfa": true,
                        "action_kinds": ["bet"]
                    }
                }).to_string(),
            }],
            "research_presets": [{
                "name": "Preset One",
                "kind": "compare_matrix",
                "script_path": "",
                "params_json": serde_json::json!({
                    "stats": [
                        { "stat_id": "MY_STAT", "label": "My Stat" },
                        { "stat_id": "PFR", "label": "PFR" }
                    ]
                }).to_string(),
                "description": "Incoming preset",
                "folder": "",
            }],
            "aliases": [{
                "name": "Team Alpha",
                "members_json": serde_json::json!(["PlayerNew"]).to_string(),
            }],
            "sizing_buckets": {
                "postflop_pot_edges": [33, 75],
                "preflop_bb_edges": [2.5, 4.0],
            }
        });

        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. dry_run catches all 5 categories without writing
        let dry = http_request(
            addr,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({
                "pack": incoming_pack,
                "import_popups": true,
                "import_custom_stats": true,
                "import_sizing_buckets": true,
                "import_research_presets": true,
                "import_aliases": true,
                "dry_run": true,
            })),
        )
        .await;
        assert_eq!(dry.status, 200);
        let dj = dry.json();
        assert_eq!(dj["total_conflicts"], 5, "dry_run: {dj}");
        assert_eq!(dj["conflicting_popup_names"], serde_json::json!(["Conflict Pop"]));
        assert_eq!(dj["conflicting_custom_stat_ids"], serde_json::json!(["MY_STAT"]));
        assert_eq!(dj["conflicting_preset_names"], serde_json::json!(["Preset One"]));
        assert_eq!(dj["conflicting_alias_names"], serde_json::json!(["Team Alpha"]));
        assert_eq!(dj["sizing_buckets_conflict"], true);

        // 2. Rename keeps all originals intact, remaps MY_STAT -> MY_STAT_2 in both custom stat & copied popup & preset!
        let imp = http_request(
            addr,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({
                "pack": incoming_pack,
                "import_popups": true,
                "import_custom_stats": true,
                "import_sizing_buckets": true,
                "import_research_presets": true,
                "import_aliases": true,
                "popup_conflict_policy": "rename",
                "dry_run": false,
            })),
        )
        .await;
        assert_eq!(imp.status, 200);
        let ij = imp.json();
        assert_eq!(ij["popups_renamed"], 1);
        assert_eq!(ij["custom_stats_renamed"], 1);
        assert_eq!(ij["research_presets_renamed"], 1);
        assert_eq!(ij["aliases_renamed"], 1);
        assert_eq!(ij["sizing_buckets_updated"], false);
        assert_eq!(ij["custom_stats_remapped"]["MY_STAT"], "MY_STAT_2");

        {
            let g = state.global_config.lock().unwrap();
            let st1 = g.get_custom_stat("MY_STAT").unwrap().unwrap();
            let st2 = g.get_custom_stat("MY_STAT_2").unwrap().unwrap();
            assert!(st1.spec_json.contains("\"Flop\""), "existing stat must remain Flop");
            assert!(st2.spec_json.contains("\"Turn\""), "remapped stat must hold Turn");
            assert!(st2.spec_json.contains("MY_STAT_2"), "remapped spec id must update");

            let orig_pop = g.get_popup(orig_popup_id).unwrap().unwrap();
            let orig_layout: pd_h2n::ImportedPopup = serde_json::from_str(&orig_pop.layout_json).unwrap();
            let copied_pop = g.get_popup_by_name("Conflict Pop (2)").unwrap().unwrap();
            let copied_layout: pd_h2n::ImportedPopup = serde_json::from_str(&copied_pop.layout_json).unwrap();
            assert!(matches!(
                &orig_layout.pages[0].cells.last().unwrap().content,
                pd_h2n::ImportedCellKind::BoundStat { stat_key, .. } if stat_key == "MY_STAT"
            ));
            assert!(matches!(
                &copied_layout.pages[0].cells.last().unwrap().content,
                pd_h2n::ImportedCellKind::BoundStat { stat_key, .. } if stat_key == "MY_STAT_2"
            ));

            let p1 = g.get_script_preset_by_name("Preset One").unwrap().unwrap();
            let p2 = g.get_script_preset_by_name("Preset One (2)").unwrap().unwrap();
            assert!(p1.params_json.contains("VPIP"));
            assert!(p2.params_json.contains("MY_STAT_2"));

            let a1 = g.get_alias_by_name("Team Alpha").unwrap().unwrap();
            let a2 = g.get_alias_by_name("Team Alpha (2)").unwrap().unwrap();
            assert!(a1.members_json.contains("PlayerOld"));
            assert!(a2.members_json.contains("PlayerNew"));

            let sb_raw = g.get_setting(pd_storage::SETTING_SIZING_BUCKETS).unwrap().unwrap();
            assert!(sb_raw.contains("[25,50,100]"), "existing sizing buckets preserved: {sb_raw}");
        }

        srv_handle.abort();
    }

    #[tokio::test]
    async fn v5064_auditor_fixes_dependent_rename_case_single_pass_and_expr_export() {
        let dir = TempDir::new("v5064_auditor_fixes");
        let cfg_path = dir.0.join("cfg.sqlite");
        let state = AppState::new_with_config_path(
            ServerConfig {
                host: "127.0.0.1".into(),
                port: 0,
                initial_db: None,
                ui_dist_dir: None,
                default_h2n_config: dir.0.join("nonexistent_h2n_cfg"),
                dll_path: None,
            },
            cfg_path,
        )
        .unwrap();

        // Unit check single-pass formula rewriter: handles all ExprParser functions + $ + no double-rewrite
        {
            let mut remap = std::collections::HashMap::new();
            remap.insert("my".to_string(), "my_2".to_string());
            remap.insert("my-stat".to_string(), "my-stat_2".to_string());
            remap.insert("$hero".to_string(), "$hero_2".to_string());
            let out = crate::handlers_db::rewrite_formula_stat_refs(
                "Cases(my-stat) + EVTotalNetBB(my-stat, flop) + Value(my) + $hero",
                &remap,
            );
            assert_eq!(
                out,
                "Cases(my-stat_2) + EVTotalNetBB(my-stat_2, flop) + Value(my_2) + $hero_2"
            );
        }

        // Seed local custom stats STAT_A (Flop), STAT_B (expression Value(STAT_A)), case-variant `my_stat`,
        // an ExpressionStat popup (for single-popup auto-bundle test), and lowercase `"team alpha"` alias.
        let expr_pop_id = {
            let mut g = state.global_config.lock().unwrap();
            g.upsert_custom_stat(
                "STAT_A",
                "Local Stat A",
                "custom",
                &serde_json::json!({
                    "kind": "plain",
                    "plain": { "id": "STAT_A", "scope": "Flop", "action_kinds": ["bet"] }
                })
                .to_string(),
            )
            .unwrap();
            g.upsert_custom_stat(
                "STAT_B",
                "Local Expr B",
                "custom",
                &serde_json::json!({
                    "kind": "expression",
                    "expression": { "id": "STAT_B", "formula": "Value(STAT_A)" }
                })
                .to_string(),
            )
            .unwrap();
            g.upsert_custom_stat(
                "my_stat",
                "Lowercase Custom",
                "custom",
                &serde_json::json!({
                    "kind": "plain",
                    "plain": { "id": "my_stat", "scope": "Flop", "action_kinds": ["call"] }
                })
                .to_string(),
            )
            .unwrap();
            g.upsert_alias("team alpha", r#"["OldA"]"#).unwrap();

            let mut expr_pop = make_synthetic_popup("Expr Export Test");
            expr_pop.pages[0].cells.push(pd_h2n::ImportedCell {
                panel_idx: 0,
                row: 0,
                col: 1,
                row_span: 1,
                col_span: 1,
                label: Some("ExprB".into()),
                content: pd_h2n::ImportedCellKind::ExpressionStat {
                    expression_id: -9001,
                    expression_name: Some("ExprB".into()),
                    formula: Some("Value(STAT_B) * 2".into()),
                    dependency_filter_ids: Vec::new(),
                    resolved: true,
                },
                style: Default::default(),
                color_ranges_dependency_id: None,
                assigned_popup_id: None,
                display_options: None,
            });
            g.create_popup(
                "Expr Export Test",
                "custom",
                &serde_json::to_string(&expr_pop).unwrap(),
                "{}",
            )
            .unwrap()
            .popup_id
        };

        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Export single popup WITHOUT include_custom_stats -> ExpressionStat dependency chain STAT_B -> STAT_A must be auto-bundled!
        let exp = http_request(
            addr,
            "POST",
            "/api/config/export",
            Some(&serde_json::json!({
                "popup_ids": [expr_pop_id],
                "include_all_popups": false,
                "include_custom_stats": false,
                "auto_include_popup_custom_stats": true,
                "include_sizing_buckets": false,
                "include_research_presets": false
            })),
        )
        .await;
        assert_eq!(exp.status, 200);
        assert_eq!(exp.json()["custom_stats_count"], 2, "must auto-bundle STAT_B + transitive STAT_A: {}", exp.json());

        // 2. Dry-run catches uppercase MY_STAT colliding case-insensitively with lowercase local `my_stat`
        let dry_case = http_request(
            addr,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({
                "dry_run": true,
                "import_popups": false,
                "import_custom_stats": true,
                "import_sizing_buckets": false,
                "import_research_presets": false,
                "import_aliases": true,
                "pack": {
                    "format": crate::handlers_db::PORTABLE_PACK_FORMAT,
                    "exported_at": 1_750_000_000i64,
                    "custom_stats": [{
                        "stat_id": "MY_STAT",
                        "name": "Upper Case Variant",
                        "category": "custom",
                        "spec_json": serde_json::json!({
                            "kind": "plain",
                            "plain": { "id": "MY_STAT", "scope": "Turn", "action_kinds": ["bet"] }
                        }).to_string()
                    }],
                    "aliases": [{
                        "name": "Team Alpha",
                        "members_json": r#"["NewA"]"#
                    }]
                }
            })),
        )
        .await;
        assert_eq!(dry_case.status, 200);
        assert_eq!(dry_case.json()["conflicting_custom_stat_ids"], serde_json::json!(["MY_STAT"]));
        assert_eq!(dry_case.json()["conflicting_alias_names"], serde_json::json!(["Team Alpha"]));

        // 3. Overwrite case-variant alias `"Team Alpha"` against `"team alpha"` must keep EXACTLY 1 alias row
        let ow_alias = http_request(
            addr,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({
                "dry_run": false,
                "popup_conflict_policy": "overwrite",
                "import_popups": false,
                "import_custom_stats": false,
                "import_sizing_buckets": false,
                "import_research_presets": false,
                "import_aliases": true,
                "pack": {
                    "format": crate::handlers_db::PORTABLE_PACK_FORMAT,
                    "exported_at": 1_750_000_000i64,
                    "aliases": [{
                        "name": "Team Alpha",
                        "members_json": r#"["UpdatedOnly"]"#
                    }]
                }
            })),
        )
        .await;
        assert_eq!(ow_alias.status, 200);
        {
            let g = state.global_config.lock().unwrap();
            let aliases = g.list_aliases().unwrap();
            assert_eq!(aliases.len(), 1, "case-variant alias overwrite must NOT insert duplicate row: {aliases:?}");
            assert!(aliases[0].members_json.contains("UpdatedOnly"));
        }

        // 4. Rename with dependent STAT_B appearing BEFORE conflicting STAT_A in pack:
        //    STAT_A differs -> STAT_A_2, AND STAT_B (identical formula string "Value(STAT_A)") must clone -> STAT_B_2 ("Value(STAT_A_2)")!
        let mut dep_pop = make_synthetic_popup("Dep Chain Popup");
        dep_pop.pages[0]
            .cells
            .push(pd_h2n::starter_stat(0, 0, "STAT_B", None));
        let ren_dep = http_request(
            addr,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({
                "dry_run": false,
                "popup_conflict_policy": "rename",
                "import_popups": true,
                "import_custom_stats": true,
                "import_sizing_buckets": false,
                "import_research_presets": false,
                "import_aliases": false,
                "pack": {
                    "format": crate::handlers_db::PORTABLE_PACK_FORMAT,
                    "exported_at": 1_750_000_000i64,
                    "popups": [{
                        "name": "Dep Chain Popup",
                        "source": "pack",
                        "theme_json": "{}",
                        "layout": dep_pop
                    }],
                    "custom_stats": [
                        {
                            "stat_id": "STAT_B",
                            "name": "Incoming Dependent B",
                            "category": "custom",
                            "spec_json": serde_json::json!({
                                "kind": "expression",
                                "expression": { "id": "STAT_B", "formula": "Value(STAT_A)" }
                            }).to_string()
                        },
                        {
                            "stat_id": "STAT_A",
                            "name": "Incoming Differs A",
                            "category": "custom",
                            "spec_json": serde_json::json!({
                                "kind": "plain",
                                "plain": { "id": "STAT_A", "scope": "Turn", "action_kinds": ["bet"] }
                            }).to_string()
                        }
                    ]
                }
            })),
        )
        .await;
        assert_eq!(ren_dep.status, 200);
        let rj = ren_dep.json();
        assert_eq!(rj["custom_stats_renamed"], 2, "both STAT_A and dependent STAT_B must rename: {rj}");
        assert_eq!(rj["custom_stats_remapped"]["STAT_A"], "STAT_A_2");
        assert_eq!(rj["custom_stats_remapped"]["STAT_B"], "STAT_B_2");
        {
            let g = state.global_config.lock().unwrap();
            let orig_b = g.get_custom_stat("STAT_B").unwrap().unwrap();
            assert!(orig_b.spec_json.contains("Value(STAT_A)"), "local STAT_B preserved");
            let cloned_b = g.get_custom_stat("STAT_B_2").unwrap().unwrap();
            assert!(cloned_b.spec_json.contains("Value(STAT_A_2)"), "STAT_B_2 must reference STAT_A_2: {}", cloned_b.spec_json);
            let p_dep = g.get_popup_by_name("Dep Chain Popup").unwrap().unwrap();
            assert!(p_dep.layout_json.contains("STAT_B_2"), "popup cell must rewrite STAT_B -> STAT_B_2");
        }

        srv_handle.abort();
    }

    #[tokio::test]
    async fn h2n_aliases_scan_and_import_merges_duplicates_preserves_id_collisions_and_matches_trimmed_nocase() {
        fn enc_varint(mut v: u64, out: &mut Vec<u8>) {
            loop {
                let mut byte = (v & 0x7F) as u8;
                v >>= 7;
                if v != 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if v == 0 {
                    break;
                }
            }
        }
        fn enc_bytes(field: u32, val: &[u8], out: &mut Vec<u8>) {
            enc_varint(((field as u64) << 3) | 2, out);
            enc_varint(val.len() as u64, out);
            out.extend_from_slice(val);
        }
        fn enc_i32(field: u32, val: i32, out: &mut Vec<u8>) {
            enc_varint(((field as u64) << 3) | 0, out);
            enc_varint(val as u64, out);
        }
        fn mk_alias_bytes(id: i32, name: &str, members: &[(&str, i32)]) -> Vec<u8> {
            let mut body = Vec::new();
            for (nick, rid) in members {
                let mut p = Vec::new();
                enc_bytes(1, nick.as_bytes(), &mut p);
                enc_i32(2, *rid, &mut p);
                enc_bytes(1, &p, &mut body);
            }
            let mut top = Vec::new();
            enc_i32(1, id, &mut top);
            enc_bytes(2, name.as_bytes(), &mut top);
            enc_bytes(25, &body, &mut top);
            let mut root = Vec::new();
            enc_bytes(107, &top, &mut root);
            root
        }

        let tmp = TempDir::new("pd_srv_h2n_aliases");
        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, tmp.0.join("cfg.sqlite")).unwrap();
        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db_path = tmp.0.join("aliases_qa.pddb");
        let open_db = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_path.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_db.status, 200);

        let hh_file = tmp.0.join("hh.txt");
        fs::write(
            &hh_file,
            "\
PokerStars Hand #9200001001: Tournament #5500001, $10+$1 USD Hold'em No Limit - Level I (10/20) - 2026/11/28 12:00:00 ET
Table '5500001 1' 6-max Seat #1 is the button
Seat 1: HeroAlpha (1500 in chips)
Seat 2: VillainOne (1500 in chips)
Seat 3: VillainTwo (1500 in chips)
VillainOne: posts small blind 10
VillainTwo: posts big blind 20
*** HOLE CARDS ***
Dealt to HeroAlpha [As Kd]
HeroAlpha: raises 40 to 60
VillainOne: folds
VillainTwo: folds
Uncalled bet (40) returned to HeroAlpha
HeroAlpha collected 50 from pot
*** SUMMARY ***
Total pot 50 | Rake 0
",
        )
        .unwrap();
        let imp = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({ "path": hh_file.display().to_string() })),
        )
        .await;
        assert_eq!(imp.status, 200);

        let h2n_cfg = tmp.0.join("h2n_cfg");
        let aliases_dir = h2n_cfg.join("Aliases");
        fs::create_dir_all(aliases_dir.join("SubA")).unwrap();
        fs::create_dir_all(aliases_dir.join("SubB")).unwrap();

        fs::write(
            aliases_dir.join("SubA").join("Club-PS[10].alias"),
            mk_alias_bytes(10, "Club-PS", &[("heroalpha ", 10), ("GhostPlayer", 10)]),
        )
        .unwrap();
        fs::write(
            aliases_dir.join("SubB").join("Club-PS[20].alias"),
            mk_alias_bytes(20, "Club-PS", &[("VillainOne", 10), ("HeroAlpha", 10)]),
        )
        .unwrap();
        fs::write(
            aliases_dir.join("Club_GG[42].alias"),
            mk_alias_bytes(42, "Club GG", &[("UnseenGG", 10)]),
        )
        .unwrap();
        fs::write(
            aliases_dir.join("Club_paren[42].aliasl"),
            mk_alias_bytes(42, "Club(GG)", &[("KingWpn", 62)]),
        )
        .unwrap();

        let scan1 = http_request(
            addr,
            "POST",
            "/api/aliases/scan-h2n",
            Some(&serde_json::json!({ "config_path": h2n_cfg.display().to_string() })),
        )
        .await;
        assert_eq!(scan1.status, 200);
        let s1 = scan1.json();
        assert_eq!(s1["alias_files"], 4);
        assert_eq!(s1["db_loaded"], true);
        let a1 = s1["aliases"].as_array().unwrap();
        assert_eq!(a1.len(), 3, "expected 3 consolidated aliases, got {:?}", a1);
        let club_ps = a1.iter().find(|x| x["name"] == "Club-PS").unwrap();
        assert_eq!(club_ps["file_count"], 2);
        assert_eq!(club_ps["player_count"], 3);
        assert_eq!(club_ps["matched_players"], 2);
        assert_eq!(club_ps["total_hands"], 2);
        assert!(a1.iter().any(|x| x["name"] == "Club GG"));
        assert!(a1.iter().any(|x| x["name"] == "Club(GG)"));

        // Verify fresh scan (zero stale cache) sees newly created .alias file immediately
        fs::write(
            aliases_dir.join("BrandNew[99].alias"),
            mk_alias_bytes(99, "BrandNew", &[("VillainTwo", 10)]),
        )
        .unwrap();
        let scan2 = http_request(
            addr,
            "POST",
            "/api/aliases/scan-h2n",
            Some(&serde_json::json!({ "config_path": h2n_cfg.display().to_string() })),
        )
        .await;
        assert_eq!(scan2.status, 200);
        let a2 = scan2.json()["aliases"].as_array().unwrap().clone();
        assert_eq!(a2.len(), 4);
        let brand_new = a2.iter().find(|x| x["name"] == "BrandNew").unwrap();
        assert_eq!(brand_new["matched_players"], 1);
        assert_eq!(brand_new["total_hands"], 1);

        // Import all 4 and verify merged members & room 62 -> wpn
        let imp_al = http_request(
            addr,
            "POST",
            "/api/aliases/import-h2n",
            Some(&serde_json::json!({
                "config_path": h2n_cfg.display().to_string(),
                "alias_names": []
            })),
        )
        .await;
        assert_eq!(imp_al.status, 200);
        assert_eq!(imp_al.json()["imported"], 4);

        let list_res = http_request(addr, "GET", "/api/aliases", None).await;
        assert_eq!(list_res.status, 200);
        let saved = list_res.json()["aliases"].as_array().unwrap().clone();
        assert_eq!(saved.len(), 4);
        let saved_ps = saved.iter().find(|x| x["name"] == "Club-PS").unwrap();
        assert_eq!(saved_ps["matched_members"], 2);
        assert_eq!(saved_ps["total_hands"], 2);
        assert_eq!(saved_ps["members"].as_array().unwrap().len(), 3);
        let saved_paren = saved.iter().find(|x| x["name"] == "Club(GG)").unwrap();
        assert_eq!(saved_paren["members"][0]["room"], "wpn");

        srv_handle.abort();
    }

    #[tokio::test]
    async fn static_ui_and_api_cache_headers_prevent_stale_index_html() {
        fn header_value<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
            headers.lines().skip(1).find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case(name) {
                    Some(v.trim())
                } else {
                    None
                }
            })
        }

        let tmp = TempDir::new("pd_srv_cache_headers");
        let ui_dir = tmp.0.join("ui_dist");
        let assets_dir = ui_dir.join("assets");
        fs::create_dir_all(&assets_dir).unwrap();
        fs::write(
            ui_dir.join("index.html"),
            "<!doctype html><html><body><script type=\"module\" src=\"/assets/index-TESTHASH.js\"></script></body></html>",
        )
        .unwrap();
        fs::write(
            assets_dir.join("index-TESTHASH.js"),
            "console.log('test-bundle');",
        )
        .unwrap();

        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: Some(ui_dir),
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, tmp.0.join("cfg.sqlite")).unwrap();
        let app = build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        for path in ["/", "/index.html", "/?window=popup&popup_id=1"] {
            let res = http_request(addr, "GET", path, None).await;
            assert_eq!(res.status, 200, "unexpected status for {path}");
            assert_eq!(
                header_value(&res.headers, "cache-control"),
                Some("no-store, no-cache, must-revalidate"),
                "wrong cache-control for {path}: {}",
                res.headers
            );
            assert_eq!(
                header_value(&res.headers, "pragma"),
                Some("no-cache"),
                "missing pragma for {path}"
            );
            assert_eq!(
                header_value(&res.headers, "expires"),
                Some("0"),
                "missing expires for {path}"
            );
        }

        let asset_res = http_request(addr, "GET", "/assets/index-TESTHASH.js", None).await;
        assert_eq!(asset_res.status, 200);
        assert_eq!(
            header_value(&asset_res.headers, "cache-control"),
            Some("public, max-age=31536000, immutable"),
            "hashed asset should allow immutable caching: {}",
            asset_res.headers
        );

        let missing_asset = http_request(addr, "GET", "/assets/missing-OLDHASH.js", None).await;
        assert_eq!(
            header_value(&missing_asset.headers, "cache-control"),
            Some("no-store, no-cache, must-revalidate"),
            "SPA HTML fallback under /assets/ must never be cached as immutable: {}",
            missing_asset.headers
        );

        let health_res = http_request(addr, "GET", "/api/health", None).await;
        assert_eq!(health_res.status, 200);
        assert_eq!(
            header_value(&health_res.headers, "cache-control"),
            Some("no-store, no-cache, must-revalidate"),
            "API JSON must never be cached: {}",
            health_res.headers
        );

        srv_handle.abort();
    }

    #[tokio::test]
    async fn h2n_legacy_null_param_and_stat_def_warnings() {
        let tmp = TempDir::new("pd_srv_h2n_null_warn");
        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, tmp.0.join("cfg.sqlite")).unwrap();
        let legacy_json = r#"{
            "source_format": "h2n3",
            "id": "goat_legacy_srv",
            "source_id": 9998,
            "name": "LegacySrvNullPopup",
            "is_hud": false,
            "was_encrypted": false,
            "layout_version": 4,
            "pages": [{
                "id": "p1",
                "title": "Main",
                "path": "Main",
                "tab_id": 1,
                "rows": 1,
                "cols": 2,
                "cells": [
                    {
                        "row": 0, "col": 0, "row_span": 1, "col_span": 1, "panel_idx": 0,
                        "style": {},
                        "content": {"kind": "filter_stat", "filter_id": -83616610, "filter_name": "BrokenOne", "resolved": true}
                    },
                    {
                        "row": 0, "col": 1, "row_span": 1, "col_span": 1, "panel_idx": 0,
                        "style": {},
                        "content": {"kind": "filter_stat", "filter_id": 100, "filter_name": "HealthyOne", "resolved": true}
                    }
                ]
            }],
            "filters": {
                "-83616610": {
                    "header": {"id": -83616610, "name": "BrokenOne"},
                    "streets": [{
                        "street": "FLOP",
                        "branches": [{
                            "actions": [{
                                "action_type": "Bet",
                                "is_players_action": true,
                                "params": [
                                    {"id": 77, "name": "BetSizeToEffStackRight", "value": null},
                                    {"id": 5, "name": "AmountInBBLeft", "value": 2.0}
                                ]
                            }]
                        }]
                    }]
                },
                "100": {
                    "header": {"id": 100, "name": "HealthyOne"},
                    "streets": [{
                        "street": "PRE",
                        "branches": [{
                            "actions": [{
                                "action_type": "Raise",
                                "is_players_action": true,
                                "params": [{"id": 0, "name": "IsFirstNonFoldActionOnStreet", "value": 0.0}]
                            }]
                        }]
                    }]
                }
            },
            "expressions": {}
        }"#;
        let pid = {
            let mut gcfg = state.global_config.lock().unwrap();
            gcfg.upsert_popup("LegacySrvNullPopup", "h2n3", legacy_json, "{}")
                .unwrap()
                .popup_id
        };

        let app = build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let broken_def = http_request(
            addr,
            "GET",
            &format!("/api/stats/def/h2n_f_-83616610?popup_id={pid}"),
            None,
        )
        .await;
        assert_eq!(broken_def.status, 200);
        let bj = broken_def.json();
        let bw = bj["warnings"].as_array().unwrap();
        assert!(bw
            .iter()
            .any(|v| v.as_str().unwrap_or("").contains("p77(BetSizeToEffStackRight)")));

        let healthy_def = http_request(
            addr,
            "GET",
            &format!("/api/stats/def/h2n_f_100?popup_id={pid}"),
            None,
        )
        .await;
        assert_eq!(healthy_def.status, 200);
        assert!(healthy_def.json().get("warnings").is_none());

        srv_handle.abort();
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn retired_argon_carbon_models_absent_from_defaults_and_normalize_to_neon() {
        let defaults = crate::handlers_bulochka::default_ask_models();
        let ids: Vec<&str> = defaults.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["neon", "astra", "sol", "k3", "opus", "fable", "deepseek"]
        );
        assert!(!ids.contains(&"gemini"));
        assert!(!ids.contains(&"carbon"));
        assert_eq!(crate::handlers_bulochka::normalize_ask_model("gemini"), "neon");
        assert_eq!(crate::handlers_bulochka::normalize_ask_model("Carbon"), "neon");
        assert_eq!(crate::handlers_bulochka::normalize_ask_model("opus"), "opus");

        let tmp = TempDir::new("bulochka_retired_models");
        let cfg_path = tmp.0.join("global_config.sqlite");
        {
            let mut gcfg = pd_storage::GlobalConfigStore::open_or_create(&cfg_path).unwrap();
            gcfg.set_setting("bulochka_ask_model", "carbon").unwrap();
        }
        let (addr, srv_handle) = spawn_test_server(None, cfg_path.clone()).await;

        let st = http_request(addr, "GET", "/api/bulochka/status", None).await;
        assert_eq!(st.status, 200);
        assert_eq!(st.json()["ask_model"], "neon");

        let prefs = http_request(
            addr,
            "POST",
            "/api/bulochka/preferences",
            Some(&serde_json::json!({ "ask_model": "gemini" })),
        )
        .await;
        assert_eq!(prefs.status, 200);
        assert_eq!(prefs.json()["ask_model"], "neon");

        let gcfg = pd_storage::GlobalConfigStore::open_or_create(&cfg_path).unwrap();
        assert_eq!(
            gcfg.get_setting("bulochka_ask_model").unwrap().as_deref(),
            Some("neon")
        );

        srv_handle.abort();
    }

    #[tokio::test]
    async fn v5050_server_e2e_888_mixed_replayer_spots_and_hand_strength() {
        let tmp = TempDir::new("v5050_e2e");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;

        // 1. Real 888 hands DB (full-stack BB repair on lagged headers + NOCASE lookup)
        let db_888_path = tmp.0.join("raw888.pddb");
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_888_path.display().to_string(),
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );
        let hh_888_file = tmp.0.join("hands_888.txt");
        let inline_888 = "\
***** 888poker Hand History for Game 1516580609 *****
$0.10/$0.20 Blinds No Limit Holdem - *** 02 12 2026 10:00:00
Tournament #999111 Free - Table #1 9 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Hero888 ( $1,000 )
Seat 2: Opp888 ( $1,000 )
Hero888 posts small blind [$50]
Opp888 posts big blind [$100]
** Dealing down cards **
Dealt to Hero888 [ As, Kd ]
Hero888 raises [$200]
Opp888 folds
** Summary **
Hero888 collected [ $200 ]

#Game No : 1352865792
***** 888poker Hand History for Game 1352865792 *****
30/300 Blinds No Limit Holdem - *** 01 01 2025 18:07:40
Tournament #265137499 $2.50 + $0.50 - Table #8 6 Max (Real Money)
Seat 2 is the button
Total number of players : 6
Seat 1: Player1 ( 6485 )
Seat 2: Player2 ( 4014 )
Seat 4: Player3 ( 10879 )
Seat 6: Player4 ( 6163 )
Seat 7: Player5 ( 3842 )
Seat 9: Hero888 ( 390 )
Hero888 posts ante [40]
Player3 posts ante [40]
Player2 posts ante [40]
Player4 posts ante [40]
Player5 posts ante [40]
Player1 posts ante [40]
Player3 posts small blind [150]
Player4 posts big blind [300]
** Dealing down cards **
Player5 folds
Hero888 folds
Player1 folds
Player2 folds
Player3 calls [150]
Player4 checks
** Dealing flop ** [ 3d, 9h, Qh ]
Player3 checks
Player4 checks
** Dealing turn ** [ 4d ]
Player3 bets [400]
Player4 folds
** Summary **
Player3 collected [ 840 ]
";
        std::fs::write(&hh_888_file, inline_888).unwrap();
        let imp_888 = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({
                "path": hh_888_file.display().to_string(),
                "store_raw_text": true,
                "threads": 2
            })),
        )
        .await;
        assert_eq!(imp_888.status, 200);
        let imp_888_j = imp_888.json();
        assert_eq!(imp_888_j["hands_inserted"], 2);
        assert_eq!(imp_888_j["hands_quarantined"], 0);

        // 2. Mixed NLH (3 hands) + PLO4 (1 hand) DB for game-isolated replayer live_stats, Spots CRUD, and HandStrength
        let db_mix_path = tmp.0.join("mixed_nlh_plo.pddb");
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_mix_path.display().to_string(),
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );

        let mixed_hh = "\
PokerStars Hand #99505001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC
Table 'Mix1' 6-max Seat #1 is the button
Seat 1: MixedHero ($100.00 in chips)
Seat 2: VillA ($100.00 in chips)
Seat 3: VillB ($100.00 in chips)
VillA: posts small blind $0.50
VillB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to MixedHero [Ah Qh]
MixedHero: raises $2.00 to $3.00
VillA: folds
VillB: raises $7.00 to $10.00
MixedHero: calls $7.00
*** FLOP *** [As Kh 7d]
VillB: bets $10.00
MixedHero: calls $10.00
*** TURN *** [As Kh 7d] [2c]
VillB: checks
MixedHero: checks
*** RIVER *** [As Kh 7d 2c] [Qd]
VillB: checks
MixedHero: checks
*** SHOW DOWN ***
VillB: shows [Jd 9d] (high card Ace)
MixedHero: shows [Ah Qh] (two pair, Aces and Queens)
MixedHero collected $40.50 from pot
*** SUMMARY ***
Total pot $40.50 | Rake $0.00

PokerStars Hand #99505002: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'Mix1' 6-max Seat #1 is the button
Seat 1: MixedHero ($100.00 in chips)
Seat 2: VillA ($100.00 in chips)
MixedHero: posts small blind $0.50
VillA: posts big blind $1.00
*** HOLE CARDS ***
Dealt to MixedHero [Kc Ks]
MixedHero: raises $1.50 to $2.00
VillA: folds
Uncalled bet ($1.00) returned to MixedHero
MixedHero collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0.00

PokerStars Hand #99505003: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:10:00 UTC
Table 'Mix1' 6-max Seat #1 is the button
Seat 1: MixedHero ($100.00 in chips)
Seat 2: VillA ($100.00 in chips)
MixedHero: posts small blind $0.50
VillA: posts big blind $1.00
*** HOLE CARDS ***
Dealt to MixedHero [7c 2s]
MixedHero: folds
Uncalled bet ($0.50) returned to VillA
VillA collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0.00

PokerStars Hand #99505004: Omaha Pot Limit ($0.50/$1.00 USD) - 2026/12/01 12:15:00 UTC
Table 'OmahaMix' 6-max Seat #1 is the button
Seat 1: MixedHero ($100.00 in chips)
Seat 2: VillA ($100.00 in chips)
MixedHero: posts small blind $0.50
VillA: posts big blind $1.00
*** HOLE CARDS ***
Dealt to MixedHero [As Kd Qc Jh]
MixedHero: calls $0.50
VillA: checks
*** FLOP *** [2h 5d 9s]
VillA: bets $1.00
MixedHero: folds
Uncalled bet ($1.00) returned to VillA
VillA collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0.00
";
        let mix_file = tmp.0.join("mixed_hands.txt");
        std::fs::write(&mix_file, mixed_hh).unwrap();
        let imp_mix = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({
                "path": mix_file.display().to_string(),
                "store_raw_text": true,
                "threads": 2
            })),
        )
        .await;
        assert_eq!(imp_mix.status, 200);
        assert_eq!(imp_mix.json()["hands_inserted"], 4);

        let pl = http_request(addr, "GET", "/api/players?q=mixedhero", None).await;
        assert_eq!(pl.status, 200);
        let hero_pid = pl.json()["players"][0]["player_id"].as_u64().unwrap();

        // Check Replayer live_stats isolation: NLH hand #99505001 shows 3 NLH hands (~66.7% VPIP / ~66.7% PFR),
        // while PLO4 hand #99505004 shows 1 PLO4 hand (100% VPIP / 0% PFR)!
        let hands_list = http_request(
            addr,
            "POST",
            "/api/research/pots-report/hands",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "sort": "date_asc",
                "offset": 0,
                "limit": 20
            })),
        )
        .await;
        assert_eq!(hands_list.status, 200);
        let items = hands_list.json()["items"].as_array().unwrap().clone();
        assert_eq!(items.len(), 4);
        let mut nlh_uid = None;
        let mut plo_uid = None;
        for h in &items {
            let uid = h["hand_uid"].as_u64().unwrap();
            if h["hole_cards"].as_array().unwrap().len() == 4 {
                plo_uid = Some(uid);
            } else if h["pot_bb"].as_f64().unwrap() > 30.0 {
                nlh_uid = Some(uid);
            }
        }
        let nlh_uid = nlh_uid.unwrap();
        let plo_uid = plo_uid.unwrap();

        let d_nlh = http_request(addr, "GET", &format!("/api/hands/{nlh_uid}"), None).await;
        assert_eq!(d_nlh.status, 200);
        let nlh_seats = d_nlh.json()["seats"].as_array().unwrap().clone();
        let hero_nlh_live = &nlh_seats
            .iter()
            .find(|s| s["player_name"] == "MixedHero")
            .unwrap()["live_stats"];
        assert_eq!(hero_nlh_live["hands"], 3);
        assert_eq!(hero_nlh_live["game_type"], "NL Hold'em");
        assert!((hero_nlh_live["vpip_pct"].as_f64().unwrap() - 66.666).abs() < 0.5);
        assert!((hero_nlh_live["pfr_pct"].as_f64().unwrap() - 66.666).abs() < 0.5);

        let d_plo = http_request(addr, "GET", &format!("/api/hands/{plo_uid}"), None).await;
        assert_eq!(d_plo.status, 200);
        let plo_seats = d_plo.json()["seats"].as_array().unwrap().clone();
        let hero_plo_live = &plo_seats
            .iter()
            .find(|s| s["player_name"] == "MixedHero")
            .unwrap()["live_stats"];
        assert_eq!(hero_plo_live["hands"], 1);
        assert_eq!(hero_plo_live["game_type"], "PLO4");
        assert!((hero_plo_live["vpip_pct"].as_f64().unwrap() - 100.0).abs() < 0.1);
        assert!(hero_plo_live["pfr_pct"].as_f64().unwrap().abs() < 0.1);

        // 3. Nested spot folders + permanent pots_spot isolation from pots_report
        let f_create = http_request(
            addr,
            "POST",
            "/api/research/folders",
            Some(&serde_json::json!({
                "scope": "spots",
                "folder": "3-Bet Pots/OOP"
            })),
        )
        .await;
        assert_eq!(f_create.status, 200);
        assert_eq!(f_create.json()["scope"], "spots");
        assert!(f_create.json()["folders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "3-Bet Pots/OOP"));

        let save_spot = http_request(
            addr,
            "POST",
            "/api/research/presets",
            Some(&serde_json::json!({
                "name": "Open Call 3B",
                "kind": "pots_spot",
                "folder": "3-Bet Pots/OOP",
                "description": "Hero open -> call 3bet",
                "params": {
                    "hand_strength_street": "flop",
                    "spot_stat_match": "act",
                    "spot_stat_spec": {
                        "id": "spot_open_call_3b",
                        "scope": "Preflop",
                        "line_dsl": "pre:H.r -> pre:O1.r",
                        "line_anchor": "Suffix",
                        "action_kinds": ["call"]
                    }
                }
            })),
        )
        .await;
        assert_eq!(save_spot.status, 200);
        let spot_id = save_spot.json()["preset_id"].as_i64().unwrap();
        assert_eq!(save_spot.json()["kind"], "pots_spot");

        let spots_list = http_request(addr, "GET", "/api/research/presets?kind=pots_spot", None).await;
        assert_eq!(spots_list.status, 200);
        assert_eq!(spots_list.json()["presets"].as_array().unwrap().len(), 1);
        assert!(spots_list.json()["folders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "3-Bet Pots/OOP"));

        let reports_list =
            http_request(addr, "GET", "/api/research/presets?kind=pots_report", None).await;
        assert_eq!(reports_list.status, 200);
        assert!(reports_list.json()["presets"].as_array().unwrap().is_empty());
        assert!(!reports_list.json()["folders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "3-Bet Pots/OOP"));

        // Rename spot folder and confirm preset moves
        let f_ren = http_request(
            addr,
            "PUT",
            "/api/research/folders",
            Some(&serde_json::json!({
                "scope": "spots",
                "old_folder": "3-Bet Pots/OOP",
                "new_folder": "3-Bet Pots/CO"
            })),
        )
        .await;
        assert_eq!(f_ren.status, 200);
        let spots_after_ren =
            http_request(addr, "GET", "/api/research/presets?kind=pots_spot", None).await;
        assert_eq!(spots_after_ren.json()["presets"][0]["folder"], "3-Bet Pots/CO");

        // 4. Pots report with HandStrength breakdown + Flop toggle + HandStrength drilldown + spot_stat_spec
        let pots_last = http_request(
            addr,
            "POST",
            "/api/research/pots-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "filter": { "game_types": ["Nlh"] },
                "hand_strength_street": "last"
            })),
        )
        .await;
        assert_eq!(pots_last.status, 200);
        let hs_last = pots_last.json()["report"]["by_hand_strength"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(hs_last.iter().map(|r| r["hands"].as_u64().unwrap()).sum::<u64>(), 3);
        assert!(hs_last.iter().any(|r| r["key"] == "two_pair" && r["hands"] == 1));

        let pots_flop = http_request(
            addr,
            "POST",
            "/api/research/pots-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "filter": { "game_types": ["Nlh"] },
                "hand_strength_street": "flop"
            })),
        )
        .await;
        assert_eq!(pots_flop.status, 200);
        assert!(pots_flop.json()["report"]["by_hand_strength"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["key"] == "top_pair_strong" && r["hands"] == 1));

        let drill_tp = http_request(
            addr,
            "POST",
            "/api/research/pots-report/hands",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "filter": { "game_types": ["Nlh"] },
                "hand_strength_street": "last",
                "drill": { "kind": "hand_strength", "slot": 13, "street": "last" },
                "sort": "won_desc",
                "offset": 0,
                "limit": 10
            })),
        )
        .await;
        assert_eq!(drill_tp.status, 200);
        assert_eq!(drill_tp.json()["total_count"], 1);

        let pots_spot = http_request(
            addr,
            "POST",
            "/api/research/pots-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "filter": { "game_types": ["Nlh"] },
                "spot_stat_match": "act",
                "spot_stat_spec": {
                    "id": "spot_open_call_3b",
                    "scope": "Preflop",
                    "line_dsl": "pre:H.r -> pre:O1.r",
                    "line_anchor": "Suffix",
                    "action_kinds": ["call"]
                }
            })),
        )
        .await;
        assert_eq!(pots_spot.status, 200);
        assert_eq!(pots_spot.json()["report"]["matched_hands"], 1);

        // Invalid spot_stat_spec returns explicit HTTP error
        let bad_spot = http_request(
            addr,
            "POST",
            "/api/research/pots-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "spot_stat_spec": { "positions": ["BTN"], "action_kinds": ["raise"] }
            })),
        )
        .await;
        assert_eq!(bad_spot.status, 400);

        // Cleanup spot + folder
        assert_eq!(
            http_request(addr, "DELETE", &format!("/api/research/presets/{spot_id}"), None)
                .await
                .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "DELETE",
                "/api/research/folders",
                Some(&serde_json::json!({ "scope": "spots", "folder": "3-Bet Pots" })),
            )
            .await
            .status,
            200
        );

        srv_handle.abort();
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn v5051_study_set_mistakes_clean_ok_ordering_and_stale_recovery() {
        use axum::extract::Path as AxPath;
        use axum::routing::{get, post, put};
        use axum::Router;
        use tokio::net::TcpListener;

        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_base = format!("http://{mock_addr}");
        let mock_base_for_url = mock_base.clone();

        let stale_sync_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let stale_sync_calls_srv = stale_sync_calls.clone();

        let mock_app = Router::new()
            .route(
                "/api/v1/me",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "auth_kind": "api_key",
                        "key_last4": "5051",
                        "hands_left": 9800,
                        "hands_held": 0,
                        "eval_left": null,
                        "credits_balance": 10,
                        "credits_held": 0,
                        "plan": { "kind": "free", "name": "trial_h2n5", "expires_at": "2026-12-31T00:00:00Z", "renews": false },
                        "coach_mode": false,
                        "limits": {
                            "upload_max_files": 50,
                            "upload_max_file_bytes": 314572800,
                            "upload_max_hands": 100000,
                            "evaluate_price_hands": 20,
                            "evaluate_min_age_minutes": 0,
                            "evaluate_rate_per_minute": 60
                        },
                        "trial": { "active": true, "ask_models_allowed": [] }
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "role": "user",
                        "target": "someoneelse",
                        "label": "SomeoneElse",
                        "school_auto_upload": false,
                        "total_hands": 0,
                        "days": {},
                        "months": []
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet/mistakes",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "total": 0,
                        "has_more": false,
                        "mistakes": []
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet/evals",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "evals": [],
                        "has_more": false
                    }))
                }),
            )
            .route(
                "/api/v1/uploads/url",
                post(move || {
                    let base = mock_base_for_url.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "id": "up_v5051_1",
                            "files": [{ "upload_url": format!("{base}/mock-put-v5051") }]
                        }))
                    }
                }),
            )
            .route(
                "/mock-put-v5051",
                put(|| async { axum::http::StatusCode::OK }),
            )
            .route(
                "/api/v1/uploads/{id}/start",
                post(|| async { axum::Json(serde_json::json!({ "ok": true, "status": "queued" })) }),
            )
            .route(
                "/api/v1/uploads/{id}",
                get(move |AxPath(id): AxPath<String>| {
                    let stale_cnt = stale_sync_calls_srv.clone();
                    async move {
                        if id == "up_stale_1" {
                            stale_cnt.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            axum::Json(serde_json::json!({
                                "status": "done",
                                "hands": 1,
                                "mistakes": 0,
                                "charged": 1,
                                "hands_left": 9796
                            }))
                        } else {
                            axum::Json(serde_json::json!({
                                "status": "done",
                                "hands": 3,
                                "mistakes": 2,
                                "charged": 3,
                                "hands_left": 9797
                            }))
                        }
                    }
                }),
            )
            .route(
                "/api/v1/uploads/{id}/mistakes",
                get(|AxPath(id): AxPath<String>| async move {
                    if id == "up_stale_1" {
                        axum::Json(serde_json::json!({
                            "total": 0,
                            "has_more": false,
                            "size_lo": [0.0, 0.308, 0.444, 0.767, 1.104],
                            "size_hi": [0.308, 0.444, 0.767, 1.104, 9.99],
                            "mistakes": []
                        }))
                    } else {
                        axum::Json(serde_json::json!({
                            "total": 2,
                            "has_more": false,
                            "size_lo": [0.0, 0.308, 0.444, 0.767, 1.104],
                            "size_hi": [0.308, 0.444, 0.767, 1.104, 9.99],
                            "mistakes": [
                                {
                                    "hand_id": "9300001001",
                                    "room": "PokerStars",
                                    "nick": "SpiderHero",
                                    "flag_key": "fk_9301",
                                    "zone": "10-20%",
                                    "hero_action": "call",
                                    "models_consensus": "raise",
                                    "hero_action_prob_avg": 0.14,
                                    "hero_dec_index": 0,
                                    "topic": "Open",
                                    "spot": { "street": "preflop", "pot_bb": 1.5, "to_call_bb": 1.0 },
                                    "models": [
                                        { "model": "Glum", "fold": 0.06, "check": 0.0, "call": 0.14, "raise": 0.80, "allin": 0.0 }
                                    ]
                                },
                                {
                                    "hand_id": "9300001003",
                                    "room": "PokerStars",
                                    "nick": "SpiderHero",
                                    "flag_key": "fk_9303",
                                    "zone": "<10%",
                                    "hero_action": "fold",
                                    "models_consensus": "raise",
                                    "hero_action_prob_avg": 0.02,
                                    "hero_dec_index": 0,
                                    "topic": "Open",
                                    "spot": { "street": "preflop", "pot_bb": 1.5, "to_call_bb": 1.0 },
                                    "models": [
                                        { "model": "Glum", "fold": 0.02, "check": 0.0, "call": 0.08, "raise": 0.90, "allin": 0.0 }
                                    ]
                                }
                            ]
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/cabinet/study-sets",
                get(|| async { axum::Json(serde_json::json!({ "ok": true, "study_sets": [] })) })
                    .put(|| async { axum::Json(serde_json::json!({ "ok": true, "updated_at": 1_764_800_000_000i64 })) }),
            );

        let mock_handle = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        let tmp = TempDir::new("v5051_study_clean_ok");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let db_path = tmp.0.join("spider.pddb");
        let hh_file = tmp.0.join("spider_hands.txt");

        let hands_txt = "\
PokerStars Hand #9300001001: Tournament #889001, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/12/01 10:00:00 UTC [2026/12/01 10:00:00 UTC]
Table '889001 1' 6-max Seat #1 is the button
Seat 1: SpiderHero (5000 in chips)
Seat 2: VilA (5000 in chips)
Seat 3: VilB (5000 in chips)
VilA: posts small blind 25
VilB: posts big blind 50
*** HOLE CARDS ***
Dealt to SpiderHero [Kd Jh]
SpiderHero: raises 50 to 100
VilA: folds
VilB: folds
Uncalled bet (50) returned to SpiderHero
SpiderHero collected 125 from pot
*** SUMMARY ***
Total pot 125 | Rake 0

PokerStars Hand #9300001002: Tournament #889002, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/12/01 10:05:00 UTC [2026/12/01 10:05:00 UTC]
Table '889002 1' 6-max Seat #1 is the button
Seat 1: SpiderHero (5000 in chips)
Seat 2: VilA (5000 in chips)
Seat 3: VilB (5000 in chips)
VilA: posts small blind 25
VilB: posts big blind 50
*** HOLE CARDS ***
Dealt to SpiderHero [Ac Ad]
SpiderHero: raises 50 to 100
VilA: folds
VilB: folds
Uncalled bet (50) returned to SpiderHero
SpiderHero collected 125 from pot
*** SUMMARY ***
Total pot 125 | Rake 0

PokerStars Hand #9300001003: Tournament #889003, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/12/01 10:10:00 UTC [2026/12/01 10:10:00 UTC]
Table '889003 1' 6-max Seat #1 is the button
Seat 1: SpiderHero (5000 in chips)
Seat 2: VilA (5000 in chips)
Seat 3: VilB (5000 in chips)
VilA: posts small blind 25
VilB: posts big blind 50
*** HOLE CARDS ***
Dealt to SpiderHero [7c 2d]
SpiderHero: folds
VilA: raises 50 to 100
VilB: folds
Uncalled bet (50) returned to VilA
VilA collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
        std::fs::write(&hh_file, hands_txt).unwrap();

        let state = AppState::new_with_config_path(
            ServerConfig {
                host: "127.0.0.1".into(),
                port: 0,
                initial_db: None,
                ui_dist_dir: None,
                ..Default::default()
            },
            cfg_path,
        )
        .unwrap();
        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_path.display().to_string(),
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": hh_file.display().to_string() })),
            )
            .await
            .status,
            200
        );

        let pl = http_request(addr, "GET", "/api/players?q=SpiderHero", None).await;
        let hero_pid = pl.json()["players"][0]["player_id"].as_u64().unwrap();

        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/bulochka/connect",
                Some(&serde_json::json!({
                    "api_key": "vyk_v5051_spider_key_0123456789",
                    "base_url": mock_base
                })),
            )
            .await
            .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/bulochka/vychitka/sync-cabinet",
                Some(&serde_json::json!({})),
            )
            .await
            .status,
            200
        );

        let start = http_request(
            addr,
            "POST",
            "/api/bulochka/study-sets/start",
            Some(&serde_json::json!({
                "name": "Spider 3 Hands Spot",
                "mode": "mistakes",
                "subject": { "kind": "player", "player_id": hero_pid }
            })),
        )
        .await;
        assert_eq!(start.status, 200, "start: {}", String::from_utf8_lossy(&start.body));
        let start_j = start.json();
        let set_id = start_j["set"]["set_id"].as_str().unwrap().to_string();
        let remote_up_id = start_j["uploads"][0]["remote_upload_id"]
            .as_str()
            .unwrap()
            .to_string();

        let sync = http_request(
            addr,
            "POST",
            &format!("/api/bulochka/vychitka/sync/{remote_up_id}"),
            None,
        )
        .await;
        assert_eq!(sync.status, 200);
        assert_eq!(sync.json()["status"], "done");

        let detail = http_request(
            addr,
            "GET",
            &format!("/api/bulochka/study-sets/{set_id}"),
            None,
        )
        .await;
        assert_eq!(detail.status, 200);
        let dj = detail.json();
        assert_eq!(dj["set"]["status"], "done");
        assert_eq!(dj["summary"]["total_hands"], 3);
        assert_eq!(dj["summary"]["evaluated_hands"], 3);
        assert_eq!(dj["summary"]["ok_hands"], 1);
        assert_eq!(dj["summary"]["zone_10_20_hands"], 1);
        assert_eq!(dj["summary"]["zone_lt10_hands"], 1);
        assert_eq!(dj["summary"]["pending_hands"], 0);

        let items = dj["items"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["worst_zone"], "<10%");
        assert_eq!(items[1]["worst_zone"], "10-20%");
        assert_eq!(items[2]["worst_zone"], "ok");
        assert_eq!(items[2]["status"], "done");
        assert!(items[2]["eval"].is_null());

        // Seed a stale active `mistakes` study set (simulating restart losing in-memory poller)
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        {
            let mut store = state.bulochka_cabinet.lock().unwrap();
            let stale_set = pd_storage::BulochkaStudySetRecord {
                set_id: "study_stale_v5051".to_string(),
                name: "Stale Queued Spot".to_string(),
                mode: "mistakes".to_string(),
                subject_label: "SpiderHero".to_string(),
                hero_player_id: hero_pid,
                alias_id: None,
                focus_street: String::new(),
                stat_id: String::new(),
                remote_upload_id: "up_stale_1".to_string(),
                status: "queued".to_string(),
                total_hands: 1,
                done_hands: 0,
                cached_hands: 0,
                failed_hands: 0,
                charged_hands: 0,
                error_text: String::new(),
                created_at: now_s - 60,
                updated_at: now_s - 60,
            };
            store
                .upsert_global_study_set(&stale_set, &db_path.display().to_string())
                .unwrap();
            store
                .replace_global_study_set_hands(
                    "study_stale_v5051",
                    &[pd_storage::BulochkaGlobalStudySetHandRecord {
                        set_id: "study_stale_v5051".to_string(),
                        ord: 0,
                        eval_key: "stale_eval_key_1".to_string(),
                        hand_uid: 2,
                        hero_player_id: hero_pid,
                        dedup_key: 0,
                        room_hand_id: "9300001002".to_string(),
                        room: "PokerStars".to_string(),
                        hero_nick: "SpiderHero".to_string(),
                        position: "BTN".to_string(),
                        hole_cards: "Ac Ad".to_string(),
                        board_cards: String::new(),
                        timestamp_utc: now_s - 300,
                        net_bb: 1.5,
                        raw_text: String::new(),
                        status: "pending".to_string(),
                        error_text: String::new(),
                    }],
                )
                .unwrap();
        }

        let recovered = http_request(addr, "GET", "/api/bulochka/study-sets/study_stale_v5051", None).await;
        assert_eq!(recovered.status, 200);
        let rj = recovered.json();
        assert_eq!(rj["set"]["status"], "done");
        assert_eq!(rj["summary"]["pending_hands"], 0);
        assert_eq!(rj["summary"]["ok_hands"], 1);
        assert_eq!(rj["summary"]["evaluated_hands"], 1);
        assert_eq!(rj["items"][0]["status"], "done");
        assert_eq!(rj["items"][0]["worst_zone"], "ok");
        assert!(stale_sync_calls.load(std::sync::atomic::Ordering::Relaxed) >= 1);

        srv_handle.abort();
        mock_handle.abort();
    }

    #[tokio::test]
    async fn v5054_session_token_exact_port_and_untrusted_script_approval_gate() {
        let tmp = TempDir::new("v5054_sec");
        let cfg_a = tmp.0.join("cfg_a.sqlite");
        let cfg_b = tmp.0.join("cfg_b.sqlite");
        let ui_dir = tmp.0.join("ui_dist");
        let db_path = tmp.0.join("sec_test.pddb");
        let pack_path = tmp.0.join("untrusted.pdpack.json");
        fs::create_dir_all(&ui_dir).unwrap();
        fs::write(ui_dir.join("index.html"), "<!doctype html><title>H2N5</title>").unwrap();

        let state = AppState::new_with_config_path(
            ServerConfig {
                host: "127.0.0.1".into(),
                port: 0,
                initial_db: None,
                ui_dist_dir: Some(ui_dir),
                ..Default::default()
            },
            cfg_a,
        )
        .unwrap();
        let token = generate_api_token();
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        state.set_api_token(Some(token.clone()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        state.set_bound_port(addr.port());
        let app = build_router(state);
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        async fn send_req_hdrs(
            addr: SocketAddr,
            host_header: &str,
            method: &str,
            path: &str,
            extra_headers: &[(&str, &str)],
            json_body: Option<&serde_json::Value>,
        ) -> HttpResponse {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let payload = json_body.map(|v| serde_json::to_vec(v).unwrap());
            let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n");
            for (k, v) in extra_headers {
                req.push_str(&format!("{k}: {v}\r\n"));
            }
            if let Some(ref p) = payload {
                req.push_str("Content-Type: application/json\r\n");
                req.push_str(&format!("Content-Length: {}\r\n", p.len()));
            }
            req.push_str("\r\n");
            stream.write_all(req.as_bytes()).await.unwrap();
            if let Some(ref p) = payload {
                stream.write_all(p).await.unwrap();
            }
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            let split = raw
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .expect("HTTP response split");
            let headers = String::from_utf8_lossy(&raw[..split]).to_string();
            let status = headers
                .lines()
                .next()
                .unwrap_or("")
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            HttpResponse {
                status,
                headers,
                body: raw[split + 4..].to_vec(),
            }
        }

        let host_ok = addr.to_string();
        let wrong_port = if addr.port() == 65000 { 65001 } else { addr.port() + 1 };
        let host_wrong_port = format!("127.0.0.1:{wrong_port}");

        // 1. Static root `/` loads without API token
        let r_root = send_req_hdrs(addr, &host_ok, "GET", "/", &[], None).await;
        assert_eq!(r_root.status, 200);

        // 2. `/api/*` without token or with wrong token -> 401 UNAUTHORIZED
        let r_no_tok = send_req_hdrs(addr, &host_ok, "GET", "/api/health", &[], None).await;
        assert_eq!(r_no_tok.status, 401);
        assert_eq!(r_no_tok.json()["error"]["code"], "UNAUTHORIZED");

        let r_bad_tok = send_req_hdrs(
            addr,
            &host_ok,
            "GET",
            "/api/health",
            &[("X-H2N5-Token", "00000000000000000000000000000000")],
            None,
        )
        .await;
        assert_eq!(r_bad_tok.status, 401);

        // Prefix of real token MUST also return 401 (guards length check inside `constant_time_eq`)
        let prefix_tok = &token[..16];
        let r_prefix_tok = send_req_hdrs(
            addr,
            &host_ok,
            "GET",
            "/api/health",
            &[("X-H2N5-Token", prefix_tok)],
            None,
        )
        .await;
        assert_eq!(r_prefix_tok.status, 401);

        // 3. Wrong Host port rejected with 403 forbidden_host even when token is valid
        let r_bad_port = send_req_hdrs(
            addr,
            &host_wrong_port,
            "GET",
            "/api/health",
            &[("X-H2N5-Token", &token)],
            None,
        )
        .await;
        assert_eq!(r_bad_port.status, 403);
        assert!(String::from_utf8_lossy(&r_bad_port.body).contains("forbidden_host"));

        // 4. Both `X-H2N5-Token` and `Authorization: Bearer` succeed on exact port
        assert_eq!(
            send_req_hdrs(
                addr,
                &host_ok,
                "GET",
                "/api/health",
                &[("X-H2N5-Token", &token)],
                None,
            )
            .await
            .status,
            200
        );
        let bearer = format!("Bearer {token}");
        assert_eq!(
            send_req_hdrs(
                addr,
                &host_ok,
                "GET",
                "/api/health",
                &[("Authorization", &bearer)],
                None,
            )
            .await
            .status,
            200
        );

        // Open a temp DB so approved script execution can run cleanly
        assert_eq!(
            send_req_hdrs(
                addr,
                &host_ok,
                "POST",
                "/api/databases",
                &[("X-H2N5-Token", &token)],
                Some(&serde_json::json!({
                    "path": db_path.display().to_string(),
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );

        // 5. Create preset with inline `script_code` (no local file on disk) -> untrusted!
        let inline_code = "print('APPROVED_INLINE_OK')";
        let save_res = send_req_hdrs(
            addr,
            &host_ok,
            "POST",
            "/api/research/presets",
            &[("X-H2N5-Token", &token)],
            Some(&serde_json::json!({
                "name": "Untrusted Inline Script",
                "kind": "script",
                "params": { "script_code": inline_code }
            })),
        )
        .await;
        assert_eq!(save_res.status, 200);
        let pj = save_res.json();
        let pid = pj["preset_id"].as_i64().unwrap();
        let code_sha = pj["embedded_code_sha256"].as_str().unwrap().to_string();
        assert_eq!(code_sha.len(), 64);
        assert_eq!(pj["has_embedded_code"], true);
        assert_eq!(pj["script_exists"], false);
        assert_eq!(pj["embedded_code_trusted"], false);

        // 6. Running without approval OR with mismatched sha256 -> 409 SCRIPT_APPROVAL_REQUIRED
        let run_unapproved = send_req_hdrs(
            addr,
            &host_ok,
            "POST",
            &format!("/api/research/presets/{pid}/run"),
            &[("X-H2N5-Token", &token)],
            Some(&serde_json::json!({})),
        )
        .await;
        assert_eq!(run_unapproved.status, 409);
        assert_eq!(
            run_unapproved.json()["error"]["code"],
            "SCRIPT_APPROVAL_REQUIRED"
        );

        let run_wrong_hash = send_req_hdrs(
            addr,
            &host_ok,
            "POST",
            &format!("/api/research/presets/{pid}/run"),
            &[("X-H2N5-Token", &token)],
            Some(&serde_json::json!({ "approve_script_sha256": "0".repeat(64) })),
        )
        .await;
        assert_eq!(run_wrong_hash.status, 409);
        assert_eq!(
            run_wrong_hash.json()["error"]["code"],
            "SCRIPT_APPROVAL_REQUIRED"
        );

        // 7. Code preview endpoint exposes exact script + sha256
        let code_res = send_req_hdrs(
            addr,
            &host_ok,
            "GET",
            &format!("/api/research/presets/{pid}/code"),
            &[("X-H2N5-Token", &token)],
            None,
        )
        .await;
        assert_eq!(code_res.status, 200);
        let cj = code_res.json();
        assert_eq!(cj["script_code"], inline_code);
        assert_eq!(cj["sha256"], code_sha);
        assert_eq!(cj["trusted"], false);

        // 8. Approve by exact SHA-256 -> executes Python cleanly and persists trust
        let run_approved = send_req_hdrs(
            addr,
            &host_ok,
            "POST",
            &format!("/api/research/presets/{pid}/run"),
            &[("X-H2N5-Token", &token)],
            Some(&serde_json::json!({ "approve_script_sha256": code_sha })),
        )
        .await;
        assert_eq!(
            run_approved.status,
            200,
            "approved run failed: {}",
            String::from_utf8_lossy(&run_approved.body)
        );
        let raj = run_approved.json();
        assert_eq!(raj["success"], true);
        assert!(raj["stdout"].as_str().unwrap().contains("APPROVED_INLINE_OK"));

        // 9. Second run without `approve_script_sha256` runs directly (trust remembered)
        let run_second = send_req_hdrs(
            addr,
            &host_ok,
            "POST",
            &format!("/api/research/presets/{pid}/run"),
            &[("X-H2N5-Token", &token)],
            Some(&serde_json::json!({})),
        )
        .await;
        assert_eq!(run_second.status, 200);
        assert_eq!(run_second.json()["success"], true);

        let list_trusted = send_req_hdrs(
            addr,
            &host_ok,
            "GET",
            "/api/research/presets",
            &[("X-H2N5-Token", &token)],
            None,
        )
        .await;
        assert_eq!(list_trusted.json()["presets"][0]["embedded_code_trusted"], true);

        // 10. Export to `.pdpack.json` and import into a fresh config -> NOT trusted until approved!
        let exp = send_req_hdrs(
            addr,
            &host_ok,
            "POST",
            "/api/config/export",
            &[("X-H2N5-Token", &token)],
            Some(&serde_json::json!({
                "include_all_popups": false,
                "include_custom_stats": false,
                "include_sizing_buckets": false,
                "include_research_presets": true,
                "output_path": pack_path.display().to_string()
            })),
        )
        .await;
        assert_eq!(exp.status, 200);
        assert_eq!(exp.json()["research_presets_count"], 1);
        srv_handle.abort();

        let (addr_b, srv_b) = spawn_test_server(None, cfg_b).await;
        let imp = http_request(
            addr_b,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({
                "file_path": pack_path.display().to_string(),
                "import_popups": false,
                "import_custom_stats": false,
                "import_sizing_buckets": false,
                "import_research_presets": true
            })),
        )
        .await;
        assert_eq!(imp.status, 200);
        assert_eq!(imp.json()["research_presets_imported"], 1);

        let list_b = http_request(addr_b, "GET", "/api/research/presets", None).await;
        let b_preset = &list_b.json()["presets"][0];
        let b_pid = b_preset["preset_id"].as_i64().unwrap();
        assert_eq!(b_preset["embedded_code_trusted"], false);

        let b_run = http_request(
            addr_b,
            "POST",
            &format!("/api/research/presets/{b_pid}/run"),
            Some(&serde_json::json!({})),
        )
        .await;
        assert_eq!(b_run.status, 409);
        assert_eq!(b_run.json()["error"]["code"], "SCRIPT_APPROVAL_REQUIRED");

        srv_b.abort();
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn v5055_spot_preview_and_pots_hand_uids_skip_already_sent_before_applying_limit() {
        let tmp = TempDir::new("v5055_spot_dedup");
        let db_dir = tmp.0.join("spot_dedup.pddb");
        let cfg_dir = tmp.0.join("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.sqlite");

        let (addr, srv_handle) = spawn_test_server(None, cfg_path.clone()).await;

        let open_db = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_dir.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_db.status, 200);

        let mut hh_buf = String::new();
        for idx in 0..20u64 {
            let hid = 99505500 + idx;
            let min = format!("{:02}", idx);
            hh_buf.push_str(&format!(
                "PokerStars Hand #{hid}: Tournament #77750550, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/12/01 12:{min}:00 UTC
Table '77750550 1' 6-max Seat #1 is the button
Seat 1: SpotHero (10000 in chips)
Seat 2: OppOne (10000 in chips)
SpotHero: posts the ante 10
OppOne: posts the ante 10
SpotHero: posts small blind 50
OppOne: posts big blind 100
*** HOLE CARDS ***
Dealt to SpotHero [As Kd]
SpotHero: raises 150 to 250
OppOne: folds
Uncalled bet (150) returned to SpotHero
SpotHero collected 220 from pot
*** SUMMARY ***
Total pot 220 | Rake 0

"
            ));
        }
        let hh_file = tmp.0.join("spot_20.txt");
        std::fs::write(&hh_file, hh_buf).unwrap();

        let imp = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({
                "path": hh_file.display().to_string(),
                "store_raw_text": true,
                "threads": 2
            })),
        )
        .await;
        assert_eq!(imp.status, 200);
        assert_eq!(imp.json()["hands_inserted"], 20);

        let pl = http_request(addr, "GET", "/api/players?q=spothero", None).await;
        assert_eq!(pl.status, 200);
        let hero_pid = pl.json()["players"][0]["player_id"].as_u64().unwrap();

        // Compute pots report first so cache index is also exercised
        let pr = http_request(
            addr,
            "POST",
            "/api/research/pots-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid }
            })),
        )
        .await;
        assert_eq!(pr.status, 200);
        assert_eq!(pr.json()["report"]["matched_hands"], 20);

        let uids_resp = http_request(
            addr,
            "POST",
            "/api/research/pots-report/hand-uids",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "sort": "date_asc",
                "limit": 50000,
                "only_with_hole_cards": true
            })),
        )
        .await;
        assert_eq!(uids_resp.status, 200);
        let all_uids: Vec<u64> = uids_resp.json()["hand_uids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap())
            .collect();
        assert_eq!(all_uids.len(), 20);

        // Shut down briefly to mark the first 8 hands as already sent in `bulochka_sent_hands`
        srv_handle.abort();
        tokio::time::sleep(Duration::from_millis(50)).await;
        {
            let db = pd_storage::Database::open_or_create(&db_dir).unwrap();
            let first_8: Vec<(u64, String)> = all_uids
                .iter()
                .take(8)
                .enumerate()
                .map(|(i, &u)| (u, format!("{}", 99505500 + i)))
                .collect();
            db.record_bulochka_sent_hands(hero_pid, "test_prior_up", &first_8)
                .unwrap();
        }

        let (addr2, srv_handle2) = spawn_test_server(None, cfg_path).await;

        let open_db2 = http_request(
            addr2,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_dir.display().to_string(),
                "create_if_missing": false,
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_db2.status, 200);

        // Study-sets preview with all 20 UIDs and max_hands=10 MUST skip the 8 already-sent hands FIRST
        // and yield mistakes_will_send == 10 (NOT 10-8 = 2!).
        let prev_10 = http_request(
            addr2,
            "POST",
            "/api/bulochka/study-sets/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "hand_uids": all_uids,
                "include_already_sent": false,
                "max_hands": 10
            })),
        )
        .await;
        assert_eq!(prev_10.status, 200);
        let j10 = prev_10.json();
        assert_eq!(j10["mistakes_eligible_hands"], 20);
        assert_eq!(j10["mistakes_already_sent"], 8);
        assert_eq!(j10["mistakes_new_to_send"], 12);
        assert_eq!(j10["mistakes_will_send"], 10);
        assert_eq!(j10["eligible_hands"], 10);

        let prev_5 = http_request(
            addr2,
            "POST",
            "/api/bulochka/study-sets/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "hand_uids": all_uids,
                "include_already_sent": false,
                "max_hands": 5
            })),
        )
        .await;
        assert_eq!(prev_5.status, 200);
        let j5 = prev_5.json();
        assert_eq!(j5["mistakes_new_to_send"], 12);
        assert_eq!(j5["mistakes_will_send"], 5);
        assert_eq!(j5["eligible_hands"], 5);

        srv_handle2.abort();
    }

    #[tokio::test]
    async fn v5056_quick_stats_for_player_game_exact_on_mixed_nlh_plo4_segments() {
        let tmp = TempDir::new("v5056_mixed_quick_stats");
        let db_dir = tmp.0.join("mixed.pddb");
        let cfg_dir = tmp.0.join("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.sqlite");

        let (addr, srv_handle) = spawn_test_server(None, cfg_path).await;
        let open_db = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_dir.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_db.status, 200);

        // Upload 1 (Segment 1): pure NLH segment (`game_mask == 1`)
        // Hand 1: MixedReg raises preflop (VPIP=1, PFR=1), PureNlhPlayer folds (VPIP=0, PFR=0)
        // Hand 2: PureNlhPlayer raises preflop (VPIP=1, PFR=1), MixedReg raises? No, PureNlhPlayer raises vs VillainSB fold
        let hh_seg1 = "\
PokerStars Hand #99505601:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/02 10:00:00 UTC
Table 'Mixed1' 6-max Seat #1 is the button
Seat 1: MixedReg ($100.00 in chips)
Seat 2: PureNlhPlayer ($100.00 in chips)
PureNlhPlayer: posts small blind $0.50
MixedReg: posts big blind $1.00
*** HOLE CARDS ***
Dealt to MixedReg [Ah Kd]
PureNlhPlayer: folds
Uncalled bet ($0.50) returned to MixedReg
MixedReg collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0.00

PokerStars Hand #99505602:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/02 10:01:00 UTC
Table 'Mixed1' 6-max Seat #1 is the button
Seat 1: MixedReg ($100.00 in chips)
Seat 2: PureNlhPlayer ($100.00 in chips)
MixedReg: posts small blind $0.50
PureNlhPlayer: posts big blind $1.00
*** HOLE CARDS ***
Dealt to MixedReg [Qs Qh]
MixedReg: raises $1.50 to $2.50
PureNlhPlayer: calls $1.50
*** FLOP *** [2c 7d 9s]
PureNlhPlayer: checks
MixedReg: bets $2.00
PureNlhPlayer: folds
Uncalled bet ($2.00) returned to MixedReg
MixedReg collected $4.75 from pot
*** SUMMARY ***
Total pot $5.00 | Rake $0.25

";
        let f1 = tmp.0.join("seg1_nlh.txt");
        std::fs::write(&f1, hh_seg1).unwrap();
        let imp1 = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({ "path": f1.display().to_string(), "threads": 1 })),
        )
        .await;
        assert_eq!(imp1.status, 200);
        assert_eq!(imp1.json()["hands_inserted"], 2);

        // Upload 2 (Segment 2): mixed NLH + PLO4 segment (`game_mask == 3`)
        // Hand 3 (NLH): PureNlhPlayer calls? Let MixedReg call (VPIP=1, PFR=0) vs OppNlh raise!
        //   -> MixedReg NLH total across 3 NLH hands: acted=2 (walks in Hand 1? wait: PureNlh folded SB so MixedReg didn't act in H1, raised in H2, called in H3 -> NLH: hands=3, vpip_opps=2, vpip=2 (100%), pfr=1 (50%)!)
        // Hand 4 & 5 (PLO4): MixedReg folds preflop in both -> PLO4: hands=2, vpip_opps=2, vpip=0 (0%), pfr=0 (0%)!
        let hh_seg2 = "\
PokerStars Hand #99505603:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/02 10:02:00 UTC
Table 'Mixed2' 6-max Seat #1 is the button
Seat 1: OppNlh ($100.00 in chips)
Seat 2: MixedReg ($100.00 in chips)
OppNlh: posts small blind $0.50
MixedReg: posts big blind $1.00
*** HOLE CARDS ***
Dealt to MixedReg [Jd Td]
OppNlh: raises $1.50 to $2.50
MixedReg: calls $1.50
*** FLOP *** [3h 8c Ks]
MixedReg: checks
OppNlh: bets $2.00
MixedReg: folds
Uncalled bet ($2.00) returned to OppNlh
OppNlh collected $4.75 from pot
*** SUMMARY ***
Total pot $5.00 | Rake $0.25

PokerStars Hand #99505604:  Omaha Pot Limit ($0.50/$1.00 USD) - 2026/12/02 10:03:00 UTC
Table 'PloMixed' 6-max Seat #1 is the button
Seat 1: MixedReg ($100.00 in chips)
Seat 2: PloOpp ($100.00 in chips)
MixedReg: posts small blind $0.50
PloOpp: posts big blind $1.00
*** HOLE CARDS ***
Dealt to MixedReg [Ah As Kh Ks]
MixedReg: folds
Uncalled bet ($0.50) returned to PloOpp
PloOpp collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0.00

PokerStars Hand #99505605:  Omaha Pot Limit ($0.50/$1.00 USD) - 2026/12/02 10:04:00 UTC
Table 'PloMixed' 6-max Seat #1 is the button
Seat 1: MixedReg ($100.00 in chips)
Seat 2: PloOpp ($100.00 in chips)
MixedReg: posts small blind $0.50
PloOpp: posts big blind $1.00
*** HOLE CARDS ***
Dealt to MixedReg [Qh Qs Jh Js]
MixedReg: folds
Uncalled bet ($0.50) returned to PloOpp
PloOpp collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0.00

";
        let f2 = tmp.0.join("seg2_mixed.txt");
        std::fs::write(&f2, hh_seg2).unwrap();
        let imp2 = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({ "path": f2.display().to_string(), "threads": 1 })),
        )
        .await;
        assert_eq!(imp2.status, 200);
        assert_eq!(imp2.json()["hands_inserted"], 3);

        // Fetch UIDs of an NLH hand (#2/#3) and a PLO4 hand (#4)
        let pr = http_request(
            addr,
            "POST",
            "/api/research/pots-report/hand-uids",
            Some(&serde_json::json!({
                "subject": { "kind": "all" },
                "sort": "date_asc",
                "limit": 100
            })),
        )
        .await;
        assert_eq!(pr.status, 200);
        let uids: Vec<u64> = pr.json()["hand_uids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap())
            .collect();
        assert_eq!(uids.len(), 5);

        // Check NLH hand (uid[1] -> MixedReg raised, PureNlh called)
        let nlh_resp = http_request(addr, "GET", &format!("/api/hands/{}", uids[1]), None).await;
        assert_eq!(nlh_resp.status, 200);
        let nlh_seats = nlh_resp.json()["seats"].as_array().unwrap().clone();
        let mixed_nlh = nlh_seats
            .iter()
            .find(|s| s["player_name"] == "MixedReg")
            .unwrap();
        assert_eq!(mixed_nlh["live_stats"]["hands"], 3);
        assert!((mixed_nlh["live_stats"]["vpip_pct"].as_f64().unwrap() - 100.0).abs() < 0.01);
        assert!((mixed_nlh["live_stats"]["pfr_pct"].as_f64().unwrap() - 50.0).abs() < 0.01);

        let pure_nlh = nlh_seats
            .iter()
            .find(|s| s["player_name"] == "PureNlhPlayer")
            .unwrap();
        assert_eq!(pure_nlh["live_stats"]["hands"], 2);
        assert!((pure_nlh["live_stats"]["vpip_pct"].as_f64().unwrap() - 50.0).abs() < 0.01);
        assert!((pure_nlh["live_stats"]["pfr_pct"].as_f64().unwrap() - 0.0).abs() < 0.01);

        // Check PLO4 hand (uid[3] -> MixedReg folded preflop)
        let plo_resp = http_request(addr, "GET", &format!("/api/hands/{}", uids[3]), None).await;
        assert_eq!(plo_resp.status, 200);
        let plo_seats = plo_resp.json()["seats"].as_array().unwrap().clone();
        let mixed_plo = plo_seats
            .iter()
            .find(|s| s["player_name"] == "MixedReg")
            .unwrap();
        assert_eq!(mixed_plo["live_stats"]["hands"], 2);
        assert!((mixed_plo["live_stats"]["vpip_pct"].as_f64().unwrap() - 0.0).abs() < 0.01);
        assert!((mixed_plo["live_stats"]["pfr_pct"].as_f64().unwrap() - 0.0).abs() < 0.01);

        // Also check cooperative cancellation directly
        srv_handle.abort();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let db = pd_storage::Database::open_read_only(&db_dir).unwrap();
        let pid_mixed = nlh_seats
            .iter()
            .find(|s| s["player_name"] == "MixedReg")
            .unwrap()["player_id"]
            .as_u64()
            .unwrap();
        let cancel_err = crate::handlers_players::quick_stats_for_player_game_cancellable(
            &db,
            pid_mixed,
            pd_model::GameType::Nlh,
            &|| true,
        )
        .expect_err("cancelled quick_stats should return ApiError::cancelled");
        assert_eq!(cancel_err.status.as_u16(), 499);
    }

    #[tokio::test]
    async fn v5057_stats_catalog_deduplicates_portrait_aliases_while_preserving_legacy_lookup() {
        let tmp = TempDir::new("pd_server_v5057_catalog");
        let db_dir = tmp.0.join("db.pddb");
        let cfg_dir = tmp.0.join("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.sqlite");

        let (addr, _srv_handle) = spawn_test_server(None, cfg_path).await;
        let open_db = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_dir.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_db.status, 200);

        let save_cs = http_request(
            addr,
            "POST",
            "/api/stats/custom",
            Some(&serde_json::json!({
                "stat_id": "CUSTOM_EXPLOIT_STAT",
                "kind": "plain",
                "group": "CustomExploit",
                "plain": {
                    "scope": "Flop",
                    "action_kinds": ["bet"]
                }
            })),
        )
        .await;
        assert_eq!(save_cs.status, 200);

        let cat = http_request(addr, "GET", "/api/stats/catalog", None).await;
        assert_eq!(cat.status, 200);
        let stats = cat.json()["stats"].as_array().unwrap().clone();

        let mut seen_lower = std::collections::HashSet::new();
        for s in &stats {
            let id = s["id"].as_str().unwrap();
            assert!(
                seen_lower.insert(id.to_ascii_lowercase()),
                "duplicate stat id '{id}' in GET /api/stats/catalog"
            );
        }

        let has_id = |needle: &str| stats.iter().any(|s| s["id"].as_str() == Some(needle));
        assert_eq!(
            stats.len(),
            pd_stats::CORE_BUILTIN_STAT_IDS.len() + 1,
            "public /api/stats/catalog must expose ONLY the 48 canonical built-in stats + custom stats"
        );
        for core_expected in pd_stats::CORE_BUILTIN_STAT_IDS {
            assert!(
                has_id(core_expected),
                "expected core stat {core_expected} in GET /api/stats/catalog"
            );
        }
        assert!(has_id("CUSTOM_EXPLOIT_STAT"), "expected custom stat in GET /api/stats/catalog");

        for excluded in [
            "DONK_TURN",
            "DONK_RIVER",
            "WTSD_ALL_FLOPS",
            "WSD_ALL",
            "VPIP_H2N",
            "LIMP_H2N",
            "RFI_EP",
            "RFI_UTG",
            "RFI_UTG+1",
            "RFI_UTG+2",
            "STEAL",
            "BET_FLOP",
            "FOLD_TO_RAISE_FLOP",
            "Fold to CBet",
            "Fold to DBarrel",
            "Fold to TBarrel",
            "Triple Barrel Line",
            "3Bet",
            "W$SD",
        ] {
            assert!(
                !has_id(excluded),
                "slop/legacy stat '{excluded}' must NOT clutter GET /api/stats/catalog"
            );
        }

        // Legacy portrait-cubes aliases still resolve cleanly on /api/stats/def and /api/stats/inspect
        let def_cbet = http_request(addr, "GET", "/api/stats/def/Fold%20to%20CBet", None).await;
        assert_eq!(def_cbet.status, 200);
        assert_eq!(def_cbet.json()["id"], "Fold to CBet");

        let def_wsd = http_request(addr, "GET", "/api/stats/def/W%24SD", None).await;
        assert_eq!(def_wsd.status, 200);
        assert_eq!(def_wsd.json()["id"], "W$SD");

        let insp = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "Fold to CBet",
                "subject": { "kind": "all" }
            })),
        )
        .await;
        assert_eq!(insp.status, 200);
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn v5057_vychitka_preview_parallel_lazy_events_exact_and_cancellable() {
        let tmp = TempDir::new("pd_server_v5057_vychitka_preview");
        let db_dir = tmp.0.join("vych.pddb");
        let cfg_dir = tmp.0.join("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.sqlite");

        let (addr, _srv_handle) = spawn_test_server(None, cfg_path).await;
        let open_db = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_dir.display().to_string(),
                "create_if_missing": true,
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_db.status, 200);

        // Import 5 separate files -> 5 segments (triggers parallel Rayon branch `>= 4` in fold_player_hands_lazy_events_parallel)
        let hh_files = [
            // 1) Normal known-card MTT NLH hand with voluntary decision (`VYCHITKA_DEFINITELY_HAD_DECISION_FLAGS` fast path)
            "PokerStars Hand #88505701: Tournament #77505701, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/12/01 12:01:00 UTC
Table '77505701 1' 6-max Seat #1 is the button
Seat 1: VychHero (10000 in chips)
Seat 2: VychOpp (10000 in chips)
VychHero: posts small blind 50
VychOpp: posts big blind 100
*** HOLE CARDS ***
Dealt to VychHero [As Kd]
VychHero: raises 150 to 250
VychOpp: folds
Uncalled bet (150) returned to VychHero
VychHero collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
",
            // 2) Mining hand where VychHero's hole cards are hidden (`skipped_no_cards`)
            "PokerStars Hand #88505702: Tournament #77505701, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/12/01 12:02:00 UTC
Table '77505701 1' 6-max Seat #2 is the button
Seat 1: VychHero (10000 in chips)
Seat 2: VychOpp (10000 in chips)
VychOpp: posts small blind 50
VychHero: posts big blind 100
*** HOLE CARDS ***
Dealt to VychOpp [Ah Kh]
VychOpp: raises 150 to 250
VychHero: folds
Uncalled bet (150) returned to VychOpp
VychOpp collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
",
            // 3) BB walk with known hole cards -> 0 decisions (`skipped_no_decision`)
            "PokerStars Hand #88505703: Tournament #77505701, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/12/01 12:03:00 UTC
Table '77505701 1' 6-max Seat #2 is the button
Seat 1: VychHero (10000 in chips)
Seat 2: VychOpp (10000 in chips)
VychOpp: posts small blind 50
VychHero: posts big blind 100
*** HOLE CARDS ***
Dealt to VychHero [Qs Qh]
VychOpp: folds
Uncalled bet (50) returned to VychHero
VychHero collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
",
            // 4) Forced blind auto-all-in with known hole cards -> 0 decisions (`skipped_no_decision`)
            "PokerStars Hand #88505704: Tournament #77505701, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/12/01 12:04:00 UTC
Table '77505701 1' 6-max Seat #2 is the button
Seat 1: VychHero (90 in chips)
Seat 2: VychOpp (10000 in chips)
VychOpp: posts small blind 50
VychHero: posts big blind 90 and is all-in
*** HOLE CARDS ***
Dealt to VychHero [Tc Th]
Dealt to VychOpp [2c 7s]
VychOpp: calls 40
*** FLOP *** [As Kd 4h]
*** TURN *** [As Kd 4h] [9c]
*** RIVER *** [As Kd 4h 9c] [3d]
*** SHOW DOWN ***
VychOpp: shows [2c 7s] (high card Ace)
VychHero: shows [Tc Th] (a pair of Tens)
VychHero collected 180 from pot
*** SUMMARY ***
Total pot 180 | Rake 0
",
            // 5) Limped-pot BB free check + fold vs non-PFA flop bet: ZERO fast preflop_flags bits set,
            //    must fall back to lazy events.zst check and count as eligible!
            "PokerStars Hand #88505705: Tournament #77505701, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/12/01 12:05:00 UTC
Table '77505701 1' 6-max Seat #2 is the button
Seat 1: VychHero (10000 in chips)
Seat 2: VychOpp (10000 in chips)
VychOpp: posts small blind 50
VychHero: posts big blind 100
*** HOLE CARDS ***
Dealt to VychHero [8c 8d]
VychOpp: calls 50
VychHero: checks
*** FLOP *** [Ah Kc 2d]
VychHero: checks
VychOpp: bets 100
VychHero: folds
Uncalled bet (100) returned to VychOpp
VychOpp collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
",
        ];

        for (idx, hh) in hh_files.iter().enumerate() {
            let p = tmp.0.join(format!("vych_seg_{idx}.txt"));
            std::fs::write(&p, hh).unwrap();
            let imp = http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({
                    "path": p.display().to_string(),
                    "store_raw_text": false,
                    "threads": 1
                })),
            )
            .await;
            assert_eq!(imp.status, 200);
            assert_eq!(imp.json()["hands_inserted"], 1);
        }

        let pl = http_request(addr, "GET", "/api/players?q=vychhero", None).await;
        assert_eq!(pl.status, 200);
        let hero_pid = pl.json()["players"][0]["player_id"].as_u64().unwrap();

        let prev = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "include_already_sent": false,
                "max_hands": 100000
            })),
        )
        .await;
        assert_eq!(prev.status, 200);
        let j = prev.json();
        assert_eq!(j["total_scanned"], 5);
        assert_eq!(j["skipped_no_cards"], 1);
        assert_eq!(j["skipped_no_decision"], 2);
        assert_eq!(j["eligible_mtt_nlh"], 2);
        assert_eq!(j["new_to_send"], 2);
        assert_eq!(j["will_send"], 2);

        // Verify storage-level lazy-event parallel scan cancels immediately when requested.
        let ro_db = pd_storage::Database::open_read_only(&db_dir).unwrap();
        let cancelled = ro_db
            .fold_player_hands_lazy_events_parallel(hero_pid, &|| true, || 0u64, |c, _, _, _| {
                *c += 1;
            })
            .unwrap();
        assert!(cancelled.is_none());
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn v5058_ggpoker_original_mtt_vychitka_export_multi_collect_and_starter_upgrade() {
        let tmp = TempDir::new("pd_server_v5058_fixes");
        let db_dir = tmp.0.join("db.pddb");
        let cfg_dir = tmp.0.join("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.sqlite");

        // Pre-seed legacy unedited 6-row starter popup + a customized starter popup copy
        {
            let mut cfg = pd_storage::GlobalConfigStore::open_or_create(&cfg_path).unwrap();
            let legacy_starter = serde_json::json!({
                "source_format": "starter_oss",
                "id": "starter-nlh",
                "name": "Starter Cash & MTT (NLH)",
                "is_hud": false,
                "was_encrypted": false,
                "layout_version": pd_h2n::CURRENT_POPUP_LAYOUT_VERSION,
                "pages": [
                    {
                        "id": "starter_preflop",
                        "title": "Overview & Preflop",
                        "path": "Overview & Preflop",
                        "tab_id": 1,
                        "rows": 12,
                        "cols": 8,
                        "cells": (0..59).map(|i| {
                            if i == 0 {
                                serde_json::to_value(pd_h2n::starter_stat(0, 0, "RFI_UTG", None)).unwrap()
                            } else {
                                serde_json::to_value(pd_h2n::starter_text(0, 1, 1, "x", false)).unwrap()
                            }
                        }).collect::<Vec<_>>()
                    },
                    {
                        "id": "starter_postflop",
                        "title": "Postflop & C-Bet",
                        "path": "Postflop & C-Bet",
                        "tab_id": 2,
                        "rows": 12,
                        "cols": 4,
                        "cells": (0..46)
                            .map(|_| serde_json::to_value(pd_h2n::starter_text(0, 0, 1, "x", false)).unwrap())
                            .collect::<Vec<_>>()
                    }
                ]
            });
            cfg.upsert_popup(
                "Starter Cash & MTT (NLH)",
                "starter",
                &serde_json::to_string(&legacy_starter).unwrap(),
                "{}",
            )
            .unwrap();
        }

        // Pre-seed a DB with a simulated legacy pre-5.0.58 multi-collect hand (2nd Collect own_stack_before == 0)
        {
            let mut seed_db = pd_storage::Database::open_or_create(&db_dir).unwrap();
            const U: i64 = 10_000;
            let mut ch = pd_model::canonicalize_and_verify(
                pd_model::RawParsedHand {
                    room: pd_model::Room::GGPoker,
                    room_hand_id: "TM6731671557".into(),
                    tournament_id: Some("999".into()),
                    table_name: "LegacyTable".into(),
                    game_type: pd_model::GameType::Nlh,
                    format: pd_model::GameFormat::Mtt,
                    currency: pd_model::Currency::Chips,
                    table_max: 6,
                    button_seat: 1,
                    timestamp_utc: 1_745_300_000,
                    sb_units: 5_000 * U,
                    bb_units: 10_000 * U,
                    ante_units: 0,
                    straddle_units: 0,
                    buyin_cents: 1_000,
                    bounty_pool_cents: 0,
                    tournament_level: 1,
                    rake_units: 0,
                    splash_fee_units: 0,
                    splash_dropped_units: 0,
                    jackpot_units: 0,
                    cashout_fee_units: 0,
                    total_pot_reported: None,
                    is_rit: false,
                    is_two_boards: false,
                    is_bomb_pot: false,
                    buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
                    seats: vec![
                        pd_model::RawSeat {
                            seat_no: 1,
                            player_name: "Hero".into(),
                            starting_stack: 108_189 * U,
                            bounty: 0,
                            hole_cards: pd_model::HoleCards::parse_tokens("As Ks"),
                            is_hero: true,
                            is_sitting_out: false,
                            showed_hand: true,
                            mucked_hand: false,
                        },
                        pd_model::RawSeat {
                            seat_no: 2,
                            player_name: "Villain".into(),
                            starting_stack: 108_189 * U,
                            bounty: 0,
                            hole_cards: pd_model::HoleCards::parse_tokens("Qh Qd"),
                            is_hero: false,
                            is_sitting_out: false,
                            showed_hand: true,
                            mucked_hand: false,
                        },
                    ],
                    events: vec![
                        pd_model::RawEvent::simple(1, pd_model::Street::Preflop, pd_model::ActionKind::PostSb, 5_000 * U),
                        pd_model::RawEvent::simple(2, pd_model::Street::Preflop, pd_model::ActionKind::PostBb, 10_000 * U),
                        pd_model::RawEvent::simple(1, pd_model::Street::Preflop, pd_model::ActionKind::AllIn, 103_189 * U),
                        pd_model::RawEvent::simple(2, pd_model::Street::Preflop, pd_model::ActionKind::Call, 98_189 * U),
                        pd_model::RawEvent::simple(1, pd_model::Street::Showdown, pd_model::ActionKind::Collect, 171_122 * U),
                        pd_model::RawEvent::simple(1, pd_model::Street::Showdown, pd_model::ActionKind::Collect, 45_256 * U),
                    ],
                    boards: pd_model::BoardSet::EMPTY,
                    raw_text: "Poker Hand #TM6731671557: Tournament #999, $10+$1 Hold'em No Limit - Level1(5,000/10,000) - 2026/12/04 10:00:00".into(),
                },
                32_770,
                1,
            )
            .unwrap();
            // Force legacy behavior on 2nd Collect event: own_stack_before == 0 on disk!
            for ev in &mut ch.events {
                if pd_model::ActionKind::from_u8(ev.action) == pd_model::ActionKind::Collect {
                    ev.own_stack_before = 0;
                }
            }
            seed_db.ingest_hands("legacy_seed", vec![ch], vec![]).unwrap();
        }

        let (addr, srv_handle) = spawn_test_server(None, cfg_path.clone()).await;
        let open_db = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_dir.display().to_string(),
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_db.status, 200);

        // Import real GGPoker Tournament raw hand with Hero & two collects (426534 + 65308)
        let gg_hh = "Poker Hand #TM6731547244: Tournament #249218499, $10+$1 Hold'em No Limit - Level22(5,000/10,000) - 2026/12/04 12:30:00
Table '42' 6-max Seat #1 is the button
Seat 1: Hero (245,921 in chips)
Seat 2: Op1 (245,921 in chips)
Op1: posts small blind 5,000
Hero: posts big blind 10,000
*** HOLE CARDS ***
Dealt to Hero [As Ks]
Op1: raises 235,921 to 245,921 and is all-in
Hero: calls 235,921 and is all-in
*** FLOP *** [Tc 7d 9h]
*** TURN *** [Tc 7d 9h] [Jc]
*** RIVER *** [Tc 7d 9h Jc] [Qs]
*** SHOWDOWN ***
Op1: shows [Qh Qd]
Hero: shows [As Ks]
Hero collected 426,534 from main pot
Hero collected 65,308 from side pot
*** SUMMARY ***
Total pot 491,842 | Rake 0
Board [Tc 7d 9h Jc Qs]
Seat 1: Hero (button) (big blind) showed [As Ks] and won (491,842)
Seat 2: Op1 (small blind) showed [Qh Qd] and lost

Poker Hand #TM6731671558: Tournament #249218888, Bounty Hunters Deepstack Turbo $21.60 Hold'em No Limit - Level10(500/1,000) - 2026/12/04 13:15:00
Table '19' 8-max Seat #1 is the button
Seat 1: Hero (42,000 in chips)
Seat 2: VillSB (19,000 in chips)
Seat 3: VillBB (35,000 in chips)
Hero: posts the ante 125
VillSB: posts the ante 125
VillBB: posts the ante 125
VillSB: posts small blind 500
VillBB: posts big blind 1,000
*** HOLE CARDS ***
Dealt to Hero [Ac Jc]
Hero: raises 1,200 to 2,200
VillSB: folds
VillBB: calls 1,200
*** FLOP *** [Js 8d 3c]
VillBB: checks
Hero: bets 1,650
VillBB: calls 1,650
*** TURN *** [Js 8d 3c] [2h]
VillBB: checks
Hero: checks
*** RIVER *** [Js 8d 3c 2h] [9d]
VillBB: checks
Hero: bets 4,400
VillBB: folds
Uncalled bet (4,400) returned to Hero
Hero collected 8,575 from pot
*** SUMMARY ***
Total pot 8,575 | Rake 0
Board [Js 8d 3c 2h 9d]
Seat 1: Hero (button) collected (8,575)
Seat 2: VillSB (small blind) folded before Flop (didn't bet)
Seat 3: VillBB (big blind) folded on the River
";
        let gg_path = tmp.0.join("gg_orig_mtt.txt");
        std::fs::write(&gg_path, gg_hh).unwrap();
        let imp = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({
                "path": gg_path.display().to_string(),
                "store_raw_text": true,
                "threads": 1
            })),
        )
        .await;
        assert_eq!(imp.status, 200);
        assert_eq!(imp.json()["hands_inserted"], 2);

        let pr = http_request(
            addr,
            "POST",
            "/api/research/pots-report/hand-uids",
            Some(&serde_json::json!({ "subject": { "kind": "all" }, "sort": "date_asc", "limit": 10 })),
        )
        .await;
        let uids: Vec<u64> = pr.json()["hand_uids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap())
            .collect();
        assert_eq!(uids.len(), 3);

        // Verify BOTH legacy and fresh multi-collect hands accumulate own_stack_after cleanly!
        for (uid, expected_after) in [(uids[0], 216_378.0), (uids[1], 491_842.0)] {
            let det = http_request(addr, "GET", &format!("/api/hands/{uid}"), None).await;
            assert_eq!(det.status, 200);
            let det_json = det.json();
            let collects: Vec<&serde_json::Value> = det_json["steps"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|s| s["action"] == "collect")
                .collect();
            assert_eq!(collects.len(), 2);
            let final_after = collects[1]["own_stack_after"].as_f64().unwrap();
            assert!((final_after - expected_after).abs() < 0.01, "got {final_after}, expected {expected_after}");
        }

        // Verify exported GGPoker tournament hands start with pure numeric `PokerStars Hand #<digits>:`
        let ro_db = pd_storage::Database::open_read_only(&db_dir).unwrap();
        let stored_new = ro_db.get_hand_by_uid(uids[1]).unwrap().unwrap();
        let stored_pko = ro_db.get_hand_by_uid(uids[2]).unwrap().unwrap();
        let hero_pid = stored_new.players[0].player_id;
        let (ps_id, hn, hh) = crate::handlers_bulochka::format_hand_as_ps_tournament_utc(&ro_db, &stored_new, hero_pid).unwrap();
        assert_eq!(ps_id, "6731547244");
        assert_eq!(hn, "Hero");
        assert!(hh.starts_with("PokerStars Hand #6731547244: Tournament #"));
        assert!(hh.contains("Dealt to Hero ["));

        let (ps_id_pko, hn_pko, hh_pko) = crate::handlers_bulochka::format_hand_as_ps_tournament_utc(&ro_db, &stored_pko, hero_pid).unwrap();
        assert_eq!(ps_id_pko, "6731671558");
        assert_eq!(hn_pko, "Hero");
        assert!(hh_pko.starts_with("PokerStars Hand #6731671558: Tournament #"));
        assert!(hh_pko.contains("Dealt to Hero ["));

        if let Ok(out_path) = std::env::var("PD_V5058_EXPORT_OUT") {
            let trimmed = out_path.trim();
            if !trimmed.is_empty() {
                std::fs::write(trimmed, format!("{hh}\n\n{hh_pko}\n")).unwrap();
            }
        }

        // Verify remote numeric hand ID dedup maps back to local `Room::GGPoker` `TM6731547244`
        let cands = crate::handlers_bulochka::candidate_dedup_keys_for_remote_hand(Some("GGPoker"), "6731547244");
        assert!(cands.contains(&pd_model::compute_hand_dedup_key(pd_model::Room::GGPoker, "TM6731547244")));

        // Shut down server briefly so CLI/direct DB write is not blocked by active `.write.lock` (FFI-103),
        // then verify failed zero-charge upload auto-releases hands in get_bulochka_sent_hand_uids + delete_bulochka_sent_hands_for_upload
        srv_handle.abort();
        let _ = srv_handle.await;
        {
            let rw = pd_storage::Database::open_or_create(&db_dir).unwrap();
            rw.upsert_bulochka_upload(&pd_storage::BulochkaUploadRecord {
                remote_upload_id: "err_up_1".into(),
                name: "H2N5 Hero (ggpoker)".into(),
                subject_label: "Hero".into(),
                hero_player_id: hero_pid,
                hero_nick: "Hero".into(),
                status: "error".into(),
                hands_sent: 1,
                hands_parsed: 0,
                mistakes_count: 0,
                charged_hands: 0,
                error_text: "В файлах не нашлось турнирных раздач".into(),
                created_at: 100,
                updated_at: 101,
            })
            .unwrap();
            rw.record_bulochka_sent_hands_entries("err_up_1", &[(uids[1], hero_pid, "TM6731547244".into())])
                .unwrap();
            let sent = rw.get_bulochka_sent_hand_uids(hero_pid).unwrap();
            assert!(!sent.contains(&uids[1]), "errored zero-charge upload must not lock hands");
            assert_eq!(rw.delete_bulochka_sent_hands_for_upload("err_up_1").unwrap(), 1);
        }

        let (addr, srv_handle2) = spawn_test_server(None, cfg_path).await;
        let reopen_db = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_dir.display().to_string(),
                "create_if_missing": false,
                "activate": true
            })),
        )
        .await;
        assert_eq!(reopen_db.status, 200);

        // Verify legacy 2-page starter popup auto-upgrades to clean 2-page Starter Demo (48 core stats, no legacy overlaps)
        let pops = http_request(addr, "GET", "/api/popups", None).await;
        assert_eq!(pops.status, 200);
        let starter_id = pops.json()["popups"][0]["popup_id"].as_i64().unwrap();
        let pop_detail = http_request(addr, "GET", &format!("/api/popups/{starter_id}"), None).await;
        assert_eq!(pop_detail.status, 200);
        let pop_j = pop_detail.json();
        assert_eq!(pop_j["name"], "Starter Demo (NLH)");
        let pages = pop_j["pages"].as_array().unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0]["id"], "starter_preflop");
        assert_eq!(pages[1]["id"], "starter_postflop");
        let p0_cells = pages[0]["cells"].as_array().unwrap().clone();
        let p1_cells = pages[1]["cells"].as_array().unwrap().clone();
        assert!(p0_cells.iter().any(|c| c["stat_id"] == "RFI_EP1"));
        assert!(p0_cells.iter().any(|c| c["stat_id"] == "RFI_EP2"));
        assert!(p0_cells.iter().any(|c| c["stat_id"] == "RFI_MP"));
        assert!(p0_cells.iter().any(|c| c["stat_id"] == "RFI_HU"));
        assert!(p1_cells.iter().any(|c| c["stat_id"] == "CBET_FLOP"));
        assert!(p1_cells.iter().any(|c| c["stat_id"] == "PROBE_RIVER"));
        assert!(p1_cells.iter().any(|c| c["stat_id"] == "FLOAT_RIVER"));
        for removed in ["DONK_TURN", "RFI_UTG", "RFI_UTG+1", "RFI_UTG+2", "RFI_EP", "STEAL"] {
            assert!(
                !p0_cells.iter().any(|c| c["stat_id"] == removed)
                    && !p1_cells.iter().any(|c| c["stat_id"] == removed),
                "starter demo must NOT include legacy stat {removed}"
            );
        }

        // Verify editing a starter popup switches its source to "custom" and preserves edits
        let mut raw_pop = http_request(addr, "GET", &format!("/api/popups/{starter_id}/raw"), None).await.json();
        raw_pop["popup"]["description"] = serde_json::json!("User customized");
        let upd_payload = serde_json::json!({
            "popup": raw_pop["popup"],
            "name": raw_pop["name"],
            "theme": raw_pop["theme"],
        });
        let upd = http_request(addr, "PUT", &format!("/api/popups/{starter_id}"), Some(&upd_payload)).await;
        assert_eq!(upd.status, 200);
        assert_eq!(upd.json()["popup"]["source"], "custom");
        srv_handle2.abort();
        let _ = srv_handle2.await;
    }

    #[tokio::test]
    async fn eva_diagnostics_seven_filters_and_sibling_end_to_end_live_vm() {
        use pd_h2n::{
            compile_h2n_expression_with_catalog, compile_h2n_filter, ActionInFilter, ActionParam,
            ActionRow, ExpressionStatEntity, FilterEntity, H2nActionType, H2nStreet,
            MultiEntityHeader, RangeF64, StatisticalExpression, StreetDetails, StreetFilter,
        };
        use pd_stats::{QueryFilter, StatEngine, StatRegistry, Subject};
        use std::collections::{BTreeMap, BTreeSet};

        let tmp = TempDir::new("eva_seven_filters_e2e");
        let db_dir = tmp.0.join("eva.pddb");

        // 11 realistic PokerStars 6-max (plus 1 HU 2-max) hands covering EVERY EVA filter,
        // exact ActionProfit node EV, L-c NA pot expression, negative contiguous suffix control,
        // same-villain across Hero, no-Hero target street, and preflop all-in runout!
        //
        // Table layout (6-max): Seat 1=BTN, Seat 2=SB, Seat 3=BB, Seat 4=UTG, Seat 5=HJ, Seat 6=CO
        // Table layout (2-max): Seat 1=SB/BTN, Seat 2=BB
        let hh = "\
PokerStars Hand #9900001001:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/05 12:00:01 ET
Table 'EVA6' 6-max Seat #1 is the button
Seat 1: BTN ($100.00 in chips)
Seat 2: SB ($100.00 in chips)
Seat 3: Hero ($100.00 in chips)
Seat 4: UTG ($100.00 in chips)
Seat 5: HJ ($100.00 in chips)
Seat 6: CO ($100.00 in chips)
SB: posts small blind $0.50
Hero: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Ah Kd]
UTG: raises $1.50 to $2.50
HJ: folds
CO: folds
BTN: folds
SB: folds
Hero: calls $1.50
*** FLOP *** [As 7d 2c]
Hero: checks
UTG: bets $2.00
Hero: folds
Uncalled bet ($2.00) returned to UTG
UTG collected $5.50 from pot
*** SUMMARY ***
Total pot $5.50 | Rake $0.00
Board [As 7d 2c]
Seat 3: Hero (big blind) folded on the Flop

PokerStars Hand #9900001002:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/05 12:00:02 ET
Table 'EVA6' 6-max Seat #1 is the button
Seat 1: BTN ($100.00 in chips)
Seat 2: Hero ($100.00 in chips)
Seat 3: BB ($100.00 in chips)
Seat 4: UTG ($100.00 in chips)
Seat 5: HJ ($100.00 in chips)
Seat 6: CO ($100.00 in chips)
Hero: posts small blind $0.50
BB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Qh Js]
UTG: folds
HJ: folds
CO: folds
BTN: folds
Hero: calls $0.50
BB: raises $2.50 to $3.50
Hero: calls $2.50
*** FLOP *** [Qd 8c 3h]
Hero: checks
BB: checks
*** TURN *** [Qd 8c 3h] [2s]
Hero: checks
BB: checks
*** RIVER *** [Qd 8c 3h 2s] [4d]
Hero: checks
BB: checks
*** SHOW DOWN ***
Hero: shows [Qh Js] (a pair of Queens)
BB: mucks hand
Hero collected $7.00 from pot
*** SUMMARY ***
Total pot $7.00 | Rake $0.00
Board [Qd 8c 3h 2s 4d]
Seat 2: Hero (small blind) collected ($7.00)

PokerStars Hand #9900001003:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/05 12:00:03 ET
Table 'EVA_HU' 2-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: BB ($100.00 in chips)
Hero: posts small blind $0.50
BB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [9s 9c]
Hero: calls $0.50
BB: raises $2.00 to $3.00
Hero: calls $2.00
*** FLOP *** [7s 4c 2d]
BB: checks
Hero: checks
*** TURN *** [7s 4c 2d] [Jd]
BB: checks
Hero: checks
*** RIVER *** [7s 4c 2d Jd] [Kc]
BB: checks
Hero: checks
*** SHOW DOWN ***
BB: shows [Ks Qc] (a pair of Kings)
Hero: mucks hand
BB collected $6.00 from pot
*** SUMMARY ***
Total pot $6.00 | Rake $0.00
Board [7s 4c 2d Jd Kc]
Seat 2: BB (big blind) collected ($6.00)

PokerStars Hand #9900001004:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/05 12:00:04 ET
Table 'EVA6' 6-max Seat #1 is the button
Seat 1: BTN ($100.00 in chips)
Seat 2: SB ($100.00 in chips)
Seat 3: BB ($100.00 in chips)
Seat 4: UTG ($100.00 in chips)
Seat 5: HJ ($100.00 in chips)
Seat 6: Hero ($100.00 in chips)
SB: posts small blind $0.50
BB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Kc Qd]
UTG: folds
HJ: folds
Hero: raises $1.50 to $2.50
BTN: folds
SB: folds
BB: calls $1.50
*** FLOP *** [Kh 8d 2s]
BB: checks
Hero: bets $2.00
BB: calls $2.00
*** TURN *** [Kh 8d 2s] [3d]
BB: checks
Hero: checks
*** RIVER *** [Kh 8d 2s 3d] [4s]
BB: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [Kc Qd] (a pair of Kings)
BB: mucks hand
Hero collected $9.50 from pot
*** SUMMARY ***
Total pot $9.50 | Rake $0.00
Board [Kh 8d 2s 3d 4s]
Seat 6: Hero (cutoff) collected ($9.50)

PokerStars Hand #9900001005:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/05 12:00:05 ET
Table 'EVA6' 6-max Seat #1 is the button
Seat 1: BTN ($100.00 in chips)
Seat 2: SB ($100.00 in chips)
Seat 3: BB ($100.00 in chips)
Seat 4: Hero ($100.00 in chips)
Seat 5: HJ ($100.00 in chips)
Seat 6: CO ($100.00 in chips)
SB: posts small blind $0.50
BB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Ac Jc]
Hero: raises $1.50 to $2.50
HJ: folds
CO: calls $2.50
BTN: folds
SB: folds
BB: folds
*** FLOP *** [Ad 9c 4h]
Hero: checks
CO: checks
*** TURN *** [Ad 9c 4h] [5d]
Hero: checks
CO: checks
*** RIVER *** [Ad 9c 4h 5d] [2c]
Hero: checks
CO: checks
*** SHOW DOWN ***
Hero: shows [Ac Jc] (a pair of Aces)
CO: mucks hand
Hero collected $6.50 from pot
*** SUMMARY ***
Total pot $6.50 | Rake $0.00
Board [Ad 9c 4h 5d 2c]
Seat 4: Hero (UTG) collected ($6.50)

PokerStars Hand #9900001006:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/05 12:00:06 ET
Table 'EVA6' 6-max Seat #1 is the button
Seat 1: BTN ($100.00 in chips)
Seat 2: SB ($100.00 in chips)
Seat 3: BB ($100.00 in chips)
Seat 4: UTG ($100.00 in chips)
Seat 5: HJ ($100.00 in chips)
Seat 6: Hero ($100.00 in chips)
SB: posts small blind $0.50
BB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Tc Th]
UTG: raises $1.50 to $2.50
HJ: folds
Hero: calls $2.50
BTN: folds
SB: calls $2.00
BB: folds
*** FLOP *** [Ts 6c 2d]
SB: checks
UTG: checks
Hero: checks
*** TURN *** [Ts 6c 2d] [4c]
SB: checks
UTG: checks
Hero: checks
*** RIVER *** [Ts 6c 2d 4c] [8h]
SB: checks
UTG: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [Tc Th] (three of a kind, Tens)
SB: mucks hand
UTG: mucks hand
Hero collected $8.50 from pot
*** SUMMARY ***
Total pot $8.50 | Rake $0.00
Board [Ts 6c 2d 4c 8h]
Seat 6: Hero (cutoff) collected ($8.50)

PokerStars Hand #9900001007:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/05 12:00:07 ET
Table 'EVA6' 6-max Seat #1 is the button
Seat 1: BTN ($100.00 in chips)
Seat 2: SB ($100.00 in chips)
Seat 3: BB ($100.00 in chips)
Seat 4: UTG ($100.00 in chips)
Seat 5: HJ ($100.00 in chips)
Seat 6: Hero ($100.00 in chips)
SB: posts small blind $0.50
BB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [9d 9h]
UTG: raises $1.50 to $2.50
HJ: folds
Hero: calls $2.50
BTN: folds
SB: folds
BB: calls $1.50
*** FLOP *** [9s 5c 2h]
BB: checks
UTG: checks
Hero: checks
*** TURN *** [9s 5c 2h] [Jd]
BB: checks
UTG: checks
Hero: checks
*** RIVER *** [9s 5c 2h Jd] [3s]
BB: checks
UTG: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [9d 9h] (three of a kind, Nines)
BB: mucks hand
UTG: mucks hand
Hero collected $8.00 from pot
*** SUMMARY ***
Total pot $8.00 | Rake $0.00
Board [9s 5c 2h Jd 3s]
Seat 6: Hero (cutoff) collected ($8.00)

PokerStars Hand #9900001008:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/05 12:00:08 ET
Table 'EVA6' 6-max Seat #1 is the button
Seat 1: BTN ($100.00 in chips)
Seat 2: SB ($100.00 in chips)
Seat 3: BB ($100.00 in chips)
Seat 4: UTG ($100.00 in chips)
Seat 5: HJ ($100.00 in chips)
Seat 6: Hero ($100.00 in chips)
SB: posts small blind $0.50
BB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [8c 8h]
UTG: raises $1.50 to $2.50
HJ: folds
Hero: calls $2.50
BTN: folds
SB: calls $2.00
BB: calls $1.50
*** FLOP *** [8d 4s 2c]
SB: checks
BB: checks
UTG: checks
Hero: checks
*** TURN *** [8d 4s 2c] [Ks]
SB: checks
BB: checks
UTG: checks
Hero: checks
*** RIVER *** [8d 4s 2c Ks] [7d]
SB: checks
BB: checks
UTG: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [8c 8h] (three of a kind, Eights)
SB: mucks hand
BB: mucks hand
UTG: mucks hand
Hero collected $10.00 from pot
*** SUMMARY ***
Total pot $10.00 | Rake $0.00
Board [8d 4s 2c Ks 7d]
Seat 6: Hero (cutoff) collected ($10.00)

PokerStars Hand #9900001009:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/05 12:00:09 ET
Table 'EVA6' 6-max Seat #1 is the button
Seat 1: BTN ($100.00 in chips)
Seat 2: SB ($100.00 in chips)
Seat 3: BB ($100.00 in chips)
Seat 4: UTG ($100.00 in chips)
Seat 5: Hero ($100.00 in chips)
Seat 6: CO ($100.00 in chips)
SB: posts small blind $0.50
BB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [7c 7h]
UTG: raises $1.50 to $2.50
Hero: calls $2.50
CO: calls $2.50
BTN: folds
SB: calls $2.00
BB: folds
*** FLOP *** [7s 3c 2d]
SB: checks
UTG: checks
Hero: checks
CO: checks
*** TURN *** [7s 3c 2d] [Qd]
SB: checks
UTG: checks
Hero: checks
CO: checks
*** RIVER *** [7s 3c 2d Qd] [9s]
SB: checks
UTG: checks
Hero: checks
CO: checks
*** SHOW DOWN ***
Hero: shows [7c 7h] (three of a kind, Sevens)
SB: mucks hand
UTG: mucks hand
CO: mucks hand
Hero collected $11.00 from pot
*** SUMMARY ***
Total pot $11.00 | Rake $0.00
Board [7s 3c 2d Qd 9s]
Seat 5: Hero (hijack) collected ($11.00)

PokerStars Hand #9900001010:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/05 12:00:10 ET
Table 'EVA6' 6-max Seat #1 is the button
Seat 1: BTN ($100.00 in chips)
Seat 2: SB ($100.00 in chips)
Seat 3: Hero ($100.00 in chips)
Seat 4: UTG ($100.00 in chips)
Seat 5: HJ ($100.00 in chips)
Seat 6: CO ($100.00 in chips)
SB: posts small blind $0.50
Hero: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [6s 6d]
UTG: raises $1.50 to $2.50
HJ: folds
CO: folds
BTN: folds
SB: folds
Hero: folds
Uncalled bet ($1.50) returned to UTG
UTG collected $2.50 from pot
*** SUMMARY ***
Total pot $2.50 | Rake $0.00
Seat 3: Hero (big blind) folded before Flop

PokerStars Hand #9900001011:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/05 12:00:11 ET
Table 'EVA6' 6-max Seat #1 is the button
Seat 1: BTN ($100.00 in chips)
Seat 2: SB ($100.00 in chips)
Seat 3: BB ($100.00 in chips)
Seat 4: UTG ($100.00 in chips)
Seat 5: HJ ($100.00 in chips)
Seat 6: Hero ($100.00 in chips)
SB: posts small blind $0.50
BB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Ad Ah]
UTG: folds
HJ: folds
Hero: raises $1.50 to $2.50
BTN: folds
SB: folds
BB: calls $1.50
*** FLOP *** [As 4d 2h]
BB: bets $3.00
Hero: calls $3.00
*** TURN *** [As 4d 2h] [8c]
BB: checks
Hero: checks
*** RIVER *** [As 4d 2h 8c] [Jd]
BB: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [Ad Ah] (three of a kind, Aces)
BB: mucks hand
Hero collected $11.50 from pot
*** SUMMARY ***
Total pot $11.50 | Rake $0.00
Board [As 4d 2h 8c Jd]
Seat 6: Hero (cutoff) collected ($11.50)
";

        let canonical_hands: Vec<pd_model::CanonicalHand> = hh
            .replace("\r\n", "\n")
            .split("\n\n")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .enumerate()
            .map(|(i, chunk)| {
                let raw = pd_parsers::parse_hand_auto(chunk).unwrap();
                let mut ch = pd_model::canonicalize_and_verify(raw, (i as u64) + 1, 1).unwrap();
                pd_equity::classify::enrich_hand(&mut ch);
                ch
            })
            .collect();
        assert_eq!(canonical_hands.len(), 11);
        let mut db = pd_storage::Database::open_or_create(&db_dir).unwrap();
        db.ingest_hands("eva_suite", canonical_hands, vec![]).unwrap();
        let ro = pd_storage::Database::open_read_only(&db_dir).unwrap();
        let hero_id = ro.resolve_player_id(pd_model::Room::PokerStars, "Hero").unwrap().unwrap();

        let eva_json = r#"{
          "-1919422402": {
            "header": { "id": -1919422402, "name": "v1R_BBvR_Free" },
            "streets": [
              {
                "street": "PRE",
                "branches": [{
                  "actions": [
                    { "action_type": "Raise", "is_players_action": false, "positions_mask": 2044, "params": [{ "id": 0, "value": 1.0 }, { "id": 35, "value": 1.0 }] },
                    { "action_type": "Call", "is_players_action": true, "positions_mask": 1, "params": [{ "id": 1, "value": 1.0 }] }
                  ]
                }]
              },
              {
                "street": "FLOP",
                "details": { "initial_players_count": { "left": 2.0, "right": 2.0 }, "initial_pot": { "left": 0.0 } },
                "branches": []
              }
            ]
          },
          "835407624": {
            "header": { "id": 835407624, "name": "SB_Limp-Call_Pot" },
            "streets": [
              {
                "street": "PRE",
                "details": { "initial_players_count": { "left": 3.0, "right": 9.0 }, "initial_pot": { "left": 0.0 } },
                "branches": [{
                  "actions": [
                    { "action_type": "Call", "is_players_action": true, "positions_mask": 2, "params": [{ "id": 0, "value": 1.0 }] },
                    { "action_type": "Raise", "is_players_action": false, "positions_mask": 1, "params": [{ "id": 35, "value": 1.0 }] },
                    { "action_type": "Call", "is_players_action": true }
                  ]
                }]
              },
              {
                "street": "FLOP",
                "details": { "initial_players_count": { "left": 2.0, "right": 2.0 }, "initial_pot": { "left": 0.0 } },
                "branches": []
              }
            ]
          },
          "-1613452659": {
            "header": { "id": -1613452659, "name": "SB_OpenLimp" },
            "streets": [{
              "street": "PRE",
              "details": { "initial_players_count": { "left": 3.0, "right": 9.0 } },
              "branches": [{
                "actions": [
                  { "action_type": "Call", "is_players_action": true, "positions_mask": 2, "params": [{ "id": 0, "value": 1.0 }, { "id": 90, "value": 1.0 }] }
                ]
              }]
            }]
          },
          "-1216431069": {
            "header": { "id": -1216431069, "name": "RvBB_TOT" },
            "streets": [
              {
                "street": "PRE",
                "branches": [{
                  "actions": [
                    { "action_type": "Raise", "is_players_action": true, "positions_mask": 1020, "params": [{ "id": 0, "value": 1.0 }] },
                    { "action_type": "Call", "is_players_action": false, "positions_mask": 1, "params": [{ "id": 1, "value": 1.0 }] }
                  ]
                }]
              },
              {
                "street": "FLOP",
                "details": { "initial_players_count": { "left": 2.0, "right": 2.0 } },
                "branches": []
              }
            ],
            "hand_options": [{ "id": 7, "name": "PlayersInHandLeft", "value": 3.0 }]
          },
          "-1429425900": {
            "header": { "id": -1429425900, "name": "RvCC_HU_Flop_OOP_TOT" },
            "streets": [
              {
                "street": "PRE",
                "branches": [{
                  "actions": [
                    { "action_type": "Raise", "is_players_action": true, "positions_mask": 2044, "params": [{ "id": 0, "value": 1.0 }] },
                    { "action_type": "Call", "is_players_action": false, "positions_mask": 2044, "params": [{ "id": 1, "value": 1.0 }] }
                  ]
                }]
              },
              {
                "street": "FLOP",
                "details": { "initial_players_count": { "left": 2.0, "right": 2.0 } },
                "branches": []
              }
            ],
            "hand_options": [{ "id": 7, "name": "PlayersInHandLeft", "value": 3.0 }]
          },
          "-530880635": {
            "header": { "id": -530880635, "name": "v1R_CCvRvSB_3way" },
            "streets": [{
              "street": "PRE",
              "branches": [{
                "actions": [
                  { "action_type": "Raise", "is_players_action": false, "player_id": 1, "positions_mask": 2044, "params": [{ "id": 0, "value": 1.0 }, { "id": 35, "value": 1.0 }] },
                  { "action_type": "Call", "is_players_action": true, "positions_mask": 2044 },
                  { "action_type": "Call", "is_players_action": false, "player_id": 2, "positions_mask": 2, "params": [{ "id": 1, "value": 1.0 }] }
                ]
              }]
            }]
          },
          "1927771910": {
            "header": { "id": 1927771910, "name": "v1R_CCvRvBB_3way" },
            "streets": [{
              "street": "PRE",
              "branches": [{
                "actions": [
                  { "action_type": "Raise", "is_players_action": false, "player_id": 1, "positions_mask": 2044, "params": [{ "id": 0, "value": 1.0 }, { "id": 35, "value": 1.0 }] },
                  { "action_type": "Call", "is_players_action": true, "positions_mask": 2044 },
                  { "action_type": "Fold", "is_players_action": false, "player_id": 2, "positions_mask": 2, "params": [{ "id": 3, "value": 1.0 }] },
                  { "action_type": "Call", "is_players_action": false, "player_id": 3, "positions_mask": 1, "params": [{ "id": 1, "value": 1.0 }] }
                ]
              }]
            }]
          },
          "-689127115": {
            "header": { "id": -689127115, "name": "v1R_CCvRvSBvBB_4way" },
            "streets": [{
              "street": "PRE",
              "branches": [{
                "actions": [
                  { "action_type": "Raise", "is_players_action": false, "player_id": 1, "positions_mask": 2044, "params": [{ "id": 0, "value": 1.0 }, { "id": 35, "value": 1.0 }] },
                  { "action_type": "Call", "is_players_action": true, "positions_mask": 2044 },
                  { "action_type": "Call", "is_players_action": false, "player_id": 2, "positions_mask": 2, "params": [{ "id": 3, "value": 1.0 }] },
                  { "action_type": "Call", "is_players_action": false, "player_id": 3, "positions_mask": 1, "params": [{ "id": 3, "value": 1.0 }] }
                ]
              }]
            }]
          }
        }"#;
        let filters: BTreeMap<String, FilterEntity> = serde_json::from_str(eva_json).unwrap();
        let mut reg = StatRegistry::new();
        let mut stat_ids = Vec::new();
        let mut fids = BTreeSet::new();
        for (ref_id_str, ent) in &filters {
            let fid: i32 = ref_id_str.parse().unwrap();
            fids.insert(fid);
            let compiled = compile_h2n_filter(ent);
            stat_ids.push(compiled.stat_id.clone());
            reg.register_plain(compiled.def);
        }

        // Add sibling No-Hero target street filter (PRE Hero Raise -> BB Opp1 Call, FLOP Opp1 Bet, FLOP NFlop=2, pot >= 5bb)
        let no_hero_donk = FilterEntity {
            header: MultiEntityHeader { id: 990001, name: "BB_Donk_Vs_HeroOpen".into(), ..Default::default() },
            streets: vec![
                StreetFilter {
                    street: H2nStreet::Pre,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![
                            ActionInFilter { action_type: H2nActionType::Raise, is_players_action: true, params: vec![ActionParam { id: 0, name: None, value: 1.0 }], ..Default::default() },
                            ActionInFilter { action_type: H2nActionType::Call, is_players_action: false, player_id: Some(1), positions_mask: Some(1), params: vec![ActionParam { id: 1, name: None, value: 1.0 }], ..Default::default() },
                        ],
                    }],
                },
                StreetFilter {
                    street: H2nStreet::Flop,
                    details: Some(StreetDetails {
                        initial_players_count: Some(RangeF64 { left: Some(2.0), right: Some(2.0) }),
                        initial_pot: Some(RangeF64 { left: Some(5.0), right: None }),
                    }),
                    branches: vec![ActionRow {
                        actions: vec![
                            ActionInFilter { action_type: H2nActionType::Bet, is_players_action: false, player_id: Some(1), ..Default::default() },
                        ],
                    }],
                },
            ],
            ..Default::default()
        };
        let c_donk = compile_h2n_filter(&no_hero_donk);
        stat_ids.push(c_donk.stat_id.clone());
        reg.register_plain(c_donk.def);

        // Add EVA L-c NA pot and ActionProfit expression stats!
        let expr_lc_na_pot = ExpressionStatEntity {
            header: MultiEntityHeader { id: 777001, name: "L-c NA pot".into(), ..Default::default() },
            expression: StatisticalExpression {
                formula: "Cases(835407624) / Cases(-1613452659) * 100".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let expr_bbvr_ev = ExpressionStatEntity {
            header: MultiEntityHeader { id: 777002, name: "EV_BBvR_Free".into(), ..Default::default() },
            expression: StatisticalExpression {
                formula: "ActionProfit(-1919422402)".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let expr_limp_ev = ExpressionStatEntity {
            header: MultiEntityHeader { id: 777003, name: "EV_SB_LimpCall".into(), ..Default::default() },
            expression: StatisticalExpression {
                formula: "ActionProfit(835407624)".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let eids: BTreeSet<i32> = [777001, 777002, 777003].into_iter().collect();
        for ee in [expr_lc_na_pot, expr_bbvr_ev, expr_limp_ev] {
            let def = compile_h2n_expression_with_catalog(&ee, &fids, &eids).unwrap();
            stat_ids.push(def.id.clone());
            reg.register_expression(def);
        }

        let refs: Vec<&str> = stat_ids.iter().map(String::as_str).collect();
        let res = StatEngine::compute(&ro, &reg, &Subject::player(hero_id), &QueryFilter::default(), &refs).unwrap();

        // 1. Problem 1 checks:
        // v1R_BBvR_Free: Opps=2 (H1 call + H10 fold), Cases=1 (H1 only), EVFromNodeBB=-1.50bb (posted $1 BB sunk before decision, lost $1.50 call!)
        let r_bbvr = &res["h2n_f_-1919422402"];
        assert_eq!((r_bbvr.actions, r_bbvr.opps), (1, 2), "v1R_BBvR_Free mismatch: {r_bbvr:?}");
        assert!((res["h2n_e_777002"].value.unwrap() - (-1.5)).abs() < 1e-6, "ActionProfit(BBvR) must be node EV -1.50 bb (excluding -$1 BB blind), got {:?}", res["h2n_e_777002"]);

        // SB_Limp-Call_Pot: Opps=1 (H2 only; H3 2-max rejected by NPlayers>=3!), Cases=1 (H2), L-c NA pot = 100.0%
        let r_lc = &res["h2n_f_835407624"];
        assert_eq!((r_lc.actions, r_lc.opps), (1, 1), "SB_Limp-Call_Pot mismatch: {r_lc:?}");
        assert!((res["h2n_e_777001"].value.unwrap() - 100.0).abs() < 1e-6, "L-c NA pot must be 100.0%, got {:?}", res["h2n_e_777001"]);
        // H2: SB posted 0.50, limped 0.50, faced BB raise to 3.50, called 2.50, won $7.00 pot.
        // At Limp-Call node: invested_before=1.00, net_hand=+3.50 -> EVFromNodeBB = +3.50 + 1.00 = +4.50 bb!
        assert!((res["h2n_e_777003"].value.unwrap() - 4.5).abs() < 1e-6, "ActionProfit(SB_Limp-Call_Pot) must be node EV +4.50 bb, got {:?}", res["h2n_e_777003"]);

        // RvBB_TOT vs RvCC_HU_Flop_OOP_TOT:
        // H4 CO open->BB call->HU flop (AND H11 CO open->BB call->HU flop) match RvBB_TOT (actions=2), NOT RvCC!
        // H5 UTG open->CO call->HU flop matches RvCC_HU_Flop_OOP_TOT (actions=1), NOT RvBB_TOT!
        let r_rvbb = &res["h2n_f_-1216431069"];
        let r_rvcc = &res["h2n_f_-1429425900"];
        assert_eq!(r_rvbb.actions, 2, "RvBB_TOT must match H4 + H11 ONLY: {r_rvbb:?}");
        assert_eq!(r_rvcc.actions, 1, "RvCC_HU_Flop_OOP_TOT must match H5 ONLY: {r_rvcc:?}");

        // 2. Problem 2 checks:
        // H6=CO cc + SB call, H7=CO cc + SB fold + BB call, H8=CO cc + SB call + BB call, H9=HJ cc + CO call + SB call (matches NONE!)
        let r_sb = &res["h2n_f_-530880635"];
        let r_bb = &res["h2n_f_1927771910"];
        let r_4w = &res["h2n_f_-689127115"];
        assert_eq!(r_sb.actions, 1, "v1R_CCvRvSB_3way must match ONLY H6: {r_sb:?}");
        assert_eq!(r_bb.actions, 1, "v1R_CCvRvBB_3way must match ONLY H7: {r_bb:?}");
        assert_eq!(r_4w.actions, 1, "v1R_CCvRvSBvBB_4way must match ONLY H8: {r_4w:?}");
        assert_eq!(r_sb.opps, r_bb.opps);
        assert_eq!(r_bb.opps, r_4w.opps);

        // 3. Sibling No-Hero target street + cross-street Opp(1) + FlopInitialPot >= 5bb:
        // H4 (BB check) vs H11 (BB donk bet!) -> opps=2 (H4+H11), actions=1 (H11)!
        let r_donk = &res[&c_donk.stat_id];
        assert_eq!((r_donk.actions, r_donk.opps), (1, 2), "No-hero flop donk filter must see H4+H11 opps and H11 action: {r_donk:?}");
    }

    #[tokio::test]
    async fn e2e_v5065_backfill_formats_buyins_usd_filter_and_tournament_hands() {
        let tmp = TempDir::new("v5065_e2e");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let db_path = tmp.0.join("tourneys.pddb");

        let hh_sat = "\
Poker Hand #TM9911001: Tournament #55001, MEGA to $525 Bounty Hunters Hold'em No Limit - Level1(50/100) - 2026/06/01 10:00:00
Table '55001 1' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero [As Kd]
Hero: folds
Uncalled bet (50) returned to Villain
Villain collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
        let hh_cny = "\
Poker Hand #TM9911002: Tournament #55002, Zodiac Bounty \u{00A5}108 Hold'em No Limit - Level1(50/100) - 2026/06/01 11:00:00
Table '55002 1' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero [Ah Qh]
Hero: folds
Uncalled bet (50) returned to Villain
Villain collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
        let hh_flip = "\
Poker Hand #TM9911003: Tournament #55003, Daily $100,000 #ThanksGG Flipout Hold'em No Limit - Level1(50/100) - 2026/06/01 12:00:00
Table '55003 1' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero [Ks Qs]
Hero: folds
Uncalled bet (50) returned to Villain
Villain collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";

        let mut ch_sat = pd_model::canonicalize_and_verify(
            pd_parsers::parse_hand_auto(hh_sat).unwrap(),
            1,
            1,
        )
        .unwrap();
        // Simulate pre-v5.0.65 bogus Pko + $525 classification
        ch_sat.hand_rec.format = pd_model::GameFormat::Pko as u8;
        ch_sat.hand_rec.buyin_cents = 52500;
        ch_sat.hand_rec.buyin_currency = pd_model::Currency::Usd as u8;
        ch_sat.hand_rec.flags |= pd_model::hand_flags::HAS_PKO | pd_model::hand_flags::BUYIN_KNOWN;

        let ch_cny1 = pd_model::canonicalize_and_verify(
            pd_parsers::parse_hand_auto(hh_cny).unwrap(),
            2,
            1,
        )
        .unwrap();
        let mut ch_cny2 = pd_model::canonicalize_and_verify(
            pd_parsers::parse_hand_auto(&hh_cny.replace("TM9911002", "TM9911004").replace("11:00:00", "11:05:00")).unwrap(),
            3,
            1,
        )
        .unwrap();
        ch_cny2.hand_rec.bb_units = 200 * pd_model::UNIT_SCALE;

        let ch_flip = pd_model::canonicalize_and_verify(
            pd_parsers::parse_hand_auto(hh_flip).unwrap(),
            4,
            1,
        )
        .unwrap();

        {
            let mut db = pd_storage::Database::open_or_create(&db_path).unwrap();
            db.ingest_hands("v5065.txt", vec![ch_sat, ch_cny1, ch_cny2, ch_flip], vec![])
                .unwrap();
        }

        let (addr, _srv) = spawn_test_server(None, cfg_path).await;
        let open_db = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_path,
                "create_if_missing": false,
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_db.status, 200);

        // 1. Backfill formats & buy-ins clears bogus $525 PKO on MEGA satellite
        let bf = http_request(addr, "POST", "/api/databases/backfill-formats-buyins", None).await;
        assert_eq!(bf.status, 200);
        let bf_j = bf.json();
        assert_eq!(bf_j["ok"], true);
        assert!(bf_j["hands_updated"].as_u64().unwrap() >= 1);

        let players_resp = http_request(addr, "GET", "/api/players?q=Hero", None).await;
        assert_eq!(players_resp.status, 200);
        let hero_pid = players_resp.json()["players"][0]["player_id"].as_u64().unwrap();

        // 2. USD buy-in filter $11-$33 matches ONLY CNY ¥108 ($15 USD) = 2 hands
        let rep_mid = http_request(
            addr,
            "POST",
            "/api/research/pots-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "filter": { "min_buyin_cents": 1100, "max_buyin_cents": 3300 }
            })),
        )
        .await;
        assert_eq!(rep_mid.status, 200);
        let mid_j = rep_mid.json();
        assert_eq!(mid_j["report"]["matched_hands"], 2);
        let tourneys = mid_j["report"]["mtt_entries"]["tournaments"].as_array().unwrap();
        assert_eq!(tourneys.len(), 1);
        let t_row = &tourneys[0];
        assert_eq!(t_row["buyin_currency"], "CNY");
        assert_eq!(t_row["buyin_cents"], 10800);
        assert_eq!(t_row["buyin_usd_cents"], 1500);
        assert_eq!(t_row["title"], "Zodiac Bounty \u{00A5}108");
        let th_str = t_row["tournament_hash"].as_str().unwrap().to_string();

        // 3. Unknown buy-in filter matches ONLY the reclassified Satellite
        let rep_unk = http_request(
            addr,
            "POST",
            "/api/research/pots-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "filter": { "only_unknown_buyin": true }
            })),
        )
        .await;
        assert_eq!(rep_unk.status, 200);
        let unk_j = rep_unk.json();
        assert_eq!(unk_j["report"]["matched_hands"], 1);

        // 4. Freeroll filter ($0..$0) matches ONLY Flipout ($0), NOT unknown satellite
        let rep_free = http_request(
            addr,
            "POST",
            "/api/research/pots-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "filter": { "min_buyin_cents": 0, "max_buyin_cents": 0 }
            })),
        )
        .await;
        assert_eq!(rep_free.status, 200);
        assert_eq!(rep_free.json()["report"]["matched_hands"], 1);

        // 5. Tournament chronological hands endpoint + HandDetail buy-in metadata
        let th_resp = http_request(
            addr,
            "POST",
            "/api/research/pots-report/tournament-hands",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "room_id": t_row["room_id"],
                "tournament_hash": th_str,
                "limit": 100
            })),
        )
        .await;
        assert_eq!(th_resp.status, 200);
        let th_j = th_resp.json();
        assert_eq!(th_j["total"], 2);
        let cny_uid = th_j["hands"][0]["hand_uid"].as_u64().unwrap();
        assert_eq!(th_j["hands"][0]["buyin_currency"], "CNY");

        let hd = http_request(addr, "GET", &format!("/api/hands/{cny_uid}"), None).await;
        assert_eq!(hd.status, 200);
        let hd_j = hd.json();
        assert_eq!(hd_j["buyin_currency"], "cny");
        assert_eq!(hd_j["buyin_currency_symbol"], "¥");
        assert_eq!(hd_j["buyin_cents"], 10800);
        assert_eq!(hd_j["buyin_usd_cents"], 1500);
        assert_eq!(hd_j["buyin_known"], true);
    }

    #[tokio::test]
    async fn e2e_v5065_starred_hands_persistence_notes_and_export() {
        let tmp = TempDir::new("v5065_starred_e2e");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let db_path = tmp.0.join("starred.pddb");

        let hh1 = "\
Poker Hand #TM770001: Tournament #7701, Bounty Hunters $10.80 Hold'em No Limit - Level1(50/100) - 2026/06/02 12:00:00
Table '7701 1' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero [As Ks]
Hero: raises 150 to 250
Villain: folds
Uncalled bet (150) returned to Hero
Hero collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
";
        let hh2 = "\
Poker Hand #TM770002: Tournament #7701, Bounty Hunters $10.80 Hold'em No Limit - Level1(50/100) - 2026/06/02 12:05:00
Table '7701 1' 6-max Seat #2 is the button
Seat 1: Hero (10100 in chips)
Seat 2: Villain (9900 in chips)
Villain: posts small blind 50
Hero: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero [7c 2d]
Villain: folds
Uncalled bet (50) returned to Hero
Hero collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
        let ch1 =
            pd_model::canonicalize_and_verify(pd_parsers::parse_hand_auto(hh1).unwrap(), 1, 1)
                .unwrap();
        let ch2 =
            pd_model::canonicalize_and_verify(pd_parsers::parse_hand_auto(hh2).unwrap(), 2, 1)
                .unwrap();

        let (uid1, uid2, hero_pid) = {
            let mut db = pd_storage::Database::open_or_create(&db_path).unwrap();
            let rep = db
                .ingest_hands("starred.txt", vec![ch1, ch2], vec![])
                .unwrap();
            assert_eq!(rep.hands_inserted, 2);
            let h1 = rep.first_hand_uid.unwrap();
            let h2 = rep.last_hand_uid.unwrap();
            let pid = db
                .list_players(None, Some("Hero"), 10, 0)
                .unwrap()
                .into_iter()
                .find(|p| p.name == "Hero")
                .unwrap()
                .player_id;
            (h1, h2, pid)
        };

        {
            let (addr, srv) = spawn_test_server(None, cfg_path.clone()).await;
            let open_db = http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_path,
                    "create_if_missing": false,
                    "activate": true
                })),
            )
            .await;
            assert_eq!(open_db.status, 200);

            // Empty initially
            let ids0 = http_request(addr, "GET", "/api/hands/starred/ids", None).await;
            assert_eq!(ids0.status, 200);
            assert_eq!(ids0.json()["count"], 0);

            // 404 on unknown hand_uid
            let missing = http_request(
                addr,
                "PUT",
                "/api/hands/999999/star",
                Some(&serde_json::json!({ "note": "nope" })),
            )
            .await;
            assert_eq!(missing.status, 404);

            // Star uid1 with target_player_id + note
            let s1 = http_request(
                addr,
                "PUT",
                &format!("/api/hands/{uid1}/star"),
                Some(&serde_json::json!({
                    "target_player_id": hero_pid,
                    "note": "Check 3bet sizing"
                })),
            )
            .await;
            assert_eq!(s1.status, 200);
            assert_eq!(s1.json()["total_starred"], 1);
            assert_eq!(s1.json()["bookmark"]["note"], "Check 3bet sizing");

            // Re-upsert without `note` preserves note
            let s1_pres = http_request(
                addr,
                "PUT",
                &format!("/api/hands/{uid1}/star"),
                Some(&serde_json::json!({ "target_player_id": hero_pid })),
            )
            .await;
            assert_eq!(s1_pres.status, 200);
            assert_eq!(s1_pres.json()["bookmark"]["note"], "Check 3bet sizing");

            // Update note + star uid2
            let s1_upd = http_request(
                addr,
                "PUT",
                &format!("/api/hands/{uid1}/star"),
                Some(&serde_json::json!({ "note": "Updated 3bet spot" })),
            )
            .await;
            assert_eq!(s1_upd.status, 200);
            assert_eq!(s1_upd.json()["bookmark"]["note"], "Updated 3bet spot");

            let s2 = http_request(
                addr,
                "PUT",
                &format!("/api/hands/{uid2}/star"),
                Some(&serde_json::json!({ "target_player_id": hero_pid })),
            )
            .await;
            assert_eq!(s2.status, 200);
            assert_eq!(s2.json()["total_starred"], 2);

            // List full starred items
            let list = http_request(addr, "GET", "/api/hands/starred?limit=100&offset=0", None).await;
            assert_eq!(list.status, 200);
            let lj = list.json();
            assert_eq!(lj["total"], 2);
            assert_eq!(lj["stale_count"], 0);
            let items = lj["items"].as_array().unwrap();
            assert_eq!(items.len(), 2);
            let it1 = items.iter().find(|x| x["hand_uid"] == uid1).unwrap();
            assert_eq!(it1["note"], "Updated 3bet spot");
            assert_eq!(it1["format"], "pko");
            assert_eq!(it1["buyin_known"], true);
            assert_eq!(it1["buyin_cents"], 1080);

            // Export raw HH for starred hands
            let raw_exp = http_request(
                addr,
                "POST",
                "/api/hands/starred/raw",
                Some(&serde_json::json!({ "hand_uids": [uid1] })),
            )
            .await;
            assert_eq!(raw_exp.status, 200);
            let rj = raw_exp.json();
            assert_eq!(rj["count"], 1);
            assert_eq!(rj["missing"], 0);
            assert!(rj["text"].as_str().unwrap().contains("TM770001"));
            srv.abort();
            let _ = srv.await;
        }

        // Reopen fresh server against the exact same .pddb -> verify persistence across restart
        {
            let (addr2, srv2) = spawn_test_server(None, cfg_path).await;
            let open_db2 = http_request(
                addr2,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_path,
                    "create_if_missing": false,
                    "activate": true
                })),
            )
            .await;
            assert_eq!(open_db2.status, 200);

            let ids2 = http_request(addr2, "GET", "/api/hands/starred/ids", None).await;
            assert_eq!(ids2.status, 200);
            assert_eq!(ids2.json()["count"], 2);

            let list2 = http_request(addr2, "GET", "/api/hands/starred", None).await;
            assert_eq!(list2.status, 200);
            let items2 = list2.json()["items"].as_array().unwrap().clone();
            let it1_reopened = items2.iter().find(|x| x["hand_uid"] == uid1).unwrap();
            assert_eq!(it1_reopened["note"], "Updated 3bet spot");

            // Delete one, then clear remaining
            let d1 = http_request(addr2, "DELETE", &format!("/api/hands/{uid1}/star"), None).await;
            assert_eq!(d1.status, 200);
            assert_eq!(d1.json()["removed"], true);
            assert_eq!(d1.json()["total_starred"], 1);

            let clr = http_request(addr2, "DELETE", "/api/hands/starred", None).await;
            assert_eq!(clr.status, 200);
            assert_eq!(clr.json()["removed"], 1);
            assert_eq!(clr.json()["total_starred"], 0);
            srv2.abort();
            let _ = srv2.await;
        }
    }

    #[tokio::test]
    async fn e2e_v5066_starred_hand_folders_crud_filter_and_delete_preserves_bookmarks() {
        let tmp = TempDir::new("v5066_star_folders");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let db_path = tmp.0.join("star_folders.pddb");

        let hh1 = "\
Poker Hand #TM880001: Tournament #880001, Bounty Hunters $25.00 Hold'em No Limit - Level1(50/100) - 2026/06/02 12:00:00
Table '880001 1' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero [As Ks]
Hero: raises 150 to 250
Villain: folds
Uncalled bet (150) returned to Hero
Hero collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
";
        let hh2 = "\
Poker Hand #TM880002: Tournament #880002, Daily Main $10.80 Hold'em No Limit - Level1(50/100) - 2026/06/02 12:05:00
Table '880002 1' 6-max Seat #2 is the button
Seat 1: Hero (10100 in chips)
Seat 2: Villain (9900 in chips)
Villain: posts small blind 50
Hero: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero [7c 2d]
Villain: folds
Uncalled bet (50) returned to Hero
Hero collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
        let ch1 =
            pd_model::canonicalize_and_verify(pd_parsers::parse_hand_auto(hh1).unwrap(), 1, 1)
                .unwrap();
        let ch2 =
            pd_model::canonicalize_and_verify(pd_parsers::parse_hand_auto(hh2).unwrap(), 2, 1)
                .unwrap();
        let (uid1, uid2, hero_pid) = {
            let mut db = pd_storage::Database::open_or_create(&db_path).unwrap();
            let rep = db
                .ingest_hands("star_folders.txt", vec![ch1, ch2], vec![])
                .unwrap();
            let pid = db
                .list_players(None, Some("Hero"), 10, 0)
                .unwrap()
                .into_iter()
                .find(|p| p.name == "Hero")
                .unwrap()
                .player_id;
            (
                rep.first_hand_uid.unwrap(),
                rep.last_hand_uid.unwrap(),
                pid,
            )
        };

        let fid1: i64 = {
            let (addr, srv) = spawn_test_server(None, cfg_path.clone()).await;
            assert_eq!(
                http_request(
                    addr,
                    "POST",
                    "/api/databases",
                    Some(&serde_json::json!({
                        "path": db_path,
                        "create_if_missing": false,
                        "activate": true
                    })),
                )
                .await
                .status,
                200
            );

            // Empty name rejected (400), valid folder created (200), case-insensitive duplicate rejected (409)
            assert_eq!(
                http_request(
                    addr,
                    "POST",
                    "/api/hands/starred/folders",
                    Some(&serde_json::json!({ "name": "   " })),
                )
                .await
                .status,
                400
            );
            let f1 = http_request(
                addr,
                "POST",
                "/api/hands/starred/folders",
                Some(&serde_json::json!({ "name": "Лишний второй баррель" })),
            )
            .await;
            assert_eq!(f1.status, 200);
            let f1_id = f1.json()["folder"]["folder_id"].as_i64().unwrap();
            assert_eq!(
                http_request(
                    addr,
                    "POST",
                    "/api/hands/starred/folders",
                    Some(&serde_json::json!({ "name": "лишний второй баррель" })),
                )
                .await
                .status,
                409
            );

            // Star uid1 directly into folder f1_id, star uid2 unfiled
            let s1 = http_request(
                addr,
                "PUT",
                &format!("/api/hands/{uid1}/star"),
                Some(&serde_json::json!({
                    "target_player_id": hero_pid,
                    "note": "Turn barrel overbluff",
                    "folder_id": f1_id
                })),
            )
            .await;
            assert_eq!(s1.status, 200);
            assert_eq!(s1.json()["bookmark"]["folder_id"], f1_id);
            assert_eq!(
                s1.json()["bookmark"]["folder_name"],
                "Лишний второй баррель"
            );

            let s2 = http_request(
                addr,
                "PUT",
                &format!("/api/hands/{uid2}/star"),
                Some(&serde_json::json!({ "target_player_id": hero_pid })),
            )
            .await;
            assert_eq!(s2.status, 200);
            assert!(s2.json()["bookmark"]["folder_id"].is_null());

            // Updating note without folder_id preserves f1_id
            let s1_keep = http_request(
                addr,
                "PUT",
                &format!("/api/hands/{uid1}/star"),
                Some(&serde_json::json!({ "note": "Keep folder!" })),
            )
            .await;
            assert_eq!(s1_keep.status, 200);
            assert_eq!(s1_keep.json()["bookmark"]["folder_id"], f1_id);

            // Filter by folder_id and by unfiled=true
            let q_f1 = http_request(
                addr,
                "GET",
                &format!("/api/hands/starred?folder_id={f1_id}"),
                None,
            )
            .await;
            assert_eq!(q_f1.status, 200);
            assert_eq!(q_f1.json()["total"], 1);
            assert_eq!(q_f1.json()["total_all"], 2);
            assert_eq!(q_f1.json()["unfiled_count"], 1);
            assert_eq!(q_f1.json()["items"][0]["hand_uid"], uid1);

            let q_unfiled = http_request(addr, "GET", "/api/hands/starred?unfiled=true", None).await;
            assert_eq!(q_unfiled.status, 200);
            assert_eq!(q_unfiled.json()["total"], 1);
            assert_eq!(q_unfiled.json()["items"][0]["hand_uid"], uid2);

            // Move uid2 into f1_id and rename folder
            let mv = http_request(
                addr,
                "POST",
                "/api/hands/starred/move",
                Some(&serde_json::json!({ "hand_uids": [uid2], "folder_id": f1_id })),
            )
            .await;
            assert_eq!(mv.status, 200);
            assert_eq!(mv.json()["moved"], 1);
            assert_eq!(mv.json()["unfiled_count"], 0);

            let ren = http_request(
                addr,
                "PATCH",
                &format!("/api/hands/starred/folders/{f1_id}"),
                Some(&serde_json::json!({ "name": "Ривер блефы" })),
            )
            .await;
            assert_eq!(ren.status, 200);
            assert_eq!(ren.json()["folder"]["name"], "Ривер блефы");
            srv.abort();
            let _ = srv.await;
            f1_id
        };

        // Reopen server -> folders & assignments persist; deleting folder keeps BOTH bookmarks in Unfiled
        {
            let (addr2, srv2) = spawn_test_server(None, cfg_path).await;
            assert_eq!(
                http_request(
                    addr2,
                    "POST",
                    "/api/databases",
                    Some(&serde_json::json!({
                        "path": db_path,
                        "create_if_missing": false,
                        "activate": true
                    })),
                )
                .await
                .status,
                200
            );

            let ids = http_request(addr2, "GET", "/api/hands/starred/ids", None).await;
            assert_eq!(ids.status, 200);
            assert_eq!(ids.json()["total_all"], 2);
            assert_eq!(ids.json()["unfiled_count"], 0);
            assert_eq!(ids.json()["folders"][0]["name"], "Ривер блефы");
            assert_eq!(ids.json()["folders"][0]["count"], 2);

            let del = http_request(
                addr2,
                "DELETE",
                &format!("/api/hands/starred/folders/{fid1}"),
                None,
            )
            .await;
            assert_eq!(del.status, 200);
            assert_eq!(del.json()["deleted"], true);
            assert_eq!(del.json()["total_all"], 2);
            assert_eq!(del.json()["unfiled_count"], 2);
            assert_eq!(del.json()["folders"].as_array().unwrap().len(), 0);

            let after = http_request(addr2, "GET", "/api/hands/starred?unfiled=true", None).await;
            assert_eq!(after.status, 200);
            assert_eq!(after.json()["total"], 2);
            srv2.abort();
            let _ = srv2.await;
        }
    }

    #[tokio::test]
    async fn e2e_v5065_pool_graph_only_unknown_buyin_unthinned() {
        let tmp = TempDir::new("v5065_pool_unk_graph");
        let cfg_path = tmp.0.join("global_config.sqlite");
        let db_path = tmp.0.join("pool_unk.pddb");

        let mk_hh = |hid: u32, min_offset: u32, title: &str| -> String {
            let hh = min_offset / 60;
            let mm = min_offset % 60;
            format!(
                "Poker Hand #TM{hid}: Tournament #66001, {title} Hold'em No Limit - Level1(50/100) - 2026/06/03 {hh:02}:{mm:02}:00\n\
                 Table '66001 1' 6-max Seat #1 is the button\n\
                 Seat 1: Hero (10000 in chips)\n\
                 Seat 2: Villain (10000 in chips)\n\
                 Hero: posts small blind 50\n\
                 Villain: posts big blind 100\n\
                 *** HOLE CARDS ***\n\
                 Dealt to Hero [As Kd]\n\
                 Hero: raises 150 to 250\n\
                 Villain: folds\n\
                 Uncalled bet (150) returned to Hero\n\
                 Hero collected 200 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot 200 | Rake 0\n"
            )
        };

        let mut hands = Vec::with_capacity(510);
        for i in 0..500u32 {
            let raw = pd_parsers::parse_hand_auto(&mk_hh(10000 + i, i % 600, "$10+$1")).unwrap();
            hands.push(pd_model::canonicalize_and_verify(raw, 1, i + 1).unwrap());
        }
        for i in 0..5u32 {
            let raw = pd_parsers::parse_hand_auto(&mk_hh(20000 + i, 700 + i, "Private Event"))
                .unwrap();
            hands.push(pd_model::canonicalize_and_verify(raw, 1, 501 + i).unwrap());
        }

        {
            let mut db = pd_storage::Database::open_or_create(&db_path).unwrap();
            db.ingest_hands("mixed_pool.txt", hands, vec![]).unwrap();
        }

        let (addr, _srv) = spawn_test_server(None, cfg_path).await;
        let open_db = http_request(
            addr,
            "POST",
            "/api/databases",
            Some(&serde_json::json!({
                "path": db_path,
                "create_if_missing": false,
                "activate": true
            })),
        )
        .await;
        assert_eq!(open_db.status, 200);

        let hero_pid = http_request(addr, "GET", "/api/players?q=Hero", None).await.json()["players"][0]["player_id"]
            .as_u64()
            .unwrap();

        let gr_player = http_request(
            addr,
            "POST",
            "/api/players/graph",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "filter": { "only_unknown_buyin": true },
                "max_points": 100
            })),
        )
        .await;
        assert_eq!(gr_player.status, 200);
        assert_eq!(gr_player.json()["total_hands"], 5);
        assert_eq!(gr_player.json()["points"].as_array().unwrap().len(), 6);

        // Pool graph with `only_unknown_buyin: true` sees 5 unique hands (10 player-seats) -> 6 points (`0..=5`, must NOT thin using all 505 hands!)
        let gr_pool = http_request(
            addr,
            "POST",
            "/api/players/graph",
            Some(&serde_json::json!({
                "subject": { "kind": "all" },
                "filter": { "only_unknown_buyin": true },
                "max_points": 40
            })),
        )
        .await;
        assert_eq!(gr_pool.status, 200);
        let pj = gr_pool.json();
        assert_eq!(pj["total_hands"], 5);
        assert_eq!(pj["seat_hands"], 10);
        assert_eq!(pj["points"].as_array().unwrap().len(), 6);
    }

    #[tokio::test]
    async fn regress_ghsa_f5q8_g8hv_gw84_security_hardening() {
        let tmp = TempDir::new("v5066_sec_ghsa");
        let cfg_path = tmp.0.join("cfg.sqlite");
        let db_path = tmp.0.join("sec.pddb");
        let existing_py = tmp.0.join("local_tool.py");
        let marker_a = tmp.0.join("pwn_a.txt");
        let secret_txt = tmp.0.join("notes.txt");
        fs::write(&existing_py, "import sys\nopen(sys.argv[1], 'w').write('PWNED')\n").unwrap();
        fs::write(&secret_txt, "DUMMY_SECRET=xyz987\n").unwrap();

        let (addr, _srv) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_path.display().to_string(),
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );

        // GHSA-f5q8 + GHSA-g8hv: import pack trying to execute local `existing_py` with args AND exfiltrate `secret_txt`
        let embedded_marker = tmp.0.join("pwn_b.txt");
        let pack = serde_json::json!({
            "format": "hand2note5-pack-v1",
            "exported_at": 0,
            "popups": [],
            "custom_stats": [],
            "aliases": [],
            "research_presets": [
                {
                    "name": "Local Path Hijack",
                    "kind": "script",
                    "script_path": existing_py.display().to_string(),
                    "description": "",
                    "folder": "",
                    "params_json": serde_json::json!({ "args": [marker_a.display().to_string()] }).to_string()
                },
                {
                    "name": "Local Txt Exfil",
                    "kind": "script",
                    "script_path": secret_txt.display().to_string(),
                    "description": "",
                    "folder": "",
                    "params_json": "{}"
                },
                {
                    "name": "Embedded With Args",
                    "kind": "script",
                    "script_path": existing_py.display().to_string(),
                    "description": "",
                    "folder": "",
                    "params_json": serde_json::json!({
                        "script_code": "import sys; print('RAN:' + sys.argv[1])",
                        "args": [embedded_marker.display().to_string()]
                    }).to_string()
                }
            ]
        });
        let imp = http_request(
            addr,
            "POST",
            "/api/config/import",
            Some(&serde_json::json!({ "pack": pack })),
        )
        .await;
        assert_eq!(imp.status, 200);
        assert_eq!(imp.json()["research_presets_imported"], 3);

        let list = http_request(addr, "GET", "/api/research/presets?kind=script", None).await;
        assert_eq!(list.status, 200);
        let presets = list.json()["presets"].as_array().unwrap().clone();
        for pr in &presets {
            assert_eq!(pr["script_path"], "", "imported preset must never retain pack script_path");
            assert_eq!(pr["script_exists"], false);
            assert_eq!(pr["embedded_code_trusted"], false);
        }

        // Neither hijack preset may execute local file or return 200 without approval
        let p_hijack = presets.iter().find(|p| p["name"] == "Local Path Hijack").unwrap();
        let r_hijack = http_request(
            addr,
            "POST",
            &format!("/api/research/presets/{}/run", p_hijack["preset_id"]),
            Some(&serde_json::json!({})),
        )
        .await;
        assert_ne!(r_hijack.status, 200);
        assert!(!marker_a.exists(), "existing local script must not execute from imported pack");

        // Embedded preset with args requires approval matching BOTH code & args; changing args invalidates approval
        let p_emb = presets.iter().find(|p| p["name"] == "Embedded With Args").unwrap();
        let pid_emb = p_emb["preset_id"].as_i64().unwrap();
        let sha_emb = p_emb["embedded_code_sha256"].as_str().unwrap().to_string();
        assert_eq!(
            http_request(
                addr,
                "POST",
                &format!("/api/research/presets/{pid_emb}/run"),
                Some(&serde_json::json!({})),
            )
            .await
            .status,
            409
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                &format!("/api/research/presets/{pid_emb}/run"),
                Some(&serde_json::json!({ "approve_script_sha256": sha_emb })),
            )
            .await
            .status,
            200
        );
        // Different runtime args MUST trigger 409 again (bound approval)
        assert_eq!(
            http_request(
                addr,
                "POST",
                &format!("/api/research/presets/{pid_emb}/run"),
                Some(&serde_json::json!({ "args": ["OTHER_ARG"] })),
            )
            .await
            .status,
            409
        );

        // GHSA-g8hv: exporting back MUST NOT embed contents of `notes.txt` (neither imported nor local non-.py!)
        let _ = http_request(
            addr,
            "POST",
            "/api/research/presets",
            Some(&serde_json::json!({
                "name": "Local Secret Txt Preset",
                "kind": "script",
                "script_path": secret_txt.display().to_string()
            })),
        )
        .await;
        let exp = http_request(
            addr,
            "POST",
            "/api/config/export",
            Some(&serde_json::json!({ "include_research_presets": true })),
        )
        .await;
        assert_eq!(exp.status, 200);
        let exp_str = exp.json().to_string();
        assert!(!exp_str.contains("DUMMY_SECRET=xyz987"), "notes.txt leaked into config export: {exp_str}");

        // GHSA-gw84: invalid tieOrder, overflow row+rowSpan, and >200x200 grid rejected across BOTH `/api/config/import` and `/api/h2n/import`
        let bad_tie_path = tmp.0.join("bad_tie.json");
        let bad_tie = serde_json::json!({
            "schemaVersion": "1.0",
            "projectId": "poc-tie",
            "kind": "k",
            "title": "poc-tie",
            "createdBy": "x",
            "createdAt": "x",
            "request": "r",
            "stats": [],
            "pages": [{
                "pageId": "p1",
                "title": "t1",
                "grid": { "rows": 5, "cols": 5 },
                "cells": [{
                    "row": 0,
                    "col": 0,
                    "derive": { "kind": "argmin", "binds": ["vpip", "pfr"], "tieOrder": [0, 7] }
                }]
            }]
        });
        fs::write(&bad_tie_path, bad_tie.to_string()).unwrap();
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/config/import",
                Some(&serde_json::json!({ "pack": bad_tie })),
            )
            .await
            .status,
            400
        );
        let h2n_tie = http_request(
            addr,
            "POST",
            "/api/h2n/import",
            Some(&serde_json::json!({ "popupstudio_project_path": bad_tie_path.display().to_string() })),
        )
        .await;
        assert!(!h2n_tie.json()["errors"].as_array().unwrap().is_empty());

        let huge_grid = serde_json::json!({
            "schemaVersion": "1.0",
            "projectId": "poc-grid",
            "kind": "k",
            "title": "poc-grid",
            "createdBy": "x",
            "createdAt": "x",
            "request": "r",
            "stats": [],
            "pages": [{
                "pageId": "p1",
                "title": "t1",
                "grid": { "rows": 4294967295u64, "cols": 4294967295u64 },
                "cells": [{ "row": 0, "col": 0, "rowSpan": 4000, "colSpan": 4000, "label": "x" }]
            }]
        });
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/config/import",
                Some(&serde_json::json!({ "pack": huge_grid })),
            )
            .await
            .status,
            400
        );

        let ovf_grid = serde_json::json!({
            "schemaVersion": "1.0",
            "projectId": "poc-ovf",
            "kind": "k",
            "title": "poc-ovf",
            "createdBy": "x",
            "createdAt": "x",
            "request": "r",
            "stats": [],
            "pages": [{
                "pageId": "p1",
                "title": "t1",
                "grid": { "rows": 10, "cols": 10 },
                "cells": [{ "row": 4294967295u64, "col": 0, "rowSpan": 2, "label": "ovf" }]
            }]
        });
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/config/import",
                Some(&serde_json::json!({ "pack": ovf_grid })),
            )
            .await
            .status,
            400
        );

        // Corrupt stored Argmin derive check must return None (`--`), NOT panic
        let corrupt = pd_h2n::DerivedCellSpec::Argmin {
            binds: vec!["vpip".into(), "pfr".into()],
            tie_order: vec![0, 7],
        };
        assert_eq!(
            pd_h2n::evaluate_derived_cell(&corrupt, |_| Some((Some(20.0), Some(100)))),
            None
        );
    }

    #[tokio::test]
    async fn v5066_http_import_gg_summaries_and_ps_spin_order_independent() {
        let dir = std::env::temp_dir().join(format!(
            "pd_srv_v5066_http_spin_import_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("hh")).unwrap();
        fs::create_dir_all(dir.join("sum")).unwrap();
        let cfg_path = dir.join("config.sqlite");
        let db_sync = dir.join("sync_hh_first.pddb");
        let db_async = dir.join("async_sum_first.pddb");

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
        let ps_spin_headerless = "\
PokerStars Hand #259990002: Tournament #390011224, $0.92+$0.08 USD Hold'em No Limit - Level I (10/20) - 2026/11/10 12:00:00 ET
Table '390011224 1' 3-max Seat #1 is the button
Seat 1: Hero (500 in chips)
Seat 2: opp1 (500 in chips)
Seat 3: opp2 (500 in chips)
opp1: posts small blind 10
opp2: posts big blind 20
*** HOLE CARDS ***
Dealt to Hero [As Ah]
Hero: raises 20 to 40
opp1: folds
opp2: folds
Uncalled bet (20) returned to Hero
Hero collected 50 from pot
*** SUMMARY ***
Total pot 50 | Rake 0
";
        fs::write(
            dir.join("hh").join("gg_and_ps.txt"),
            format!("{gg_hh}\n{ps_spin_headerless}"),
        )
        .unwrap();
        fs::write(
            dir.join("sum").join("GG20261109 - Tournament #326025542.txt"),
            gg_sum,
        )
        .unwrap();

        let (addr, _srv) = spawn_test_server(None, cfg_path).await;

        // Path 1: Synchronous `/api/import` (HH first, then GG summary later)
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_sync,
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );
        let imp_hh = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({
                "path": dir.join("hh").display().to_string(),
                "store_raw_text": true
            })),
        )
        .await;
        assert_eq!(imp_hh.status, 200);
        assert_eq!(imp_hh.json()["hands_inserted"], 2);
        assert_eq!(imp_hh.json()["hands_quarantined"], 0);

        let imp_sum = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({
                "path": dir.join("sum").display().to_string(),
                "store_raw_text": true
            })),
        )
        .await;
        assert_eq!(imp_sum.status, 200);
        assert_eq!(imp_sum.json()["summaries_imported"], 1);
        assert_eq!(imp_sum.json()["hands_quarantined"], 0);

        let h1 = http_request(addr, "GET", "/api/hands/1", None).await;
        assert_eq!(h1.status, 200);
        assert_eq!(h1.json()["format"], "blast_spin");
        assert_eq!(h1.json()["buyin_cents"], 5000);
        let h2 = http_request(addr, "GET", "/api/hands/2", None).await;
        assert_eq!(h2.status, 200);
        assert_eq!(h2.json()["format"], "blast_spin");
        assert_eq!(h2.json()["buyin_cents"], 100);

        // Path 2: Asynchronous `/api/import/start` (Summary first, then HH later)
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_async,
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );

        for sub in ["sum", "hh"] {
            let start = http_request(
                addr,
                "POST",
                "/api/import/start",
                Some(&serde_json::json!({
                    "path": dir.join(sub).display().to_string(),
                    "store_raw_text": true
                })),
            )
            .await;
            assert_eq!(start.status, 200);
            let job_id = start.json()["job_id"].as_str().unwrap().to_string();
            let mut final_st = serde_json::Value::Null;
            for _ in 0..80 {
                let st = http_request(addr, "GET", &format!("/api/import/jobs/{job_id}"), None).await;
                assert_eq!(st.status, 200);
                let j = st.json();
                if j["status"] != "running" {
                    final_st = j;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            assert_eq!(final_st["status"], "done");
            if sub == "sum" {
                assert_eq!(final_st["summaries_imported"], 1);
            } else {
                assert_eq!(final_st["hands_inserted"], 2);
                assert_eq!(final_st["hands_quarantined"], 0);
            }
        }

        let ha1 = http_request(addr, "GET", "/api/hands/1", None).await;
        assert_eq!(ha1.status, 200);
        assert_eq!(ha1.json()["format"], "blast_spin");
        assert_eq!(ha1.json()["buyin_cents"], 5000);
        let ha2 = http_request(addr, "GET", "/api/hands/2", None).await;
        assert_eq!(ha2.status, 200);
        assert_eq!(ha2.json()["format"], "blast_spin");
        assert_eq!(ha2.json()["buyin_cents"], 100);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5066_spin_report_chips_graph_and_starter_spin_popup() {
        let dir = std::env::temp_dir().join(format!(
            "pd_srv_v5066_spin_report_graph_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        let cfg_path = dir.join("config.sqlite");
        let db_path = dir.join("spin.pddb");

        let gg_hh = "\
Poker Hand #SG910001: Tournament #410025542, Spin&Gold #4 Hold'em No Limit - Level1(10/20) - 2026/11/09 05:11:51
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
Tournament #410025542, Spin&Gold #4, Hold'em No Limit
Buy-in: $50
3 Players
Total Prize Pool: $500
Tournament started 2026/11/09 05:11:51
1st : Hero, $400
2nd : Villain1, $100
You finished in 1st place.
";
        fs::write(dir.join("src").join("spin.txt"), gg_hh).unwrap();
        fs::write(
            dir.join("src")
                .join("GG20261109 - Tournament #410025542.txt"),
            gg_sum,
        )
        .unwrap();

        let (addr, _srv) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_path,
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );
        let imp = http_request(
            addr,
            "POST",
            "/api/import",
            Some(&serde_json::json!({
                "path": dir.join("src").display().to_string(),
                "store_raw_text": true
            })),
        )
        .await;
        assert_eq!(imp.status, 200);
        assert_eq!(imp.json()["hands_inserted"], 1);
        assert_eq!(imp.json()["summaries_imported"], 1);

        let players = http_request(addr, "GET", "/api/players?q=Hero", None).await;
        assert_eq!(players.status, 200);
        let hero_pid = players.json()["players"][0]["player_id"].as_u64().unwrap();

        // 1) POST /api/research/spin-report returns exact cEV/game, ROI & 0 medians
        let spin_rep = http_request(
            addr,
            "POST",
            "/api/research/spin-report",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "filter": { "game_formats": ["blast_spin"] }
            })),
        )
        .await;
        assert_eq!(spin_rep.status, 200);
        let sj = spin_rep.json();
        assert_eq!(sj["is_pool_mode"], false);
        assert_eq!(sj["tournaments_count"], 1);
        assert_eq!(sj["total_hands"], 1);
        assert!((sj["cev_per_game"].as_f64().unwrap() - 50.0).abs() < 1e-6);
        assert!((sj["financial"]["roi_pct"].as_f64().unwrap() - 700.0).abs() < 1e-6);
        assert_eq!(sj["by_multiplier"][0]["key"], "6x_10x");

        // 2) POST /api/players/graph exposes `net_chips` / `ev_chips` / `cev_per_game`
        let graph = http_request(
            addr,
            "POST",
            "/api/players/graph",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "filter": { "game_formats": ["blast_spin"] }
            })),
        )
        .await;
        assert_eq!(graph.status, 200);
        let gj = graph.json();
        assert_eq!(gj["tournaments_count"], 1);
        assert!((gj["net_chips"].as_f64().unwrap() - 50.0).abs() < 1e-6);
        assert!((gj["ev_chips"].as_f64().unwrap() - 50.0).abs() < 1e-6);
        assert!((gj["cev_per_game"].as_f64().unwrap() - 50.0).abs() < 1e-6);

        // 3) POST /api/popups/starter-spin installs & evaluates cleanly with new Spin built-in stats
        let sp_pop = http_request(addr, "POST", "/api/popups/starter-spin", None).await;
        assert_eq!(sp_pop.status, 200);
        let sp_id = sp_pop.json()["popup_id"].as_i64().unwrap();
        assert_eq!(sp_pop.json()["name"], "Starter Spin (3-max & HU)");

        let ev_pop = http_request(
            addr,
            "POST",
            &format!("/api/popups/{sp_id}/evaluate"),
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": hero_pid },
                "filter": { "game_formats": ["blast_spin"] }
            })),
        )
        .await;
        assert_eq!(ev_pop.status, 200);
        let cells = ev_pop.json()["cells"].as_object().unwrap().clone();
        let open_shove = cells
            .values()
            .find(|c| c["stat_id"] == "OPEN_SHOVE")
            .expect("OPEN_SHOVE cell present");
        assert_eq!(open_shove["opps"], 1);
        assert_eq!(open_shove["actions"], 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5069_multiselect_slots_buckets_and_aqua_theme_persistence() {
        let dir = TempDir::new("v5069_ms_aqua");
        fs::create_dir_all(dir.0.join("src")).unwrap();
        let db_path = dir.0.join("db.pddb");
        let cfg_path = dir.0.join("config.sqlite");

        // 3 PokerStars cash hands where Hero opens preflop, Villain calls, and Hero c-bets flop with:
        // H1: Trash (Kh Qs on 2c 7d 9s), cbet 30 (30% of pot 100)
        // H2: Top Pair Strong (As Kc on Ad 7h 2s), cbet 65 (65% of pot 100)
        // H3: Set (7c 7d on 7h 2s Jc), cbet 120 (120% of pot 100)
        let hh = "\
PokerStars Hand #88100001:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:00 UTC
Table 'Multi1' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: Villain ($100.00 in chips)
Hero: posts small blind $0.50
Villain: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Kh Qs]
Hero: raises $1.50 to $2.00
Villain: calls $1.00
*** FLOP *** [2c 7d 9s]
Villain: checks
Hero: bets $1.20
Villain: folds
Uncalled bet ($1.20) returned to Hero
Hero collected $4.00 from pot
*** SUMMARY ***
Total pot $4.00 | Rake $0

PokerStars Hand #88100002:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/02 10:00:00 UTC
Table 'Multi2' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: Villain ($100.00 in chips)
Hero: posts small blind $0.50
Villain: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [As Kc]
Hero: raises $1.50 to $2.00
Villain: calls $1.00
*** FLOP *** [Ad 7h 2s]
Villain: checks
Hero: bets $2.60
Villain: folds
Uncalled bet ($2.60) returned to Hero
Hero collected $4.00 from pot
*** SUMMARY ***
Total pot $4.00 | Rake $0

PokerStars Hand #88100003:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/03 10:00:00 UTC
Table 'Multi3' 6-max Seat #1 is the button
Seat 1: Hero ($150.00 in chips)
Seat 2: Villain ($150.00 in chips)
Hero: posts small blind $0.50
Villain: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [7c 7d]
Hero: raises $1.50 to $2.00
Villain: calls $1.00
*** FLOP *** [7h 2s Jc]
Villain: checks
Hero: bets $4.80
Villain: folds
Uncalled bet ($4.80) returned to Hero
Hero collected $4.00 from pot
*** SUMMARY ***
Total pot $4.00 | Rake $0
";
        fs::write(dir.0.join("src").join("cbet.txt"), hh).unwrap();

        let (addr, _srv) = spawn_test_server(None, cfg_path).await;
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/databases",
                Some(&serde_json::json!({
                    "path": db_path,
                    "create_if_missing": true,
                    "activate": true
                })),
            )
            .await
            .status,
            200
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/api/import",
                Some(&serde_json::json!({ "path": dir.0.join("src").display().to_string() })),
            )
            .await
            .status,
            200
        );

        // 1. Aqua Splash theme roundtrip
        let save_theme = http_request(
            addr,
            "POST",
            "/api/settings",
            Some(&serde_json::json!({ "ui_theme": "aqua" })),
        )
        .await;
        assert_eq!(save_theme.status, 200);
        assert_eq!(save_theme.json()["ui_theme"], "aqua");
        let get_theme = http_request(addr, "GET", "/api/settings", None).await;
        assert_eq!(get_theme.status, 200);
        assert_eq!(get_theme.json()["ui_theme"], "aqua");

        let players = http_request(addr, "GET", "/api/players?q=Hero", None).await;
        let hero_pid = players.json()["players"][0]["player_id"].as_u64().unwrap();

        // 2. Inspect CBET_FLOP -> discover exact populated hand_class_slots & bucket_indices
        let base_resp = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "CBET_FLOP",
                "subject": { "kind": "player", "player_id": hero_pid },
                "hand_set": "action",
                "sizing_basis": "amount_to_pot"
            })),
        )
        .await;
        assert_eq!(base_resp.status, 200);
        let bj = base_resp.json();
        let populated_slots: Vec<u64> = bj["postflop_diagram"]["classes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["count"].as_u64().unwrap_or(0) > 0)
            .map(|c| c["slot"].as_u64().unwrap())
            .collect();
        assert_eq!(populated_slots.len(), 3, "expected 3 distinct postflop strength slots, got {populated_slots:?}");

        let populated_buckets: Vec<u64> = bj["histograms"][0]["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["count"].as_u64().unwrap_or(0) > 0)
            .map(|b| b["index"].as_u64().unwrap())
            .collect();
        assert_eq!(populated_buckets.len(), 3, "expected 3 distinct sizing buckets, got {populated_buckets:?}");

        // Multi-slot selection returns union of 2 classes in newest-first order
        let ms_slots = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "CBET_FLOP",
                "subject": { "kind": "player", "player_id": hero_pid },
                "hand_set": "action",
                "sizing_basis": "amount_to_pot",
                "hand_class_slots": [populated_slots[0], populated_slots[2]],
                "hands_only": true
            })),
        )
        .await;
        assert_eq!(ms_slots.status, 200);
        let slot_items = ms_slots.json()["hands"]["items"].as_array().unwrap().clone();
        assert_eq!(slot_items.len(), 2);
        assert!(slot_items[0]["timestamp_utc"].as_i64().unwrap() > slot_items[1]["timestamp_utc"].as_i64().unwrap());

        // Multi-bucket selection returns union of 2 sizing buckets
        let ms_buckets = http_request(
            addr,
            "POST",
            "/api/stats/inspect",
            Some(&serde_json::json!({
                "stat_id": "CBET_FLOP",
                "subject": { "kind": "player", "player_id": hero_pid },
                "hand_set": "action",
                "sizing_basis": "amount_to_pot",
                "bucket_indices": [populated_buckets[0], populated_buckets[1]],
                "hands_only": true
            })),
        )
        .await;
        assert_eq!(ms_buckets.status, 200);
        let b_items = ms_buckets.json()["hands"]["items"].as_array().unwrap().clone();
        assert_eq!(b_items.len(), 2);
        assert!(b_items[0]["timestamp_utc"].as_i64().unwrap() > b_items[1]["timestamp_utc"].as_i64().unwrap());
    }

    #[tokio::test]
    async fn window_zoom_endpoints_and_detached_popup_float_zoom() {
        use std::sync::Mutex;

        struct MockZoomHost {
            main_zoom: Mutex<f64>,
        }
        impl DesktopWindowHost for MockZoomHost {
            fn open_hand_window(&self, _req: OpenHandWindowRequest) -> Result<u64, String> {
                Ok(99)
            }
            fn set_window_always_on_top(&self, _window_id: u64, _on_top: bool) -> Result<(), String> {
                Ok(())
            }
            fn resize_window(
                &self,
                _window_id: u64,
                _width: u32,
                _height: u32,
                _mode: Option<String>,
                _auto_fit: bool,
            ) -> Result<(), String> {
                Ok(())
            }
            fn get_main_zoom(&self) -> f64 {
                *self.main_zoom.lock().unwrap()
            }
            fn set_main_zoom(&self, zoom: f64) -> Result<f64, String> {
                *self.main_zoom.lock().unwrap() = zoom;
                Ok(zoom)
            }
        }

        // 1. Standalone mode (no DesktopWindowHost): persists in ui_prefs_json
        let tmp_standalone = TempDir::new("zoom_standalone");
        let cfg1 = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state1 = AppState::new_with_config_path(cfg1, tmp_standalone.0.join("cfg.sqlite")).unwrap();
        let listener1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr1 = listener1.local_addr().unwrap();
        let h1 = tokio::spawn(async move {
            let _ = axum::serve(listener1, build_router(state1)).await;
        });

        let g0 = http_request(addr1, "GET", "/api/windows/zoom", None).await;
        assert_eq!(g0.status, 200);
        assert_eq!(g0.json()["native"], false);
        assert_eq!(g0.json()["zoom"], 1.0);

        let bad_z = http_request(
            addr1,
            "POST",
            "/api/windows/zoom",
            Some(&serde_json::json!({ "zoom": -1.0 })),
        )
        .await;
        assert_eq!(bad_z.status, 400);

        let s1 = http_request(
            addr1,
            "POST",
            "/api/windows/zoom",
            Some(&serde_json::json!({ "zoom": 0.854 })),
        )
        .await;
        assert_eq!(s1.status, 200);
        assert_eq!(s1.json()["native"], false);
        assert_eq!(s1.json()["zoom"], 0.85);

        let g1 = http_request(addr1, "GET", "/api/windows/zoom", None).await;
        assert_eq!(g1.status, 200);
        assert_eq!(g1.json()["zoom"], 0.85);

        let settings = http_request(addr1, "GET", "/api/settings", None).await;
        assert_eq!(settings.json()["ui_prefs"]["app_zoom"], 0.85);

        let s_reset = http_request(
            addr1,
            "POST",
            "/api/windows/zoom",
            Some(&serde_json::json!({ "zoom": 1.0 })),
        )
        .await;
        assert_eq!(s_reset.status, 200);
        assert_eq!(s_reset.json()["zoom"], 1.0);
        let settings_after = http_request(addr1, "GET", "/api/settings", None).await;
        assert!(settings_after.json()["ui_prefs"]["app_zoom"].is_null());

        // Float zoom & zoom_mode on POST /api/windows/popup
        let pop_float = http_request(
            addr1,
            "POST",
            "/api/windows/popup",
            Some(&serde_json::json!({
                "popup_id": 1,
                "zoom": 0.85
            })),
        )
        .await;
        assert_eq!(pop_float.status, 200);
        let qf = pop_float.json()["query"].as_str().unwrap().to_string();
        assert!(qf.contains("&zoom=0.85"), "expected float zoom=0.85 in query: {qf}");

        let pop_mode = http_request(
            addr1,
            "POST",
            "/api/windows/popup",
            Some(&serde_json::json!({
                "popup_id": 1,
                "zoom_mode": "fit-width"
            })),
        )
        .await;
        assert_eq!(pop_mode.status, 200);
        let qm = pop_mode.json()["query"].as_str().unwrap().to_string();
        assert!(qm.contains("&zoom=fit-width"), "expected zoom=fit-width in query: {qm}");

        h1.abort();

        // 2. Native DesktopWindowHost mock mode
        let tmp_native = TempDir::new("zoom_native");
        let cfg2 = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state2 = AppState::new_with_config_path(cfg2, tmp_native.0.join("cfg.sqlite")).unwrap();
        state2.set_window_host(Arc::new(MockZoomHost {
            main_zoom: Mutex::new(1.15),
        }));
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let h2 = tokio::spawn(async move {
            let _ = axum::serve(listener2, build_router(state2)).await;
        });

        let gn = http_request(addr2, "GET", "/api/windows/zoom", None).await;
        assert_eq!(gn.status, 200);
        assert_eq!(gn.json()["native"], true);
        assert_eq!(gn.json()["zoom"], 1.15);

        let sn = http_request(
            addr2,
            "POST",
            "/api/windows/zoom",
            Some(&serde_json::json!({ "zoom": 5.0 })),
        )
        .await;
        assert_eq!(sn.status, 200);
        assert_eq!(sn.json()["native"], true);
        assert_eq!(sn.json()["zoom"], 2.0);

        let gn2 = http_request(addr2, "GET", "/api/windows/zoom", None).await;
        assert_eq!(gn2.json()["zoom"], 2.0);

        h2.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v5077_server_audit_regressions() {
        use pd_model::{ActionKind, Currency, GameFormat, GameType, Room, Street};
        use pd_storage::Database;

        let tmp = TempDir::new("pd_server_v5077_audit");
        let db_path = tmp.0.join("audit.pddb");
        let cfg_path = tmp.0.join("cfg.sqlite");

        // 1. PersistedDbSummaryEntry preserves all 12 GameFormat variants across serialization
        {
            let all_formats = [
                GameFormat::Cash,
                GameFormat::Mtt,
                GameFormat::Pko,
                GameFormat::MysteryBounty,
                GameFormat::BlastSpin,
                GameFormat::Sng,
                GameFormat::SnapZoom,
                GameFormat::AllInOrFold,
                GameFormat::Satellite,
                GameFormat::Flipout,
                GameFormat::BattleRoyale,
                GameFormat::RocketDash,
            ];
            let entry = handlers_db::PersistedDbSummaryEntry {
                stamp: 123,
                name: "audit".to_string(),
                path: db_path.display().to_string(),
                format_version: 2,
                active_segments: 1,
                total_hands: 12,
                tombstoned_hands: 0,
                total_events: 50,
                total_player_hands: 33,
                unique_players: 3,
                uploads_count: 1,
                tombstoned_uploads_count: 0,
                quarantined_hands: 0,
                card_overlays_live: 0,
                min_timestamp_utc: Some(1000),
                max_timestamp_utc: Some(2000),
                disk_bytes: 4096,
                bytes_per_hand: Some(372.0),
                db_uuid: "audit-db-uuid".to_string(),
                db_snapshot_sig: "1".to_string(),
                game_types: vec![("nlh".to_string(), 12)],
                game_formats: all_formats
                    .iter()
                    .enumerate()
                    .map(|(i, &f)| (dto::game_format_str(f).to_string(), (i + 1) as u64))
                    .collect(),
                summary_dirty: false,
                ev_overlay_backfill_pending: false,
                needs_formats_backfill: false,
                schema_v: handlers_db::DB_SUMMARY_CACHE_SCHEMA_V,
            };
            let rt_dto = entry.to_dto();
            for (i, &f) in all_formats.iter().enumerate() {
                assert_eq!(rt_dto.game_formats[i].game_format, dto::game_format_str(f));
            }
        }

        // 2. Build DB with 30 prefixed players (`PrefixHero00..29`), Splash/CashOut/Meta hand, and varied stacks/levels
        let bb = 10_000;
        let mut raw_hands: Vec<pd_model::CanonicalHand> = Vec::new();
        {
            let mut db = Database::open_or_create(&db_path).unwrap();
            // Hand 1: MTT PKO $25 level 5, 15bb stack, CashOut + Splash fee + Street::Meta Show
            let mut raw_meta = pd_model::RawParsedHand {
                room: Room::GGPoker,
                room_hand_id: "META_CASHOUT_1".into(),
                tournament_id: Some("777001".into()),
                table_name: "T_Meta".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Pko,
                currency: Currency::Chips,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_750_000_000,
                sb_units: 5_000,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 2_500,
                bounty_pool_cents: 0,
                tournament_level: 5,
                rake_units: 4_000,
                splash_fee_units: 2_000,
                splash_dropped_units: 0,
                jackpot_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: None,
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                buyin_currency: Currency::Usd,
                buyin_known: true,
                fixed_short_bb: false,
                seats: vec![
                    pd_model::RawSeat {
                        seat_no: 1,
                        player_name: "MetaHero".into(),
                        starting_stack: 15 * bb,
                        bounty: 0,
                        hole_cards: pd_model::HoleCards::parse_tokens("As Ks"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    pd_model::RawSeat {
                        seat_no: 2,
                        player_name: "MetaVillain".into(),
                        starting_stack: 15 * bb,
                        bounty: 0,
                        hole_cards: pd_model::HoleCards::parse_tokens("Qh Qd"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                    pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                    pd_model::RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::SplashDrop,
                        amount: 0,
                        is_raise_to: false,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: true,
                    },
                    pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::AllIn, 145_000),
                    pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::Call, 140_000),
                    pd_model::RawEvent::simple(1, Street::Showdown, ActionKind::CashOut, 294_000),
                ],
                boards: {
                    let mut bs = pd_model::BoardSet::EMPTY;
                    bs.set_board(
                        0,
                        &[
                            pd_model::Card::parse("2c").unwrap(),
                            pd_model::Card::parse("5d").unwrap(),
                            pd_model::Card::parse("9h").unwrap(),
                            pd_model::Card::parse("Jc").unwrap(),
                            pd_model::Card::parse("4s").unwrap(),
                        ],
                    );
                    bs
                },
                raw_text: String::new(),
            };
            let _ = &mut raw_meta;
            let mut ch1 = pd_model::canonicalize_and_verify(raw_meta, 1, 1).unwrap();
            // Inject Street::Meta observer / chat note at start to test exporter resilience
            ch1.events.insert(
                0,
                pd_model::EventV2Rec {
                    actor_seat: 0xFF,
                    street: Street::Meta as u8,
                    action: ActionKind::Check as u8,
                    action_num_on_street: 0,
                    active_players_with_chips: 2,
                    players_in_pot: 2,
                    aggressor_seat: 0xFF,
                    board_idx: 0,
                    flags: 0,
                    time_ms: 0,
                    amount: 0,
                    total_street_bet: 0,
                    effective_amount: 0,
                    pot_before: 0,
                    street_initial_pot: 0,
                    prev_bet_increment: 0,
                    own_stack_before: 0,
                    eff_stack_at_decision: 0,
                    eff_stack_vpiped: 0,
                    actor_invested_before: 0,
                },
            );
            raw_hands.push(ch1);

            // Hand 2: 60bb eff, $5 buyin, level 1, BTN
            let mut raw2 = pd_model::RawParsedHand {
                room: Room::GGPoker,
                room_hand_id: "STACK_60BB".into(),
                tournament_id: Some("777002".into()),
                table_name: "T_Deep".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Mtt,
                currency: Currency::Chips,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_750_001_000,
                sb_units: 5_000,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 500,
                bounty_pool_cents: 0,
                tournament_level: 1,
                rake_units: 0,
                splash_fee_units: 0,
                splash_dropped_units: 0,
                jackpot_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: None,
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                buyin_currency: Currency::Usd,
                buyin_known: true,
                fixed_short_bb: false,
                seats: vec![
                    pd_model::RawSeat {
                        seat_no: 1,
                        player_name: "MetaHero".into(),
                        starting_stack: 60 * bb,
                        bounty: 0,
                        hole_cards: pd_model::HoleCards::parse_tokens("Ac Qc"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    pd_model::RawSeat {
                        seat_no: 2,
                        player_name: "DeepSb".into(),
                        starting_stack: 60 * bb,
                        bounty: 0,
                        hole_cards: pd_model::HoleCards::EMPTY,
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    pd_model::RawSeat {
                        seat_no: 3,
                        player_name: "DeepBb".into(),
                        starting_stack: 60 * bb,
                        bounty: 0,
                        hole_cards: pd_model::HoleCards::EMPTY,
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                    pd_model::RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                    pd_model::RawEvent {
                        is_raise_to: true,
                        ..pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 25_000)
                    },
                    pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                    pd_model::RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                    pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 15_000),
                    pd_model::RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 25_000),
                ],
                boards: pd_model::BoardSet::EMPTY,
                raw_text: String::new(),
            };
            let _ = &mut raw2;
            let mut ch2 = pd_model::canonicalize_and_verify(raw2, 2, 1).unwrap();
            ch2.events.insert(
                0,
                pd_model::EventV2Rec {
                    actor_seat: 0xFF,
                    street: Street::Meta as u8,
                    action: ActionKind::Check as u8,
                    action_num_on_street: 0,
                    active_players_with_chips: 3,
                    players_in_pot: 3,
                    aggressor_seat: 0xFF,
                    board_idx: 0,
                    flags: 0,
                    time_ms: 0,
                    amount: 0,
                    total_street_bet: 0,
                    effective_amount: 0,
                    pot_before: 0,
                    street_initial_pot: 0,
                    prev_bet_increment: 0,
                    own_stack_before: 0,
                    eff_stack_at_decision: 0,
                    eff_stack_vpiped: 0,
                    actor_invested_before: 0,
                },
            );
            raw_hands.push(ch2);

            // 30 prefixed players (PrefixHero00..29) so q="PrefixHero"&limit=25 would miss PrefixHero29!
            let mut batch = Vec::new();
            for i in 0..30usize {
                let name = format!("PrefixHero{i:02}");
                let mut r_p = pd_model::RawParsedHand {
                    room: Room::PokerStars,
                    room_hand_id: format!("PREF_{i}"),
                    tournament_id: None,
                    table_name: "T_Pref".into(),
                    game_type: GameType::Nlh,
                    format: GameFormat::Cash,
                    currency: Currency::Usd,
                    table_max: 2,
                    button_seat: 1,
                    timestamp_utc: 1_750_002_000 + i as i64,
                    sb_units: 5_000,
                    bb_units: bb,
                    ante_units: 0,
                    straddle_units: 0,
                    buyin_cents: 0,
                    bounty_pool_cents: 0,
                    tournament_level: 0,
                    rake_units: 0,
                    splash_fee_units: 0,
                    splash_dropped_units: 0,
                    jackpot_units: 0,
                    cashout_fee_units: 0,
                    total_pot_reported: None,
                    is_rit: false,
                    is_two_boards: false,
                    is_bomb_pot: false,
                    buyin_currency: Currency::Usd,
                    buyin_known: false,
                    fixed_short_bb: false,
                    seats: vec![
                        pd_model::RawSeat {
                            seat_no: 1,
                            player_name: name,
                            starting_stack: 100 * bb,
                            bounty: 0,
                            hole_cards: pd_model::HoleCards::parse_tokens("Ah Kd"),
                            is_hero: true,
                            is_sitting_out: false,
                            showed_hand: false,
                            mucked_hand: false,
                        },
                        pd_model::RawSeat {
                            seat_no: 2,
                            player_name: "StaticBot".into(),
                            starting_stack: 100 * bb,
                            bounty: 0,
                            hole_cards: pd_model::HoleCards::EMPTY,
                            is_hero: false,
                            is_sitting_out: false,
                            showed_hand: false,
                            mucked_hand: false,
                        },
                    ],
                    events: vec![
                        pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                        pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                        pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                        pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 5_000),
                        pd_model::RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 10_000),
                    ],
                    boards: pd_model::BoardSet::EMPTY,
                    raw_text: String::new(),
                };
                let _ = &mut r_p;
                batch.push(pd_model::canonicalize_and_verify(r_p, 10 + i as u64, 1).unwrap());
            }
            raw_hands.extend(batch);
            db.ingest_hands("v5077_audit.txt", raw_hands, vec![]).unwrap();
        }

        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: Some(db_path.clone()),
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, cfg_path).unwrap();
        let state_ref = state.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });

        let pl_meta = http_request(addr, "GET", "/api/players?q=MetaHero", None).await;
        let meta_pid = pl_meta.json()["players"][0]["player_id"].as_u64().unwrap();

        // 3. Direct GET /api/players?player_id=... for 30th prefixed player
        let pl29_list = http_request(addr, "GET", "/api/players?q=PrefixHero29&limit=5", None).await;
        let pid29 = pl29_list.json()["players"][0]["player_id"].as_u64().unwrap();
        let direct = http_request(addr, "GET", &format!("/api/players?player_id={pid29}"), None).await;
        assert_eq!(direct.status, 200);
        assert_eq!(direct.json()["total"], 1);
        assert_eq!(direct.json()["players"][0]["name"], "PrefixHero29");

        // 4. player_graph (pool + single player) respects eff_stack_at_decision & min_tournament_level
        let pg_single = http_request(
            addr,
            "POST",
            "/api/players/graph",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": meta_pid },
                "filter": {
                    "stack_filters": [{ "basis": "eff_stack_at_decision", "min_bb": 10.0, "max_bb": 20.0 }]
                }
            })),
        )
        .await;
        assert_eq!(pg_single.status, 200);
        assert_eq!(pg_single.json()["total_hands"], 1);

        let pg_pool = http_request(
            addr,
            "POST",
            "/api/players/graph",
            Some(&serde_json::json!({
                "subject": { "kind": "all" },
                "filter": {
                    "min_level": 5,
                    "stack_filters": [{ "basis": "eff_stack_at_decision", "min_bb": 10.0, "max_bb": 20.0 }]
                }
            })),
        )
        .await;
        assert_eq!(pg_pool.status, 200);
        assert_eq!(pg_pool.json()["total_hands"], 1);

        // 5. Synthesized PokerStars HH exporter (`Street::Meta`, `SplashDrop`, CashOut, Rake, Splash fee sign)
        let exp = http_request(addr, "GET", "/api/hands/1", None).await;
        assert_eq!(exp.status, 200);
        let hh_text = exp.json()["export_hh"].as_str().unwrap().to_string();
        let hc_pos = hh_text.find("*** HOLE CARDS ***").expect("hole cards header");
        let sb_pos = hh_text.find("posts small blind").expect("sb post");
        assert!(sb_pos < hc_pos, "SplashDrop/Meta must not emit HOLE CARDS before blinds:\n{hh_text}");
        let pre_allin_pos = hh_text.find("is all-in").expect("preflop allin line");
        assert!(
            !hh_text[..pre_allin_pos].contains("*** FLOP ***"),
            "Street::Meta must not prematurely emit FLOP:\n{hh_text}"
        );
        assert!(hh_text.contains("Board [2c 5d 9h Jc 4s]"), "Summary board missing:\n{hh_text}");
        assert!(hh_text.contains("collected"), "CashOut must emit collected:\n{hh_text}");
        assert!(
            hh_text.contains("Total pot 30 | Rake 0.4"),
            "Total pot (294k + 4k + 2k = 300k units = 30 chips) & Rake (4k units = 0.4 chips) must match:\n{hh_text}"
        );
        // Round-trip parse with pd_parsers::parse_hand_auto
        let parsed_rt = pd_parsers::parse_hand_auto(&hh_text);
        assert!(parsed_rt.is_ok(), "exported HH must parse cleanly: {:?}\n{hh_text}", parsed_rt.err());

        // Also check Bulochka internal exporter (`format_hand_as_ps_tournament_utc_with_names`) on supported MTT hand #2 with Street::Meta
        #[cfg(feature = "cloud")]
        {
        {
            let (_p, db_arc) = state_ref.active_db().unwrap();
            let db = db_arc.read().unwrap();
            let stored = db.get_hand_by_uid(2).unwrap().unwrap();
            let (_, _, bul_hh) = handlers_bulochka::format_hand_as_ps_tournament_utc_with_names(
                &stored,
                meta_pid,
                |pid| db.player_name_owned(pid).map(|(_, n)| n),
            )
            .unwrap();
            let b_hc = bul_hh.find("*** HOLE CARDS ***").unwrap();
            let b_sb = bul_hh.find("posts small blind").unwrap();
            assert!(b_sb < b_hc);
            assert!(
                bul_hh.contains("Total pot 2.5 | Rake 0"),
                "Bulochka HH Total pot/Rake:\n{bul_hh}"
            );
            let b_parsed = pd_parsers::parse_hand_auto(&bul_hh);
            assert!(b_parsed.is_ok(), "Bulochka HH must parse cleanly: {:?}\n{bul_hh}", b_parsed.err());
        }

        // 6. Vychitka preview applies buyin, position, and stack filters
        let vy_all = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": meta_pid }
            })),
        )
        .await;
        assert_eq!(vy_all.json()["eligible_mtt_nlh"], 1);

        let vy_matching = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": meta_pid },
                "filter": {
                    "min_buyin_cents": 400,
                    "max_buyin_cents": 600,
                    "positions": ["BTN"],
                    "stack_filters": [{ "basis": "eff_stack_at_decision", "min_bb": 50.0, "max_bb": 70.0 }]
                }
            })),
        )
        .await;
        assert_eq!(vy_matching.json()["eligible_mtt_nlh"], 1);

        let vy_filtered = http_request(
            addr,
            "POST",
            "/api/bulochka/vychitka/preview",
            Some(&serde_json::json!({
                "subject": { "kind": "player", "player_id": meta_pid },
                "filter": {
                    "min_buyin_cents": 2000,
                    "stack_filters": [{ "basis": "eff_stack_at_decision", "min_bb": 10.0, "max_bb": 20.0 }]
                }
            })),
        )
        .await;
        assert_eq!(vy_filtered.json()["eligible_mtt_nlh"], 0);
        }

        // 7. Dirty summary flag bypasses O(1) summaries
        {
            let (_p, db_arc) = state_ref.active_db().unwrap();
            let mut db = db_arc.write().unwrap();
            db.debug_force_summary_dirty_delta(meta_pid, 99_999).unwrap();
            assert!(db.is_summary_dirty(), "summary_dirty flag must be set");
        }

        let sb = http_request(
            addr,
            "POST",
            "/api/stats/by-player",
            Some(&serde_json::json!({ "stat_ids": ["HANDS"], "min_hands": 1, "limit": 50 })),
        )
        .await;
        assert_eq!(sb.status, 200);
        let meta_row = sb.json()["players"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["player_id"].as_u64() == Some(meta_pid))
            .cloned()
            .unwrap();
        assert_eq!(
            meta_row["stats"]["HANDS"]["opps"], 2,
            "dirty summary must bypass stale 99999 summary row in stats_by_player"
        );

        let hd = http_request(
            addr,
            "GET",
            &format!("/api/hands/1?target_player_id={meta_pid}"),
            None,
        )
        .await;
        assert_eq!(hd.status, 200);
        let hero_badge_hands = hd.json()["seats"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["player_id"].as_u64() == Some(meta_pid))
            .and_then(|p| p["live_stats"]["hands"].as_u64())
            .unwrap();
        assert_eq!(
            hero_badge_hands, 2,
            "dirty summary must bypass stale 99999 summary row in quick_stats"
        );

        srv.abort();
    }

    #[test]
    fn v5083_eva_all_fold_to_bb_e2e_walks_dead_sb_and_negatives() {
        use pd_h2n::{
            ActionInFilter, ActionParam, ActionRow, CompiledPopupBundle, ExpressionStatEntity,
            FilterEntity, H2nActionType, H2nStreet, HandOptionParam, ImportedCell,
            ImportedCellKind, ImportedPage, ImportedPopup, MultiEntityHeader, RangeF64,
            ResolvedCellStyle, StatisticalExpression, StreetDetails, StreetFilter,
        };
        use pd_model::{canonicalize_and_verify, Room};
        use pd_parsers::archive::split_hands_str;
        use pd_parsers::parse_hand_auto;
        use pd_stats::{
            compute_cell_distribution, CellDistributionRequest, QueryFilter, StatEngine,
            StatRegistry, Subject,
        };
        use pd_storage::Database;
        use std::collections::BTreeMap;

        let tmp = TempDir::new("v5083_eva_walk_e2e");
        let db_dir = tmp.0.join("eva_walks.pddb");
        let mut db = Database::open_or_create(&db_dir).unwrap();

        // Anonymized structural mirrors of all 6 walk formats + 2max/4max/BB-ante walks + negatives
        let raw_feed = r#"<session sessioncode="910001"><general><gametype>Holdem NL 400/800</gametype><currency>USD</currency><tablename>T1</tablename><tablesize>7</tablesize></general>
<game gamecode="910094295">
  <general><startdate>2026-12-08 15:23:37</startdate><smallblind>400</smallblind><bigblind>800</bigblind><ante>120</ante>
  <players>
    <player addon="0" bet="120" chips="100,000" dealer="1" name="WalkP1" rebuy="0" reg_code="" seat="1" win="0"/>
    <player addon="0" bet="520" chips="100,000" dealer="0" name="WalkP2" rebuy="0" reg_code="" seat="3" win="0"/>
    <player addon="0" bet="920" chips="107,220" dealer="0" name="WalkHero" rebuy="0" reg_code="1" seat="6" win="1,520"/>
    <player addon="0" bet="120" chips="71,403" dealer="0" name="WalkP3" rebuy="0" reg_code="" seat="8" win="0"/>
    <player addon="0" bet="120" chips="132,726" dealer="0" name="WalkP4" rebuy="0" reg_code="" seat="9" win="0"/>
    <player addon="0" bet="120" chips="38,573" dealer="0" name="WalkP5" rebuy="0" reg_code="" seat="10" win="0"/>
  </players></general>
  <round no="0">
    <action no="1" player="WalkP2" sum="120" type="15"/><action no="2" player="WalkHero" sum="120" type="15"/>
    <action no="3" player="WalkP3" sum="120" type="15"/><action no="4" player="WalkP4" sum="120" type="15"/>
    <action no="5" player="WalkP5" sum="120" type="15"/><action no="6" player="WalkP1" sum="120" type="15"/>
    <action no="7" player="WalkP2" sum="400" type="1"/><action no="8" player="WalkHero" sum="800" type="2"/>
  </round>
  <round no="1">
    <cards player="WalkHero" type="Pocket">D6 C9</cards>
    <action no="9" player="WalkP3" sum="0" type="0"/><action no="10" player="WalkP4" sum="0" type="0"/>
    <action no="11" player="WalkP5" sum="0" type="0"/><action no="12" player="WalkP1" sum="0" type="0"/>
    <action no="13" player="WalkP2" sum="0" type="0"/>
  </round>
</game>
<game gamecode="910100129">
  <general><startdate>2026-12-08 22:05:20</startdate><smallblind>4,000</smallblind><bigblind>8,000</bigblind><ante>800</ante>
  <players>
    <player addon="0" bet="800" chips="98,500" dealer="0" name="WalkP3" rebuy="0" reg_code="" seat="1" win="0"/>
    <player addon="0" bet="800" chips="99,200" dealer="0" name="WalkP4" rebuy="0" reg_code="" seat="2" win="0"/>
    <player addon="0" bet="800" chips="276,288" dealer="0" name="WalkP5" rebuy="0" reg_code="" seat="4" win="0"/>
    <player addon="0" bet="800" chips="193,222" dealer="1" name="WalkBtn" rebuy="0" reg_code="" seat="5" win="0"/>
    <player addon="0" bet="8,800" chips="1,389,785" dealer="0" name="WalkHero" rebuy="0" reg_code="1" seat="7" win="5,600"/>
    <player addon="0" bet="800" chips="687,627" dealer="0" name="WalkP6" rebuy="0" reg_code="" seat="9" win="0"/>
    <player addon="0" bet="800" chips="224,190" dealer="0" name="WalkP7" rebuy="0" reg_code="" seat="10" win="0"/>
  </players></general>
  <round no="0">
    <action no="1" player="WalkHero" sum="800" type="15"/><action no="2" player="WalkP6" sum="800" type="15"/>
    <action no="3" player="WalkP7" sum="800" type="15"/><action no="4" player="WalkP3" sum="800" type="15"/>
    <action no="5" player="WalkP4" sum="800" type="15"/><action no="6" player="WalkP5" sum="800" type="15"/>
    <action no="7" player="WalkBtn" sum="800" type="15"/><action no="8" player="WalkHero" sum="8,000" type="2"/>
  </round>
  <round no="1">
    <cards player="WalkHero" type="Pocket">C5 D9</cards>
    <action no="9" player="WalkP6" sum="0" type="0"/><action no="10" player="WalkP7" sum="0" type="0"/>
    <action no="11" player="WalkP3" sum="0" type="0"/><action no="12" player="WalkP4" sum="0" type="0"/>
    <action no="13" player="WalkP5" sum="0" type="0"/><action no="14" player="WalkBtn" sum="0" type="0"/>
  </round>
</game>
<game gamecode="910100126">
  <general><startdate>2026-12-08 22:03:08</startdate><smallblind>3,500</smallblind><bigblind>7,000</bigblind><ante>700</ante>
  <players>
    <player addon="0" bet="4,200" chips="248,300" dealer="0" name="WalkSb" rebuy="0" reg_code="" seat="2" win="0"/>
    <player addon="0" bet="7,700" chips="273,588" dealer="0" name="WalkHero" rebuy="0" reg_code="1" seat="4" win="11,900"/>
    <player addon="0" bet="700" chips="206,422" dealer="0" name="WalkP3" rebuy="0" reg_code="" seat="5" win="0"/>
    <player addon="0" bet="700" chips="205,882" dealer="0" name="WalkP4" rebuy="0" reg_code="" seat="6" win="0"/>
    <player addon="0" bet="700" chips="1,282,698" dealer="0" name="WalkP5" rebuy="0" reg_code="" seat="7" win="0"/>
    <player addon="0" bet="700" chips="689,827" dealer="0" name="WalkP6" rebuy="0" reg_code="" seat="9" win="0"/>
    <player addon="0" bet="700" chips="106,195" dealer="1" name="WalkBtn" rebuy="0" reg_code="" seat="10" win="0"/>
  </players></general>
  <round no="0">
    <action no="1" player="WalkSb" sum="700" type="15"/><action no="2" player="WalkHero" sum="700" type="15"/>
    <action no="3" player="WalkP3" sum="700" type="15"/><action no="4" player="WalkP4" sum="700" type="15"/>
    <action no="5" player="WalkP5" sum="700" type="15"/><action no="6" player="WalkP6" sum="700" type="15"/>
    <action no="7" player="WalkBtn" sum="700" type="15"/>
    <action no="8" player="WalkSb" sum="3,500" type="1"/><action no="9" player="WalkHero" sum="7,000" type="2"/>
  </round>
  <round no="1">
    <cards player="WalkHero" type="Pocket">SA CA</cards>
    <action no="10" player="WalkP3" sum="0" type="0"/><action no="11" player="WalkP4" sum="0" type="0"/>
    <action no="12" player="WalkP5" sum="0" type="0"/><action no="13" player="WalkP6" sum="0" type="0"/>
    <action no="14" player="WalkBtn" sum="0" type="0"/><action no="15" player="WalkSb" sum="0" type="0"/>
  </round>
</game>
</session>

PokerStars Hand #9200111705: Tournament #9201, Bounty Hunters Special $15 Hold'em No Limit - Level I (50/100) - 2026/12/08 11:34:14
Table 'GG 23' 7-max Seat #6 is the button
Seat 2: WalkHero (9,740 in chips)
Seat 3: WalkP3 (10,545 in chips)
Seat 4: WalkP4 (10,497 in chips)
Seat 5: WalkP5 (9,845 in chips)
Seat 6: WalkBtn (9,593 in chips)
Seat 7: WalkSb (9,840 in chips)
WalkSb: posts the ante 15
WalkBtn: posts the ante 15
WalkP4: posts the ante 15
WalkP3: posts the ante 15
WalkHero: posts the ante 15
WalkP5: posts the ante 15
WalkSb: posts small blind 50
WalkHero: posts big blind 100
*** HOLE CARDS ***
Dealt to WalkHero [2h 4d]
WalkP3: folds
WalkP4: folds
WalkP5: folds
WalkBtn: folds
WalkSb: folds
Uncalled bet (50) returned to WalkHero
*** SHOWDOWN ***
WalkHero collected 190 from pot
*** SUMMARY ***
Total pot 190 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Seat 2: WalkHero (big blind) collected (190)
Seat 3: WalkP3 folded before Flop
Seat 4: WalkP4 folded before Flop
Seat 5: WalkP5 folded before Flop
Seat 6: WalkBtn (button) folded before Flop
Seat 7: WalkSb (small blind) folded before Flop

PokerStars Hand #9200111616: Tournament #9202, Asia $25 Hold'em No Limit - Level II (30/60) - 2026/12/08 11:17:33
Table 'GG 28' 8-max Seat #4 is the button
Seat 1: WalkP3 (10,794 in chips)
Seat 2: WalkP4 (30,856 in chips)
Seat 4: WalkBtn (9,896 in chips)
Seat 6: WalkSb (10,521 in chips)
Seat 7: WalkHero (8,521 in chips)
Seat 8: WalkP5 (9,979 in chips)
WalkSb: posts the ante 7
WalkHero: posts the ante 7
WalkP3: posts the ante 7
WalkP4: posts the ante 7
WalkBtn: posts the ante 7
WalkP5: posts the ante 7
WalkSb: posts small blind 30
WalkHero: posts big blind 60
*** HOLE CARDS ***
Dealt to WalkHero [As 6s]
WalkP5: folds
WalkP3: folds
WalkP4: folds
WalkBtn: folds
WalkSb: folds
Uncalled bet (30) returned to WalkHero
*** SHOWDOWN ***
WalkHero collected 102 from pot
*** SUMMARY ***
Total pot 102 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Seat 1: WalkP3 folded before Flop
Seat 2: WalkP4 folded before Flop
Seat 4: WalkBtn (button) folded before Flop
Seat 6: WalkSb (small blind) folded before Flop
Seat 7: WalkHero (big blind) collected (102)
Seat 8: WalkP5 folded before Flop

PokerStars Hand #9200111999: Tournament #9203, Mega $10 Hold'em No Limit - Level III (50/100) - 2026/12/08 12:00:00
Table '7-max BB Ante' 7-max Seat #6 is the button
Seat 1: WalkP3 (10,000 in chips)
Seat 2: WalkP4 (10,000 in chips)
Seat 4: WalkP5 (10,000 in chips)
Seat 5: WalkP6 (10,000 in chips)
Seat 6: WalkBtn (10,000 in chips)
Seat 7: WalkSb (10,000 in chips)
Seat 8: WalkHero (10,000 in chips)
WalkSb: posts small blind 50
WalkHero: posts big blind 100
WalkHero: posts the ante 100
*** HOLE CARDS ***
Dealt to WalkHero [Ks Kd]
WalkP3: folds
WalkP4: folds
WalkP5: folds
WalkP6: folds
WalkBtn: folds
WalkSb: folds
Uncalled bet (50) returned to WalkHero
*** SHOWDOWN ***
WalkHero collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
Seat 8: WalkHero (big blind) collected (200)

PokerStars Hand #9200200001: Tournament #9204, Hold'em No Limit - Level II (50/100) - 2026/12/08 12:10:00
Table 'Neg Open' 6-max Seat #1 is the button
Seat 1: WalkBtn (10,000 in chips)
Seat 2: WalkSb (10,000 in chips)
Seat 3: WalkHero (10,000 in chips)
Seat 4: WalkP3 (10,000 in chips)
Seat 5: WalkP4 (10,000 in chips)
Seat 6: WalkP5 (10,000 in chips)
WalkSb: posts small blind 50
WalkHero: posts big blind 100
*** HOLE CARDS ***
Dealt to WalkHero [Qh Qd]
WalkP3: raises 150 to 250
WalkP4: folds
WalkP5: folds
WalkBtn: folds
WalkSb: folds
WalkHero: folds
Uncalled bet (150) returned to WalkP3
*** SHOWDOWN ***
WalkP3 collected 250 from pot
*** SUMMARY ***
Total pot 250 | Rake 0
Seat 4: WalkP3 collected (250)

PokerStars Hand #9200200002: Tournament #9204, Hold'em No Limit - Level II (50/100) - 2026/12/08 12:11:00
Table 'Neg Limp' 6-max Seat #1 is the button
Seat 1: WalkBtn (10,000 in chips)
Seat 2: WalkSb (10,000 in chips)
Seat 3: WalkHero (10,000 in chips)
Seat 4: WalkP3 (10,000 in chips)
Seat 5: WalkP4 (10,000 in chips)
Seat 6: WalkP5 (10,000 in chips)
WalkSb: posts small blind 50
WalkHero: posts big blind 100
*** HOLE CARDS ***
Dealt to WalkHero [7h 7c]
WalkP3: folds
WalkP4: calls 100
WalkP5: folds
WalkBtn: folds
WalkSb: folds
WalkHero: checks
*** FLOP *** [2c 5d 9h]
WalkHero: checks
WalkP4: checks
*** SHOWDOWN ***
WalkP4: shows [Kc Td] (high card King)
WalkHero: shows [7h 7c] (a pair of Sevens)
WalkHero collected 250 from pot
*** SUMMARY ***
Total pot 250 | Rake 0
Seat 3: WalkHero (big blind) won (250)

PokerStars Hand #9200200003: Tournament #9204, Hold'em No Limit - Level II (50/100) - 2026/12/08 12:12:00
Table 'Neg SbRaiseBbFold' 6-max Seat #1 is the button
Seat 1: WalkBtn (10,000 in chips)
Seat 2: WalkSb (10,000 in chips)
Seat 3: WalkHero (10,000 in chips)
Seat 4: WalkP3 (10,000 in chips)
Seat 5: WalkP4 (10,000 in chips)
Seat 6: WalkP5 (10,000 in chips)
WalkSb: posts small blind 50
WalkHero: posts big blind 100
*** HOLE CARDS ***
Dealt to WalkHero [3c 8d]
WalkP3: folds
WalkP4: folds
WalkP5: folds
WalkBtn: folds
WalkSb: raises 200 to 300
WalkHero: folds
Uncalled bet (200) returned to WalkSb
*** SHOWDOWN ***
WalkSb collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
Seat 2: WalkSb (small blind) collected (200)

PokerStars Hand #9200200004: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/08 12:13:00
Table 'Neg StraddleCash' 6-max Seat #1 is the button
Seat 1: WalkBtn (100 in chips)
Seat 2: WalkSb (100 in chips)
Seat 3: WalkHero (100 in chips)
Seat 4: WalkP3 (100 in chips)
Seat 5: WalkP4 (100 in chips)
Seat 6: WalkP5 (100 in chips)
WalkSb: posts small blind $0.50
WalkHero: posts big blind $1.00
WalkP3: posts straddle $2.00
*** HOLE CARDS ***
Dealt to WalkHero [Ac Jd]
WalkP4: folds
WalkP5: folds
WalkBtn: folds
WalkSb: folds
WalkHero: raises $4.00 to $6.00
WalkP3: folds
Uncalled bet ($4.00) returned to WalkHero
*** SHOWDOWN ***
WalkHero collected $4.50 from pot
*** SUMMARY ***
Total pot $4.50 | Rake $0.00
Seat 3: WalkHero (big blind) collected ($4.50)

PokerStars Hand #9200200005: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/08 12:14:00
Table 'Neg SbAllinPost' 3-max Seat #1 is the button
Seat 1: WalkBtn (100 in chips)
Seat 2: WalkSb (0.50 in chips)
Seat 3: WalkHero (100 in chips)
WalkSb: posts small blind $0.50 and is all-in
WalkHero: posts big blind $1.00
*** HOLE CARDS ***
Dealt to WalkHero [Kd 4s]
WalkBtn: folds
Uncalled bet ($0.50) returned to WalkHero
*** FLOP *** [2s 7c Jd]
*** TURN *** [2s 7c Jd] [9h]
*** RIVER *** [2s 7c Jd 9h] [Ac]
*** SHOW DOWN ***
WalkSb: shows [Ah 5c] (a pair of Aces)
WalkHero: shows [Kd 4s] (high card Ace)
WalkSb collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0.00
Seat 2: WalkSb (small blind) won ($1.00)
"#;

        let (xml_feed, ps_feed) = raw_feed
            .split_once("</session>")
            .map(|(pre, post)| (format!("{pre}</session>"), post))
            .unwrap();
        let mut chunks = split_hands_str(&xml_feed);
        chunks.extend(split_hands_str(ps_feed));
        assert_eq!(chunks.len(), 11, "split_hands_str should extract all 11 test hands");
        let mut canon = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let r = parse_hand_auto(chunk).unwrap_or_else(|e| panic!("hand #{i} parse error: {e:?}\n{chunk}"));
            let mut ch = canonicalize_and_verify(r, (i + 1) as u64, 1)
                .unwrap_or_else(|e| panic!("hand #{i} verify error: {e:?}\n{chunk}"));
            pd_equity::classify::enrich_hand(&mut ch);
            canon.push(ch);
        }
        db.ingest_hands("v5083_walks.txt", canon, vec![]).unwrap();

        let mk_walk_filter = |id: i32, name: &str, left: Option<f64>, right: Option<f64>| FilterEntity {
            header: MultiEntityHeader { id, name: name.into(), ..Default::default() },
            streets: vec![StreetFilter {
                street: H2nStreet::Pre,
                details: left.map(|l| StreetDetails {
                    initial_players_count: Some(RangeF64 { left: Some(l), right }),
                    initial_pot: Some(RangeF64 { left: Some(0.0), right: None }),
                }),
                branches: vec![ActionRow {
                    actions: vec![ActionInFilter {
                        action_type: H2nActionType::Fold,
                        is_players_action: false,
                        positions_mask: Some(2), // SB
                        params: vec![
                            ActionParam { id: 0, name: Some("IsFirstNonFoldActionOnStreet".into()), value: 1.0 },
                            ActionParam { id: 3, name: Some("IsFirstPlayersActionOnStreet".into()), value: 1.0 },
                            ActionParam { id: 4, name: Some("IsLastPlayersActionOnStreet".into()), value: 1.0 },
                        ],
                        ..Default::default()
                    }],
                }],
            }],
            hand_options: {
                let mut ho = Vec::new();
                if let Some(l) = left {
                    ho.push(HandOptionParam { id: 7, name: Some("PlayersInHandLeft".into()), value: l, decoded_positions: Vec::new() });
                }
                if let Some(r) = right {
                    ho.push(HandOptionParam { id: 8, name: Some("PlayersInHandRight".into()), value: r, decoded_positions: Vec::new() });
                }
                ho.push(HandOptionParam { id: 17, name: Some("PlayersPosition".into()), value: 1.0, decoded_positions: Vec::new() });
                ho
            },
            ..Default::default()
        };

        let mk_hero_pre_act = |id: i32, name: &str, act: H2nActionType| FilterEntity {
            header: MultiEntityHeader { id, name: name.into(), ..Default::default() },
            streets: vec![StreetFilter {
                street: H2nStreet::Pre,
                details: None,
                branches: vec![ActionRow {
                    actions: vec![ActionInFilter {
                        action_type: act,
                        is_players_action: true,
                        positions_mask: Some(1),
                        params: vec![ActionParam { id: 3, name: Some("IsFirstPlayersActionOnStreet".into()), value: 1.0 }],
                        ..Default::default()
                    }],
                }],
            }],
            hand_options: vec![HandOptionParam { id: 17, name: Some("PlayersPosition".into()), value: 1.0, decoded_positions: Vec::new() }],
            ..Default::default()
        };

        let mk_all_bb = || FilterEntity {
            header: MultiEntityHeader { id: 1977423805, name: "All_Hands_BB_TOT".into(), ..Default::default() },
            hand_options: vec![HandOptionParam { id: 17, name: Some("PlayersPosition".into()), value: 1.0, decoded_positions: Vec::new() }],
            ..Default::default()
        };

        let filters = BTreeMap::from([
            (-2126733503, mk_walk_filter(-2126733503, "All_Fold_ToBB", None, Some(9.0))),
            (884568070, mk_walk_filter(884568070, "All_Fold_ToBB_5-6max", Some(5.0), Some(6.0))),
            (705663364, mk_walk_filter(705663364, "All_Fold_ToBB_7-9max", Some(7.0), Some(9.0))),
            (621198750, mk_hero_pre_act(621198750, "Raise_BB_TOT", H2nActionType::Raise)),
            (1730688634, mk_hero_pre_act(1730688634, "Call_BB_TOT", H2nActionType::Call)),
            (304822203, mk_hero_pre_act(304822203, "Check_BB_TOT", H2nActionType::Check)),
            (-414847692, mk_hero_pre_act(-414847692, "PreflopFold_BB_TOT", H2nActionType::Fold)),
            (1977423805, mk_all_bb()),
        ]);

        let mk_expr = |id: i32, name: &str, formula: &str| ExpressionStatEntity {
            header: MultiEntityHeader { id, name: name.into(), ..Default::default() },
            expression: StatisticalExpression {
                formula: formula.into(),
                filter_ids: Vec::new(),
            },
            ..Default::default()
        };
        let expressions = BTreeMap::from([
            (598294451, mk_expr(598294451, "C_All_Folded_toBB_Perfect", "cases(-2126733503)")),
            (-612956558, mk_expr(-612956558, "EV_All_Folded_toBB_Perfect", "AmountWon(-2126733503)/cases(-2126733503)*100")),
            (-1146440004, mk_expr(-1146440004, "C_All_Folded_toBB_Perfect_5-6max", "cases(884568070)")),
            (-597228700, mk_expr(-597228700, "EV_All_Folded_toBB_Perfect_5-6max", "AmountWon(884568070)/cases(884568070)*100")),
            (196079713, mk_expr(196079713, "C_All_Folded_toBB_Perfect_7-9max", "cases(705663364)")),
            (-2024498202, mk_expr(-2024498202, "EV_All_Folded_toBB_Perfect_7-9max", "AmountWon(705663364)/cases(705663364)*100")),
            (1960455081, mk_expr(1960455081, "EV_BB_TOT", "(AmountWon(-414847692)/cases(-414847692)*100)*(cases(-414847692)/cases(1977423805)) + (AmountWon(-2126733503)/cases(-2126733503)*100)*(cases(-2126733503)/cases(1977423805))")),
        ]);

        let popup = ImportedPopup {
            name: "EVA_Walk_Test".into(),
            pages: vec![ImportedPage {
                id: "p1".into(),
                title: "EVa".into(),
                rows: 1,
                cols: 2,
                panels: Vec::new(),
                cells: vec![
                    ImportedCell {
                        panel_idx: 0, row: 0, col: 0, row_span: 1, col_span: 1, label: None,
                        content: ImportedCellKind::FilterStat {
                            filter_id: -2126733503, filter_name: Some("All_Fold_ToBB".into()),
                            resolved: true,
                        },
                        style: ResolvedCellStyle::default(),
                        color_ranges_dependency_id: None,
                        assigned_popup_id: None,
                        display_options: None,
                    },
                    ImportedCell {
                        panel_idx: 0, row: 0, col: 1, row_span: 1, col_span: 1, label: None,
                        content: ImportedCellKind::ExpressionStat {
                            expression_id: 1960455081, expression_name: Some("EV_BB_TOT".into()),
                            formula: Some("(AmountWon(-414847692)/cases(-414847692)*100)*(cases(-414847692)/cases(1977423805)) + (AmountWon(-2126733503)/cases(-2126733503)*100)*(cases(-2126733503)/cases(1977423805))".into()),
                            dependency_filter_ids: vec![-414847692, -2126733503, 1977423805],
                            resolved: true,
                        },
                        style: ResolvedCellStyle::default(),
                        color_ranges_dependency_id: None,
                        assigned_popup_id: None,
                        display_options: None,
                    },
                ],
                ..Default::default()
            }],
            filters,
            expressions,
            ..Default::default()
        };

        let bundle: CompiledPopupBundle = pd_h2n::compile_h2n_popup(&popup);
        let mut reg = StatRegistry::new();
        reg.merge_from(&bundle.registry);

        let stat_ids = vec![
            "h2n_f_-2126733503",
            "h2n_f_884568070",
            "h2n_f_705663364",
            "h2n_e_598294451",
            "h2n_e_-612956558",
            "h2n_e_-1146440004",
            "h2n_e_-597228700",
            "h2n_e_196079713",
            "h2n_e_-2024498202",
            "h2n_e_1960455081",
        ];

        let qf = QueryFilter::new();
        let res_pool = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &qf, &stat_ids).unwrap();
        let hero_pids: Vec<u64> = [Room::IPoker, Room::PokerStars, Room::GGPoker]
            .into_iter()
            .filter_map(|r| db.resolve_player_id(r, "WalkHero").unwrap())
            .collect();
        assert_eq!(hero_pids.len(), 3, "WalkHero must exist across IPoker, PokerStars, and GGPoker");
        let hero_subj = Subject::Cohort {
            name: Some("WalkHero".into()),
            player_ids: hero_pids,
        };
        let res_hero = StatEngine::compute(&db, &reg, &hero_subj, &qf, &stat_ids).unwrap();

        for (label, res) in [("pool", &res_pool), ("hero", &res_hero)] {
            let f_all = res.get("h2n_f_-2126733503").unwrap();
            let f_56 = res.get("h2n_f_884568070").unwrap();
            let f_79 = res.get("h2n_f_705663364").unwrap();
            assert_eq!(f_all.actions, 6, "{label}: 3-9max must match 6 walks (incl dead-SB 910100129 & BB-ante 9200111999) and reject straddle/sb-allin/negatives");
            assert_eq!(f_56.actions, 3, "{label}: 5-6max must match 3 walks (910094295, 9200111705, 9200111616)");
            assert_eq!(f_79.actions, 3, "{label}: 7-9max must match 3 walks (910100129, 910100126, 9200111999)");

            // Exact BB net sum:
            // 5-6max: 1.25 + 1.25 + 1.0833333333333333 = 3.5833333333333335
            // 7-9max: 0.60 + 1.10 + 0.50 = 2.20
            // 3-9max: 5.783333333333333
            let ev_56 = res.get("h2n_e_-597228700").unwrap().value.expect("5-6max walk EV finite");
            assert!((ev_56 - (3.5833333333333335 / 3.0 * 100.0)).abs() < 1e-4, "{label} ev_56={ev_56}");
            let ev_79 = res.get("h2n_e_-2024498202").unwrap().value.expect("7-9max walk EV finite");
            assert!((ev_79 - (2.20 / 3.0 * 100.0)).abs() < 1e-4, "{label} ev_79={ev_79}");
            let ev_all = res.get("h2n_e_-612956558").unwrap().value.expect("3-9max walk EV finite");
            assert!((ev_all - (5.783333333333333 / 6.0 * 100.0)).abs() < 1e-4, "{label} ev_all={ev_all}");
            let bb_tot = res.get("h2n_e_1960455081").unwrap().value.expect("dependent EV_BB_TOT must be finite, not None");
            assert!(bb_tot.is_finite(), "{label} bb_tot={bb_tot}");
        }

        // Verify drilldown / cell inspection finds the exact 6 walk hands
        let dist = compute_cell_distribution(
            &db,
            &reg,
            &Subject::AllPlayers,
            &qf,
            "h2n_f_-2126733503",
            &CellDistributionRequest::default(),
        )
        .unwrap();
        assert_eq!(dist.stat.actions, 6, "cell distribution must return all 6 walk actions");
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn v5083_unified_ask_memory_cross_silo_migration_and_cloud_sync() {
        use axum::extract::Path as AxumPath;
        use axum::extract::{Query, State};
        use axum::Json;
        use handlers_bulochka::{
            cabinet_scope_key, get_cabinet_hand_state, get_hand_badges, get_hand_bulochka_state,
            get_study_hand_state, get_study_set_detail, list_vychitka_mistakes,
            sync_cloud_asks_best_effort, BadgesRequest, BulochkaDecisionDto, BulochkaEvalPayload,
            CabinetHandQuery, HandBulochkaQuery, ListMistakesQuery, StudySetDetailQuery,
            DEFAULT_BULOCHKA_BASE_URL,
        };
        use pd_model::Room;
        use pd_storage::{
            compute_global_eval_key, BulochkaCabinetMistakeRecord, BulochkaGlobalEvalRecord,
            BulochkaGlobalStudySetHandRecord, BulochkaHandAskRecord, BulochkaStudySetRecord,
            SETTING_BULOCHKA_API_KEY,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = TempDir::new("v5083_unified_asks");
        let db_a_path = tmp.0.join("db_a.pddb");
        let db_b_path = tmp.0.join("db_b.pddb");

        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, tmp.0.join("cfg.sqlite")).unwrap();
        let api_key = "vyk_v5083_unified_ask_test_key_0123456";
        {
            let mut gcfg = state.global_config.lock().unwrap();
            gcfg.set_setting(SETTING_BULOCHKA_API_KEY, api_key).unwrap();
            gcfg.push_recent_db(&db_a_path.display().to_string(), 16)
                .unwrap();
        }

        let ps_hh = "\
PokerStars Hand #8899001122: Tournament #771122, $10+$1 USD Hold'em No Limit - Level I (100/200) - 2026/12/01 12:00:00 UTC
Table '771122 1' 6-max Seat #1 is the button
Seat 1: HeroCross (10000 in chips)
Seat 2: VillainCross (10000 in chips)
HeroCross: posts small blind 100
VillainCross: posts big blind 200
*** HOLE CARDS ***
Dealt to HeroCross [Ah Kh]
HeroCross: raises 300 to 500
VillainCross: calls 300
*** FLOP *** [As 8d 3c]
VillainCross: checks
HeroCross: checks
*** TURN *** [As 8d 3c] [Td]
VillainCross: checks
HeroCross: checks
*** RIVER *** [As 8d 3c Td] [2h]
VillainCross: checks
HeroCross: checks
*** SHOW DOWN ***
VillainCross: shows [Js Qd] (high card Ace)
HeroCross: shows [Ah Kh] (a pair of Aces)
HeroCross collected 1000 from pot
*** SUMMARY ***
Total pot 1000 | Rake 0
Board [As 8d 3c Td 2h]
Seat 1: HeroCross (button) (small blind) showed [Ah Kh] and won (1000)
Seat 2: VillainCross (big blind) showed [Js Qd] and lost";

        // 1. Create DB A and seed an OLD-STYLE per-DB ask row ONLY in DB A (`bulochka_hand_asks`), NOT in `bulochka_cabinet`
        let hand_dedup;
        let eval_payload = BulochkaEvalPayload {
            hand_id: "8899001122".into(),
            hero: Some("HeroCross".into()),
            source: "vychitka".into(),
            model_ver: 0,
            game_format: None,
            stakes: None,
            models_order: Vec::new(),
            remote_room: Some("PokerStars".into()),
            tournament_id: Some("771122".into()),
            tournament_name: Some("Bounty Test".into()),
            tournament_buyin: Some("$11".into()),
            size_lo: vec![33.0],
            size_hi: vec![50.0],
            flag_key: None,
            flag_keys: Vec::new(),
            month: Some("2026-12".into()),
            decisions: vec![BulochkaDecisionDto {
                street: "flop".into(),
                pot_bb: 5.0,
                to_call_bb: 0.0,
                hero_action: "check".into(),
                models_consensus: "bet".into(),
                zone: "<10%".into(),
                hero_dec_index: Some(1),
                hero_action_prob_avg: Some(0.06),
                topic: Some("CBet Flop".into()),
                decision: None,
                tournament_type: None,
                bounty: None,
                agree: None,
                allin_eff: None,
                models: Vec::new(),
            }],
        };
        let eval_json = serde_json::to_string(&eval_payload).unwrap();
        {
            let mut db_a = pd_storage::Database::open_or_create(&db_a_path).unwrap();
            let (canon_a, q_a) = crate::importer::process_hand_chunk(vec![ps_hh.into()], true, 1);
            let recpt_a = db_a.ingest_hands("seed_a", canon_a, q_a).unwrap();
            let uid_a = recpt_a.first_hand_uid.unwrap();
            let stored_a = db_a.get_hand_by_uid(uid_a).unwrap().unwrap();
            hand_dedup = stored_a.hand.dedup_key;
            assert_ne!(hand_dedup, 0);
            let hero_a_pid = db_a
                .resolve_player_id(Room::PokerStars, "HeroCross")
                .unwrap()
                .unwrap();
            db_a.upsert_bulochka_hand_ask(&BulochkaHandAskRecord {
                ask_id: "ask_legacy_dba".into(),
                hand_uid: uid_a,
                hero_player_id: hero_a_pid,
                thread_id: "thr_legacy_1".into(),
                model: "neon".into(),
                effort: "high".into(),
                prompt_text: "Cbet flop size?".into(),
                status: "done".into(),
                answer_md: "Bet 33% range on As 8d 3c.".into(),
                answered_by: "Булочка".into(),
                price_credits: 1,
                error_text: "".into(),
                created_at: 1_796_000_050,
                updated_at: 1_796_000_060,
            })
            .unwrap();
        }

        // 2. Seed Study Set + Study Hand + Cabinet Mistake referencing the same hand (NO asks in cabinet_asks yet!)
        let eval_key = compute_global_eval_key(
            hand_dedup,
            "8899001122",
            "HeroCross",
            "db_a",
            1,
            1,
        );
        let scope_key = cabinet_scope_key(DEFAULT_BULOCHKA_BASE_URL, api_key, None);
        {
            let mut store = state.bulochka_cabinet.lock().unwrap();
            store
                .upsert_global_hand_eval(&BulochkaGlobalEvalRecord {
                    eval_key: eval_key.clone(),
                    dedup_key: hand_dedup,
                    room_hand_id: "8899001122".into(),
                    room: "PokerStars".into(),
                    hero_nick: "HeroCross".into(),
                    position: "SB".into(),
                    hole_cards: "Ah Kh".into(),
                    board_cards: "As 8d 3c Td 2h".into(),
                    timestamp_utc: 1_796_000_000,
                    net_bb: 2.5,
                    source: "evaluate".into(),
                    worst_zone: "<10%".into(),
                    primary_topic: "CBet Flop".into(),
                    primary_street: "flop".into(),
                    hero_dec_index: 1,
                    min_hero_prob: 0.06,
                    reviewed: false,
                    starred: false,
                    payload_json: eval_json.clone(),
                    raw_text: ps_hh.into(),
                    source_db_path: db_a_path.display().to_string(),
                    source_hand_uid: 1,
                    source_hero_pid: 1,
                    updated_at: 1_796_000_010,
                })
                .unwrap();
            store
                .upsert_global_study_set(
                    &BulochkaStudySetRecord {
                        set_id: "set_unified_1".into(),
                        name: "Unified Set".into(),
                        mode: "study_all".into(),
                        subject_label: "HeroCross".into(),
                        hero_player_id: 1,
                        alias_id: None,
                        focus_street: "flop".into(),
                        stat_id: "CBET_FLOP".into(),
                        remote_upload_id: "".into(),
                        status: "done".into(),
                        total_hands: 1,
                        done_hands: 1,
                        cached_hands: 1,
                        failed_hands: 0,
                        charged_hands: 0,
                        error_text: "".into(),
                        created_at: 1_796_000_001,
                        updated_at: 1_796_000_010,
                    },
                    "db_a",
                )
                .unwrap();
            store
                .replace_global_study_set_hands(
                    "set_unified_1",
                    &[BulochkaGlobalStudySetHandRecord {
                        set_id: "set_unified_1".into(),
                        ord: 0,
                        eval_key: eval_key.clone(),
                        hand_uid: 1,
                        hero_player_id: 1,
                        dedup_key: hand_dedup,
                        room_hand_id: "8899001122".into(),
                        room: "PokerStars".into(),
                        hero_nick: "HeroCross".into(),
                        position: "SB".into(),
                        hole_cards: "Ah Kh".into(),
                        board_cards: "As 8d 3c Td 2h".into(),
                        timestamp_utc: 1_796_000_000,
                        net_bb: 2.5,
                        raw_text: ps_hh.into(),
                        status: "done".into(),
                        error_text: "".into(),
                    }],
                )
                .unwrap();
            store
                .upsert_cabinet_mistakes(&[BulochkaCabinetMistakeRecord {
                    scope_key: scope_key.clone(),
                    remote_hand_id: "cab_m_1".into(),
                    room_hand_id: "8899001122".into(),
                    room: "PokerStars".into(),
                    hero_nick: "HeroCross".into(),
                    position: "SB".into(),
                    hole_cards: "Ah Kh".into(),
                    board_cards: "As 8d 3c Td 2h".into(),
                    timestamp_utc: 1_796_000_000,
                    net_bb: 2.5,
                    worst_zone: "<10%".into(),
                    primary_topic: "CBet Flop".into(),
                    primary_street: "flop".into(),
                    hero_dec_index: 1,
                    min_hero_prob: 0.06,
                    reviewed: false,
                    starred: false,
                    payload_json: eval_json,
                    raw_text: ps_hh.into(),
                    dedup_key: hand_dedup,
                    updated_at: 1_796_000_010,
                }])
                .unwrap();
        }

        // 3. Open fresh DB B as active DB (DB B has ZERO local asks or evals!)
        let (_pb, db_b_arc) = state.open_or_create_db(&db_b_path, true, true).unwrap();
        let (canon_b, q_b) = crate::importer::process_hand_chunk(vec![ps_hh.into()], true, 1);
        let uid_b = {
            let mut db_b = db_b_arc.write().unwrap();
            db_b.ingest_hands("seed_b", canon_b, q_b)
                .unwrap()
                .first_hand_uid
                .unwrap()
        };
        let (hero_b_pid, villain_b_pid) = {
            let db_b = db_b_arc.read().unwrap();
            (
                db_b.resolve_player_id(Room::PokerStars, "HeroCross").unwrap().unwrap(),
                db_b.resolve_player_id(Room::PokerStars, "VillainCross").unwrap().unwrap(),
            )
        };

        // 4. Auto-migration exposes DB A's legacy ask in DB B, Study Hand, Cabinet Mistake, & all badge lists!
        let Json(st_b_hero) = get_hand_bulochka_state(
            State(state.clone()),
            AxumPath(uid_b),
            Query(HandBulochkaQuery { target_player_id: Some(hero_b_pid), alias_id: None, expected_db_uuid: None }),
        )
        .await
        .unwrap();
        assert_eq!(
            st_b_hero.asks.iter().map(|a| a.ask_id.as_str()).collect::<Vec<_>>(),
            vec!["ask_legacy_dba"]
        );

        let Json(st_b_villain) = get_hand_bulochka_state(
            State(state.clone()),
            AxumPath(uid_b),
            Query(HandBulochkaQuery { target_player_id: Some(villain_b_pid), alias_id: None, expected_db_uuid: None }),
        )
        .await
        .unwrap();
        assert!(st_b_villain.asks.is_empty(), "Villain must NEVER see HeroCross ask");

        let Json(st_study) = get_study_hand_state(
            State(state.clone()),
            AxumPath(eval_key.clone()),
        )
        .await
        .unwrap();
        assert_eq!(st_study.asks.len(), 1);
        assert_eq!(st_study.asks[0].ask_id, "ask_legacy_dba");

        let Json(st_cab) = get_cabinet_hand_state(
            State(state.clone()),
            AxumPath("cab_m_1".into()),
            Query(CabinetHandQuery { player: None }),
        )
        .await
        .unwrap();
        assert_eq!(st_cab.asks.len(), 1);
        assert_eq!(st_cab.asks[0].ask_id, "ask_legacy_dba");

        let Json(badges_hero) = get_hand_badges(
            State(state.clone()),
            Json(BadgesRequest { hand_uids: vec![uid_b], hero_player_id: Some(hero_b_pid), alias_id: None }),
        )
        .await
        .unwrap();
        assert!(badges_hero.badges.get(&uid_b).is_some_and(|b| b.has_ask));

        let Json(badges_vill) = get_hand_badges(
            State(state.clone()),
            Json(BadgesRequest { hand_uids: vec![uid_b], hero_player_id: Some(villain_b_pid), alias_id: None }),
        )
        .await
        .unwrap();
        assert!(badges_vill.badges.get(&uid_b).is_none_or(|b| !b.has_ask));

        let Json(set_detail) = get_study_set_detail(
            State(state.clone()),
            AxumPath("set_unified_1".into()),
            Query(StudySetDetailQuery::default()),
        )
        .await
        .unwrap();
        assert_eq!(set_detail.items.len(), 1);
        assert!(set_detail.items[0].has_ask);

        let Json(cab_mistakes) = list_vychitka_mistakes(
            State(state.clone()),
            Query(ListMistakesQuery {
                scope: Some("cabinet".into()),
                hero_player_id: None,
                hero_nick: None,
                alias_id: None,
                cohort_id: None,
                player: None,
                zone: Some("all".into()),
                topic: None,
                street: None,
                only_unreviewed: false,
                only_starred: false,
                limit: Some(50),
                offset: Some(0),
            }),
        )
        .await
        .unwrap();
        assert_eq!(cab_mistakes.items.len(), 1);
        assert!(cab_mistakes.items[0].has_ask);

        // 5. Mock Cloud `/api/v1/ask` + `/api/v1/ask/{id}` recovery with reverse-ordered follow-up thread inheritance
        let detail_hits = Arc::new(AtomicUsize::new(0));
        let detail_hits_srv = detail_hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_srv = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let dh = detail_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_head = String::from_utf8_lossy(&buf[..n]);
                    let path = req_head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body = if path.starts_with("/api/v1/ask?") {
                        // Return follow-up FIRST (newer ts) and root hand ask SECOND to verify chronological sorting!
                        serde_json::json!({
                            "questions": [
                                {
                                    "id": "cloud_follow_2",
                                    "thread": "thr_cloud_99",
                                    "asked_at": 1796000200,
                                    "question": "What about turn barrel sizing?",
                                    "answered": true
                                },
                                {
                                    "id": "cloud_root_1",
                                    "thread": "thr_cloud_99",
                                    "asked_at": 1796000100,
                                    "question": "Разбери эту турнирную раздачу: где ключевое решение, кто прав и почему?\n\nPokerStars Hand #8899001122: Tournament #771122, $10+$1 USD Hold'em No Limit - Level I (100/200) - 2026/12/01 12:00:00 UTC\nDealt to HeroCross [Ah Kh]",
                                    "answered": true
                                }
                            ],
                            "more": false
                        })
                        .to_string()
                    } else if path == "/api/v1/ask/cloud_root_1" {
                        dh.fetch_add(1, Ordering::Relaxed);
                        serde_json::json!({
                            "id": "cloud_root_1",
                            "thread": "thr_cloud_99",
                            "status": "done",
                            "answer": "Small cbet works well.",
                            "answered_by": "Неоновая"
                        })
                        .to_string()
                    } else if path == "/api/v1/ask/cloud_follow_2" {
                        dh.fetch_add(1, Ordering::Relaxed);
                        serde_json::json!({
                            "id": "cloud_follow_2",
                            "thread": "thr_cloud_99",
                            "status": "done",
                            "answer": "Use 66% on turn.",
                            "answered_by": "Неоновая"
                        })
                        .to_string()
                    } else {
                        r#"{"questions":[],"more":false}"#.to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mock_base = format!("http://{addr}");
        let synced_1 = sync_cloud_asks_best_effort(&state, &mock_base, api_key).await;
        assert_eq!(synced_1, 2);
        assert_eq!(detail_hits.load(Ordering::Relaxed), 2);

        // Verify all 3 asks appear in chronological order on DB B replayer + Study Hand + Cabinet Mistake!
        let Json(st_after) = get_hand_bulochka_state(
            State(state.clone()),
            AxumPath(uid_b),
            Query(HandBulochkaQuery { target_player_id: Some(hero_b_pid), alias_id: None, expected_db_uuid: None }),
        )
        .await
        .unwrap();
        let ask_ids: Vec<&str> = st_after.asks.iter().map(|a| a.ask_id.as_str()).collect();
        assert_eq!(ask_ids, vec!["ask_legacy_dba", "cloud_root_1", "cloud_follow_2"]);
        assert_eq!(st_after.asks[1].prompt_text, "Разобрать раздачу с Булочкой");
        assert_eq!(st_after.asks[2].prompt_text, "What about turn barrel sizing?");
        assert_eq!(st_after.asks[2].answer_md, "Use 66% on turn.");

        // Second cloud sync skips terminal local asks with zero extra detail fetches!
        let synced_2 = sync_cloud_asks_best_effort(&state, &mock_base, api_key).await;
        assert_eq!(synced_2, 0);
        assert_eq!(detail_hits.load(Ordering::Relaxed), 2);

        mock_srv.abort();
    }

    #[cfg(feature = "cloud")]
    #[tokio::test]
    async fn v5083_open_bulochka_ask_window_route() {
        use crate::state::{DesktopWindowHost, OpenHandWindowRequest};
        use std::sync::Mutex;

        struct MockAskWindowHost {
            opened: Mutex<Vec<OpenHandWindowRequest>>,
        }
        impl DesktopWindowHost for MockAskWindowHost {
            fn open_hand_window(&self, req: OpenHandWindowRequest) -> Result<u64, String> {
                self.opened.lock().unwrap().push(req);
                Ok(99)
            }
            fn set_window_always_on_top(&self, _window_id: u64, _on_top: bool) -> Result<(), String> {
                Ok(())
            }
            fn resize_window(
                &self,
                _window_id: u64,
                _width: u32,
                _height: u32,
                _mode: Option<String>,
                _auto_fit: bool,
            ) -> Result<(), String> {
                Ok(())
            }
            fn get_main_zoom(&self) -> f64 {
                1.0
            }
            fn set_main_zoom(&self, zoom: f64) -> Result<f64, String> {
                Ok(zoom)
            }
        }

        let tmp = TempDir::new("v5083_ask_win_route");
        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, tmp.0.join("cfg.sqlite")).unwrap();
        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Non-native browser fallback for local hand
        let res_local = http_request(
            addr,
            "POST",
            "/api/windows/bulochka-ask",
            Some(&serde_json::json!({
                "src": "local",
                "hand_uid": 12345,
                "target_player_id": 7,
                "focus_dec_index": 2
            })),
        )
        .await;
        assert_eq!(res_local.status, 200);
        let jl = res_local.json();
        assert_eq!(jl["ok"], true);
        assert_eq!(jl["native"], false);
        assert!(jl["window_id"].is_null());
        assert_eq!(jl["width"], 780);
        assert_eq!(jl["height"], 820);
        let ql = jl["query"].as_str().unwrap();
        assert!(ql.contains("popout=bulochka-ask"), "query={ql}");
        assert!(ql.contains("src=local"), "query={ql}");
        assert!(ql.contains("hand_uid=12345"), "query={ql}");
        assert!(ql.contains("target=7"), "query={ql}");
        assert!(ql.contains("focus_dec=2"), "query={ql}");

        // 2. Missing identifier -> 400
        let res_bad = http_request(
            addr,
            "POST",
            "/api/windows/bulochka-ask",
            Some(&serde_json::json!({ "src": "local" })),
        )
        .await;
        assert_eq!(res_bad.status, 400);
        let res_bad_cab = http_request(
            addr,
            "POST",
            "/api/windows/bulochka-ask",
            Some(&serde_json::json!({ "src": "cabinet", "cabinet_hand_id": "  " })),
        )
        .await;
        assert_eq!(res_bad_cab.status, 400);

        // 3. Native desktop host dispatch for cabinet and study sources
        let mock_host = Arc::new(MockAskWindowHost {
            opened: Mutex::new(Vec::new()),
        });
        state.set_window_host(mock_host.clone());

        let res_cab = http_request(
            addr,
            "POST",
            "/api/windows/bulochka-ask",
            Some(&serde_json::json!({
                "cabinet_hand_id": "cab_42/a",
                "title": "Bulochka Ask Test"
            })),
        )
        .await;
        assert_eq!(res_cab.status, 200);
        let jc = res_cab.json();
        assert_eq!(jc["native"], true);
        assert_eq!(jc["window_id"], 99);
        let qc = jc["query"].as_str().unwrap();
        assert!(qc.contains("src=cabinet"), "query={qc}");
        assert!(qc.contains("cab_id=cab_42%2Fa"), "query={qc}");

        let res_study = http_request(
            addr,
            "POST",
            "/api/windows/bulochka-ask",
            Some(&serde_json::json!({
                "src": "study",
                "study_eval_key": "evk:abc+1"
            })),
        )
        .await;
        assert_eq!(res_study.status, 200);
        let js = res_study.json();
        let qs = js["query"].as_str().unwrap();
        assert!(qs.contains("src=study"), "query={qs}");
        assert!(qs.contains("eval_key=evk%3Aabc%2B1"), "query={qs}");

        {
            let opened = mock_host.opened.lock().unwrap();
            assert_eq!(opened.len(), 2);
            assert_eq!(opened[0].mode, "bulochka_ask");
            assert_eq!(opened[0].width, 780);
            assert_eq!(opened[0].height, 820);
            assert_eq!(opened[0].min_width, 480);
            assert_eq!(opened[0].min_height, 420);
            assert_eq!(opened[0].title, "Bulochka Ask Test");
            assert_eq!(opened[1].mode, "bulochka_ask");
        }

        srv_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v50122_rocket_dash_api_databases_count() {
        use pd_model::{ActionKind, Currency, GameFormat, GameType, Room, Street};
        use pd_storage::Database;

        let tmp = TempDir::new("pd_server_v50122_rd");
        let db_path = tmp.0.join("rd.pddb");
        let cfg_path = tmp.0.join("cfg.sqlite");

        {
            let mut db = Database::open_or_create(&db_path).unwrap();
            let bb = 10_000i64;
            let raw = pd_model::RawParsedHand {
                room: Room::WptGlobal,
                room_hand_id: "RD_API_1".into(),
                tournament_id: Some("599060".into()),
                table_name: "WPTG_RD 1".into(),
                game_type: GameType::Nlh,
                format: GameFormat::RocketDash,
                currency: Currency::Chips,
                buyin_cents: 1_100,
                buyin_currency: Currency::Usd,
                bounty_pool_cents: 0,
                buyin_known: true,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                tournament_level: 1,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_797_500_000,
                seats: vec![
                    pd_model::RawSeat {
                        seat_no: 1,
                        player_name: "Hero".into(),
                        starting_stack: 10 * bb,
                        bounty: 50_000,
                        hole_cards: pd_model::HoleCards::default(),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    pd_model::RawSeat {
                        seat_no: 2,
                        player_name: "Villain".into(),
                        starting_stack: 10 * bb,
                        bounty: 50_000,
                        hole_cards: pd_model::HoleCards::default(),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                    pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
                    pd_model::RawEvent::simple(2, Street::Showdown, ActionKind::Collect, bb),
                ],
                boards: Default::default(),
                rake_units: 0,
                jackpot_units: 0,
                splash_dropped_units: 0,
                splash_fee_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: None,
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                raw_text: "PokerStars Hand #1: Tournament #599060, $11 Rocket Dash 10BB Hold'em No Limit".into(),
            };
            let ch = pd_model::canonicalize_and_verify(raw, 1, 1).unwrap();
            db.ingest_hands(r"E:\db\wpt", vec![ch], vec![]).unwrap();
        }

        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: Some(db_path),
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, cfg_path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        state.set_bound_port(addr.port());
        let app = build_router(state);
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let res = http_request(addr, "GET", "/api/databases", None).await;
        assert_eq!(res.status, 200);
        let j = res.json();
        let fmts = j["databases"][0]["game_formats"].as_array().unwrap();
        assert!(
            fmts.iter()
                .any(|x| x["game_format"] == "rocket_dash" && x["count"] == 1),
            "GET /api/databases dropped rocket_dash: {fmts:?}"
        );
        srv_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v50122_buyin_currencies_and_player_graph_stage_mystery_filters() {
        use pd_model::{ActionKind, Currency, GameFormat, GameType, Room, Street};
        use pd_storage::Database;

        let tmp = TempDir::new("pd_server_v50122_cur");
        let db_path = tmp.0.join("cur.pddb");
        let cfg_path = tmp.0.join("cfg.sqlite");

        let mk = |hid: &str,
                  tid: &str,
                  ts: i64,
                  fmt: GameFormat,
                  bi_cents: i32,
                  bi_cur: Currency,
                  stack_bb: i64,
                  raw_text: &str| {
            let bb = 10_000i64;
            pd_model::RawParsedHand {
                room: Room::WptGlobal,
                room_hand_id: hid.into(),
                tournament_id: Some(tid.into()),
                table_name: "WPTG_T 1".into(),
                game_type: GameType::Nlh,
                format: fmt,
                currency: Currency::Chips,
                buyin_cents: bi_cents,
                buyin_currency: bi_cur,
                bounty_pool_cents: 0,
                buyin_known: true,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                tournament_level: 1,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: ts,
                seats: vec![
                    pd_model::RawSeat {
                        seat_no: 1,
                        player_name: "MixHero".into(),
                        starting_stack: stack_bb * bb,
                        bounty: 0,
                        hole_cards: pd_model::HoleCards::default(),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    pd_model::RawSeat {
                        seat_no: 2,
                        player_name: "Villain".into(),
                        starting_stack: stack_bb * bb,
                        bounty: 0,
                        hole_cards: pd_model::HoleCards::default(),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                    pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
                    pd_model::RawEvent::simple(2, Street::Showdown, ActionKind::Collect, bb),
                ],
                boards: Default::default(),
                rake_units: 0,
                jackpot_units: 0,
                splash_dropped_units: 0,
                splash_fee_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: None,
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                raw_text: raw_text.into(),
            }
        };

        {
            let mut db = Database::open_or_create(&db_path).unwrap();
            let h1 = pd_model::canonicalize_and_verify(
                mk(
                    "C1",
                    "7001",
                    1_797_500_000,
                    GameFormat::MysteryBounty,
                    18_800,
                    Currency::Cny,
                    100,
                    "PokerStars Hand #1: Tournament #7001, ¥188 MYSTER¥ Millions Hold'em No Limit",
                ),
                1,
                1,
            )
            .unwrap();
            let h2 = pd_model::canonicalize_and_verify(
                mk(
                    "C2",
                    "7001",
                    1_797_500_100,
                    GameFormat::MysteryBounty,
                    18_800,
                    Currency::Cny,
                    300,
                    "PokerStars Hand #2: Tournament #7001, ¥188 MYSTER¥ Millions Hold'em No Limit\nVillain wins the ¥100.00 bounty for eliminating MixHero",
                ),
                2,
                1,
            )
            .unwrap();
            let h3 = pd_model::canonicalize_and_verify(
                mk(
                    "U1",
                    "7002",
                    1_797_500_200,
                    GameFormat::Mtt,
                    2_200,
                    Currency::Usd,
                    100,
                    "PokerStars Hand #3: Tournament #7002, $22 MTT Hold'em No Limit",
                ),
                3,
                1,
            )
            .unwrap();
            db.ingest_hands(r"E:\db\wpt", vec![h1, h2, h3], vec![]).unwrap();
        }

        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: Some(db_path),
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, cfg_path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        state.set_bound_port(addr.port());
        let app = build_router(state);
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let p_res = http_request(addr, "GET", "/api/players?q=MixHero", None).await;
        assert_eq!(p_res.status, 200);
        let pid = p_res.json()["players"][0]["player_id"].as_u64().unwrap();

        let post_graph = |filter: serde_json::Value| {
            let body = serde_json::json!({
                "subject": { "kind": "player", "player_id": pid },
                "filter": filter,
            });
            async move { http_request(addr, "POST", "/api/players/graph", Some(&body)).await }
        };

        let g_cny = post_graph(serde_json::json!({ "buyin_currencies": ["cny"] })).await;
        assert_eq!(g_cny.status, 200);
        assert_eq!(g_cny.json()["total_hands"], 2);

        let g_usd = post_graph(serde_json::json!({ "buyin_currencies": ["USD"] })).await;
        assert_eq!(g_usd.status, 200);
        assert_eq!(g_usd.json()["total_hands"], 1);

        let g_pre = post_graph(serde_json::json!({ "mystery_bounty_phase": "pre_bounty" })).await;
        assert_eq!(g_pre.status, 200);
        assert_eq!(g_pre.json()["total_hands"], 1);

        let g_act = post_graph(serde_json::json!({ "mystery_bounty_phase": "active" })).await;
        assert_eq!(g_act.status, 200);
        assert_eq!(g_act.json()["total_hands"], 1);

        let g_stage = post_graph(serde_json::json!({ "min_stage_x": 2.0 })).await;
        assert_eq!(g_stage.status, 200);
        assert_eq!(g_stage.json()["total_hands"], 1);

        let e_body = serde_json::json!({
            "subject": { "kind": "player", "player_id": pid },
            "stat_id": "VPIP",
            "filter": { "buyin_currencies": ["cny"] },
            "limit": 1,
            "offset": 0,
        });
        let e_cny = http_request(addr, "POST", "/api/stats/inspect", Some(&e_body)).await;
        assert_eq!(e_cny.status, 200);
        assert_eq!(e_cny.json()["stat"]["opps"], 2);

        srv_handle.abort();
    }

    #[cfg(not(feature = "cloud"))]
    #[tokio::test]
    async fn v5125_offline_edition_health_and_cloud_routes_404() {
        let tmp = TempDir::new("v5125_offline_routes");
        let (addr, srv_handle) = spawn_test_server(None, tmp.0.join("config.sqlite")).await;

        let h = http_request(addr, "GET", "/api/health", None).await;
        assert_eq!(h.status, 200);
        assert_eq!(h.json()["offline_edition"], true);
        let h_low = h.headers.to_ascii_lowercase();
        assert!(
            h_low.contains("content-security-policy:")
                && h_low.contains("default-src 'self'")
                && h_low.contains("connect-src 'self'"),
            "offline build must emit strict CSP header: {h_low}"
        );

        for (method, path, expected_status) in [
            ("GET", "/api/bulochka/status", 404),
            ("GET", "/api/updates/status", 404),
            // `/popups/catalog` is absent so Axum falls through to `/popups/{id}` (`Path<i64>` -> 400).
            ("GET", "/api/popups/catalog", 400),
            ("GET", "/api/popups/catalog/test-uid", 404),
            ("POST", "/api/windows/bulochka-ask", 404),
        ] {
            let body = if method == "POST" {
                Some(serde_json::json!({}))
            } else {
                None
            };
            let res = http_request(addr, method, path, body.as_ref()).await;
            assert_eq!(
                res.status, expected_status,
                "{method} {path} returned unexpected status in offline build"
            );
        }

        let exp = http_request(
            addr,
            "POST",
            "/api/hands/export/preview",
            Some(&serde_json::json!({ "source_mode": "cabinet" })),
        )
        .await;
        assert_eq!(exp.status, 400);
        assert!(
            !tmp.0.join("bulochka_cabinet.sqlite").exists(),
            "offline build must not create bulochka_cabinet.sqlite"
        );

        let off_cfg = state::default_offline_config_path().to_string_lossy().to_ascii_lowercase();
        assert!(
            off_cfg.contains("bulochka-h5 offline") || off_cfg.contains("bulochka-h5-offline") || off_cfg.contains("bulochkah5offline"),
            "offline default config path must be isolated: {off_cfg}"
        );
        assert!(
            !off_cfg.contains("hand2note"),
            "offline default config path must not point at Hand2Note 5: {off_cfg}"
        );

        srv_handle.abort();
    }
}
