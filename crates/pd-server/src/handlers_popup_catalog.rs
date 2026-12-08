use crate::error::{ApiError, ApiResult};
use crate::handlers_bulochka::{read_local_config, sha256_hex, url_encode_query_param};
use crate::handlers_db::{
    apply_portable_pack, build_portable_pack, ExportConfigRequest, ImportConfigRequest,
    PortableConfigPack,
};
use crate::state::AppState;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::Json;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub const SETTING_POPUP_CATALOG_INSTALLED: &str = "popup_catalog_installed_v1";

const MAX_CATALOG_UNCOMPRESSED_BYTES: usize = 12 * 1024 * 1024;
const MAX_CATALOG_WIRE_BYTES: usize = 3_800_000;
const MAX_CATALOG_DOWNLOAD_BYTES: usize = 14 * 1024 * 1024;
const MAX_CATALOG_PAGES: usize = 300;
const MAX_CATALOG_CUSTOM_STATS: usize = 2_000;

fn download_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(concat!("Bulochka-h5/", env!("H2N5_APP_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(12))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

fn validate_popup_uid(raw: &str) -> ApiResult<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 80 {
        return Err(ApiError::bad_request("invalid popup_uid"));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(ApiError::bad_request("invalid popup_uid characters"));
    }
    Ok(trimmed)
}

fn validate_game_format_write(raw: &str) -> ApiResult<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "cash" => Ok("cash"),
        "mtt" => Ok("mtt"),
        "plo" => Ok("plo"),
        "spin" => Ok("spin"),
        "other" => Ok("other"),
        _ => Err(ApiError::bad_request(
            "game_format must be one of: cash, mtt, plo, spin, other",
        )),
    }
}

fn validate_table_size_write(raw: &str) -> ApiResult<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hu" => Ok("hu"),
        "6max" => Ok("6max"),
        "8max" => Ok("8max"),
        "9max" => Ok("9max"),
        "other" => Ok("other"),
        _ => Err(ApiError::bad_request(
            "table_size must be one of: hu, 6max, 8max, 9max, other",
        )),
    }
}

fn validate_title(raw: &str) -> ApiResult<String> {
    let clean = crate::dto::strip_nul(raw).trim().to_string();
    let count = clean.chars().count();
    if !(3..=100).contains(&count) {
        return Err(ApiError::bad_request(
            "Название должно быть от 3 до 100 символов / Title must be 3 to 100 characters",
        ));
    }
    Ok(clean)
}

fn validate_description(raw: &str) -> ApiResult<String> {
    let clean = crate::dto::strip_nul(raw).trim().to_string();
    if clean.chars().count() > 1000 {
        return Err(ApiError::bad_request(
            "Описание не должно превышать 1000 символов / Description cannot exceed 1000 characters",
        ));
    }
    Ok(clean)
}

fn validate_author_name(raw: &str) -> ApiResult<String> {
    let clean = crate::dto::strip_nul(raw).trim().to_string();
    let count = clean.chars().count();
    if !(2..=40).contains(&count) {
        return Err(ApiError::bad_request(
            "Публичное имя автора должно быть от 2 до 40 символов / Author name must be 2 to 40 characters",
        ));
    }
    Ok(clean)
}

fn normalize_tags(raw: Vec<String>) -> ApiResult<Vec<String>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for t in raw {
        let clean = crate::dto::strip_nul(&t).trim().to_ascii_lowercase();
        if clean.is_empty() {
            continue;
        }
        if clean.chars().count() > 24 {
            return Err(ApiError::bad_request(
                "Каждый тег должен быть не длиннее 24 символов / Each tag must be at most 24 characters",
            ));
        }
        if seen.insert(clean.clone()) {
            out.push(clean);
            if out.len() > 8 {
                return Err(ApiError::bad_request(
                    "Максимум 8 тегов / Maximum 8 tags allowed",
                ));
            }
        }
    }
    Ok(out)
}

fn forward_upstream_error(status: reqwest::StatusCode, body_text: &str) -> ApiError {
    let code_u16 = status.as_u16();
    let extracted = serde_json::from_str::<serde_json::Value>(body_text)
        .ok()
        .and_then(|v| {
            v.get("message")
                .and_then(|x| x.as_str())
                .map(str::to_string)
                .or_else(|| {
                    v.get("error").and_then(|e| {
                        e.as_str()
                            .map(str::to_string)
                            .or_else(|| e.get("message").and_then(|m| m.as_str()).map(str::to_string))
                    })
                })
        });
    let msg = extracted
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            let trimmed = body_text.trim();
            if trimmed.is_empty() {
                format!("Ошибка каталога bulochka.gg (HTTP {code_u16})")
            } else {
                let snippet: String = trimmed.chars().take(300).collect();
                format!("Ошибка каталога bulochka.gg (HTTP {code_u16}): {snippet}")
            }
        });

    match code_u16 {
        400 => ApiError::with_status(StatusCode::BAD_REQUEST, "BAD_REQUEST", msg),
        401 => ApiError::with_status(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", msg),
        403 => ApiError::with_status(StatusCode::FORBIDDEN, "FORBIDDEN", msg),
        404 => ApiError::with_status(StatusCode::NOT_FOUND, "NOT_FOUND", msg),
        409 => ApiError::with_status(StatusCode::CONFLICT, "CONFLICT", msg),
        413 => ApiError::with_status(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE", msg),
        429 => ApiError::with_status(StatusCode::TOO_MANY_REQUESTS, "RATE_LIMITED", msg),
        500..=599 => ApiError::with_status(StatusCode::BAD_GATEWAY, "UPSTREAM_ERROR", msg),
        _ => ApiError::with_status(
            StatusCode::from_u16(code_u16).unwrap_or(StatusCode::BAD_GATEWAY),
            "UPSTREAM_ERROR",
            msg,
        ),
    }
}

fn require_api_key(api_key: Option<String>) -> ApiResult<String> {
    api_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::with_status(
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
                "Для этого действия подключите бесплатный аккаунт bulochka.gg в Настройках",
            )
        })
}

fn load_and_prune_installed_map(
    cfg: &mut pd_storage::GlobalConfigStore,
) -> ApiResult<HashMap<String, i64>> {
    let raw_opt = cfg.get_setting(SETTING_POPUP_CATALOG_INSTALLED)?;
    let mut map: HashMap<String, i64> = raw_opt
        .as_deref()
        .and_then(|s| serde_json::from_str::<HashMap<String, i64>>(s).ok())
        .unwrap_or_default();
    if map.is_empty() {
        return Ok(map);
    }
    let live_ids: HashSet<i64> = cfg
        .list_popup_summaries()?
        .into_iter()
        .map(|p| p.popup_id)
        .collect();
    let before = map.len();
    map.retain(|_, pid| live_ids.contains(pid));
    if map.len() != before {
        let raw = serde_json::to_string(&map)?;
        cfg.set_setting(SETTING_POPUP_CATALOG_INSTALLED, &raw)?;
    }
    Ok(map)
}

fn update_installed_map(
    state: &AppState,
    popup_uid: &str,
    local_popup_id: Option<i64>,
) -> ApiResult<()> {
    let mut cfg = state
        .global_config
        .lock()
        .map_err(|_| ApiError::internal("global config lock poisoned"))?;
    let mut map = load_and_prune_installed_map(&mut cfg)?;
    match local_popup_id {
        Some(pid) => {
            map.insert(popup_uid.to_string(), pid);
        }
        None => {
            map.remove(popup_uid);
        }
    }
    let raw = serde_json::to_string(&map)?;
    cfg.set_setting(SETTING_POPUP_CATALOG_INSTALLED, &raw)?;
    Ok(())
}

fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xC0) == 64)
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || o[0] >= 240
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_forbidden_ip(IpAddr::V4(mapped));
            }
            if let Some(compat) = v6.to_ipv4() {
                return is_forbidden_ip(IpAddr::V4(compat));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

fn is_loopback_base_url(base_url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(base_url) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    parsed.host_str().is_some_and(|h| {
        h.eq_ignore_ascii_case("127.0.0.1") || h.eq_ignore_ascii_case("localhost")
    })
}

fn validate_download_url(raw_url: &str, configured_base_url: &str) -> ApiResult<reqwest::Url> {
    let parsed = reqwest::Url::parse(raw_url.trim()).map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("invalid download_url from upstream: {e}"),
        )
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            "download_url cannot contain embedded credentials",
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err(ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            "download_url missing host",
        ));
    };

    let allow_local_http = cfg!(any(test, debug_assertions))
        && is_loopback_base_url(configured_base_url)
        && parsed.scheme() == "http"
        && (host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost"))
        && parsed.port().is_some();

    if allow_local_http {
        return Ok(parsed);
    }

    if parsed.scheme() != "https" {
        return Err(ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            "download_url must use https",
        ));
    }

    let host_trimmed = host.trim_end_matches('.');
    if host_trimmed.eq_ignore_ascii_case("localhost")
        || host_trimmed.to_ascii_lowercase().ends_with(".localhost")
    {
        return Err(ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            "download_url cannot point to localhost",
        ));
    }
    if let Ok(ip) = host_trimmed.trim_matches(['[', ']']).parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err(ApiError::with_status(
                StatusCode::BAD_GATEWAY,
                "UPSTREAM_ERROR",
                "download_url cannot point to private/loopback IP",
            ));
        }
    }

    Ok(parsed)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CatalogPopupItemDto {
    pub popup_uid: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub game_format: String,
    pub table_size: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub author_name: String,
    pub version: u64,
    pub pages_count: u64,
    pub stats_count: u64,
    pub custom_stats_count: u64,
    #[serde(default)]
    pub page_titles: Vec<String>,
    pub installs_count: u64,
    pub likes_count: u64,
    #[serde(default)]
    pub liked_by_me: bool,
    #[serde(default)]
    pub is_mine: bool,
    pub pack_size_bytes: u64,
    #[serde(default)]
    pub pack_sha256: String,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
}

#[derive(Deserialize)]
struct UpstreamCatalogListResponse {
    #[serde(default)]
    total: u64,
    #[serde(default)]
    returned: u64,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    next_cursor: Option<String>,
    #[serde(default)]
    items: Vec<CatalogPopupItemDto>,
}

#[derive(Serialize)]
pub struct PopupCatalogListResponseDto {
    pub ok: bool,
    pub total: u64,
    pub returned: u64,
    pub has_more: bool,
    pub next_cursor: Option<String>,
    pub items: Vec<CatalogPopupItemDto>,
    pub connected: bool,
    pub installed_local_ids: HashMap<String, i64>,
}

#[derive(Deserialize)]
pub struct ListCatalogQuery {
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub game_format: Option<String>,
    #[serde(default)]
    pub table_size: Option<String>,
    #[serde(default)]
    pub sort: Option<String>,
    #[serde(default)]
    pub mine: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

pub async fn list_catalog_popups(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListCatalogQuery>,
) -> ApiResult<Json<PopupCatalogListResponseDto>> {
    let local = read_local_config(&state)?;
    let mine_requested = query
        .mine
        .as_deref()
        .map(str::trim)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if mine_requested {
        require_api_key(local.api_key.clone())?;
    }

    let mut params = Vec::<String>::new();
    if let Some(q) = query.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let q_capped: String = q.chars().take(100).collect();
        params.push(format!("q={}", url_encode_query_param(&q_capped)));
    }
    if let Some(gf) = query
        .game_format
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        params.push(format!("game_format={}", url_encode_query_param(&gf)));
    }
    if let Some(ts) = query
        .table_size
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        params.push(format!("table_size={}", url_encode_query_param(&ts)));
    }
    if let Some(sort) = query
        .sort
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        params.push(format!("sort={}", url_encode_query_param(&sort)));
    }
    if mine_requested {
        params.push("mine=1".to_string());
    }
    if let Some(cursor) = query
        .cursor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        params.push(format!("cursor={}", url_encode_query_param(cursor)));
    }
    if let Some(limit) = query.limit {
        params.push(format!("limit={}", limit.clamp(1, 50)));
    }

    let url = if params.is_empty() {
        format!("{}/api/v1/popups/catalog", local.base_url)
    } else {
        format!("{}/api/v1/popups/catalog?{}", local.base_url, params.join("&"))
    };

    let mut req_builder = state
        .bulochka_http
        .get(&url)
        .header("Accept", "application/json");
    if let Some(ref key) = local.api_key {
        req_builder = req_builder.header("Authorization", format!("Bearer {key}"));
    }

    let resp = req_builder.send().await.map_err(|e| {
        ApiError::with_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "UPSTREAM_UNAVAILABLE",
            format!("bulochka.gg недоступен: {e}"),
        )
    })?;
    let status = resp.status();
    let body_text = resp.text().await.map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("ошибка чтения ответа каталога: {e}"),
        )
    })?;
    if !status.is_success() {
        return Err(forward_upstream_error(status, &body_text));
    }

    let upstream: UpstreamCatalogListResponse = serde_json::from_str(&body_text).map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("некорректный JSON ответа каталога: {e}"),
        )
    })?;

    let installed_local_ids = {
        let mut cfg = state
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        load_and_prune_installed_map(&mut cfg)?
    };

    Ok(Json(PopupCatalogListResponseDto {
        ok: true,
        total: upstream.total,
        returned: upstream.returned,
        has_more: upstream.has_more,
        next_cursor: upstream.next_cursor,
        items: upstream.items,
        connected: local.api_key.is_some(),
        installed_local_ids,
    }))
}

#[derive(Deserialize)]
struct UpstreamCatalogItemEnvelope {
    item: CatalogPopupItemDto,
}

#[derive(Serialize)]
pub struct PopupCatalogItemResponseDto {
    pub ok: bool,
    pub item: CatalogPopupItemDto,
    pub connected: bool,
    pub installed_local_id: Option<i64>,
}

pub async fn get_catalog_popup(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_uid): AxumPath<String>,
) -> ApiResult<Json<PopupCatalogItemResponseDto>> {
    let popup_uid = validate_popup_uid(&popup_uid)?.to_string();
    let local = read_local_config(&state)?;
    let url = format!("{}/api/v1/popups/catalog/{popup_uid}", local.base_url);

    let mut req_builder = state
        .bulochka_http
        .get(&url)
        .header("Accept", "application/json");
    if let Some(ref key) = local.api_key {
        req_builder = req_builder.header("Authorization", format!("Bearer {key}"));
    }

    let resp = req_builder.send().await.map_err(|e| {
        ApiError::with_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "UPSTREAM_UNAVAILABLE",
            format!("bulochka.gg недоступен: {e}"),
        )
    })?;
    let status = resp.status();
    let body_text = resp.text().await.map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("ошибка чтения карточки каталога: {e}"),
        )
    })?;
    if !status.is_success() {
        return Err(forward_upstream_error(status, &body_text));
    }

    let upstream: UpstreamCatalogItemEnvelope = serde_json::from_str(&body_text).map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("некорректный JSON карточки каталога: {e}"),
        )
    })?;

    let installed_local_id = {
        let mut cfg = state
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        load_and_prune_installed_map(&mut cfg)?
            .get(&popup_uid)
            .copied()
    };

    Ok(Json(PopupCatalogItemResponseDto {
        ok: true,
        item: upstream.item,
        connected: local.api_key.is_some(),
        installed_local_id,
    }))
}

#[derive(Deserialize)]
pub struct PublishCatalogPopupRequest {
    pub popup_id: i64,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub game_format: String,
    pub table_size: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub author_name: String,
}

#[derive(Deserialize)]
pub struct UpdateCatalogPopupRequest {
    #[serde(default)]
    pub popup_id: Option<i64>,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub game_format: String,
    pub table_size: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub author_name: String,
}

#[derive(Serialize)]
struct UpstreamWriteCatalogBody {
    title: String,
    description: String,
    game_format: &'static str,
    table_size: &'static str,
    tags: Vec<String>,
    author_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pack: Option<PortableConfigPack>,
}

fn build_catalog_single_popup_pack(
    state: &AppState,
    popup_id: i64,
    title: &str,
) -> ApiResult<PortableConfigPack> {
    let mut pack = build_portable_pack(
        state,
        &ExportConfigRequest {
            popup_ids: Some(vec![popup_id]),
            include_all_popups: false,
            include_custom_stats: false,
            auto_include_popup_custom_stats: true,
            include_sizing_buckets: false,
            include_research_presets: false,
            preset_ids: None,
            include_aliases: false,
            alias_ids: None,
            pack_name: Some(title.to_string()),
            output_path: None,
        },
    )?;

    if pack.popups.is_empty() {
        return Err(ApiError::not_found(format!(
            "Попап id={popup_id} не найден / Popup id={popup_id} not found"
        )));
    }
    if pack.popups.len() != 1 {
        return Err(ApiError::bad_request("Каталог принимает ровно один попап"));
    }
    if pack.popups[0].layout.was_encrypted {
        return Err(ApiError::bad_request(
            "Зашифрованные коммерческие попапы H2N3 нельзя публиковать в публичный каталог / Encrypted H2N3 commercial popups cannot be published to the public catalog",
        ));
    }
    if pack.popups[0].layout.pages.len() > MAX_CATALOG_PAGES {
        return Err(ApiError::bad_request(format!(
            "Максимум {MAX_CATALOG_PAGES} вкладок в одном попапе каталога"
        )));
    }
    if pack.custom_stats.len() > MAX_CATALOG_CUSTOM_STATS {
        return Err(ApiError::bad_request(format!(
            "Максимум {MAX_CATALOG_CUSTOM_STATS} кастомных статов в одном попапе каталога"
        )));
    }

    pack.aliases.clear();
    pack.research_presets.clear();
    pack.sizing_buckets = None;

    let src_trimmed = pack.popups[0].source.trim().to_string();
    if src_trimmed.is_empty() || src_trimmed.contains('/') || src_trimmed.contains('\\') {
        pack.popups[0].source = "native".to_string();
    } else {
        pack.popups[0].source = src_trimmed;
    }

    Ok(pack)
}

async fn send_catalog_write_request(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    api_key: &str,
    body: &UpstreamWriteCatalogBody,
) -> ApiResult<CatalogPopupItemDto> {
    let raw_json = serde_json::to_vec(body)?;
    if raw_json.len() > MAX_CATALOG_UNCOMPRESSED_BYTES {
        return Err(ApiError::with_status(
            StatusCode::PAYLOAD_TOO_LARGE,
            "PAYLOAD_TOO_LARGE",
            format!(
                "Попап слишком большой для каталога ({:.1} МБ > 12 МБ)",
                raw_json.len() as f64 / (1024.0 * 1024.0)
            ),
        ));
    }

    let use_gzip = body.pack.is_some() || raw_json.len() > 4096;
    let wire_bytes = if use_gzip {
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&raw_json)
            .map_err(|e| ApiError::internal(format!("gzip compress failed: {e}")))?;
        let compressed = gz
            .finish()
            .map_err(|e| ApiError::internal(format!("gzip finish failed: {e}")))?;
        if compressed.len() > MAX_CATALOG_WIRE_BYTES {
            return Err(ApiError::with_status(
                StatusCode::PAYLOAD_TOO_LARGE,
                "PAYLOAD_TOO_LARGE",
                format!(
                    "Сжатый попап превышает лимит загрузки ({:.2} МБ > 3.62 МиБ)",
                    compressed.len() as f64 / (1024.0 * 1024.0)
                ),
            ));
        }
        compressed
    } else {
        raw_json
    };

    let mut req_builder = client
        .request(method, url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Accept", "application/json")
        .header("Content-Type", "application/json");
    if use_gzip {
        req_builder = req_builder.header("Content-Encoding", "gzip");
    }

    let resp = req_builder.body(wire_bytes).send().await.map_err(|e| {
        ApiError::with_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "UPSTREAM_UNAVAILABLE",
            format!("bulochka.gg недоступен: {e}"),
        )
    })?;
    let status = resp.status();
    let resp_text = resp.text().await.map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("ошибка чтения ответа каталога: {e}"),
        )
    })?;
    if !status.is_success() {
        return Err(forward_upstream_error(status, &resp_text));
    }
    let env: UpstreamCatalogItemEnvelope = serde_json::from_str(&resp_text).map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("некорректный ответ публикации каталога: {e}"),
        )
    })?;
    Ok(env.item)
}

pub async fn publish_catalog_popup(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PublishCatalogPopupRequest>,
) -> ApiResult<Json<PopupCatalogItemResponseDto>> {
    let local = read_local_config(&state)?;
    let api_key = require_api_key(local.api_key)?;

    let title = validate_title(&req.title)?;
    let description = validate_description(&req.description)?;
    let game_format = validate_game_format_write(&req.game_format)?;
    let table_size = validate_table_size_write(&req.table_size)?;
    let tags = normalize_tags(req.tags)?;
    let author_name = validate_author_name(&req.author_name)?;

    let state_cl = state.clone();
    let title_cl = title.clone();
    let popup_id = req.popup_id;
    let pack = tokio::task::spawn_blocking(move || {
        build_catalog_single_popup_pack(&state_cl, popup_id, &title_cl)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let body = UpstreamWriteCatalogBody {
        title,
        description,
        game_format,
        table_size,
        tags,
        author_name,
        pack: Some(pack),
    };
    let url = format!("{}/api/v1/popups/catalog", local.base_url);
    let item = send_catalog_write_request(
        &state.bulochka_http,
        reqwest::Method::POST,
        &url,
        &api_key,
        &body,
    )
    .await?;

    let _ = update_installed_map(&state, &item.popup_uid, Some(popup_id));

    Ok(Json(PopupCatalogItemResponseDto {
        ok: true,
        item,
        connected: true,
        installed_local_id: Some(popup_id),
    }))
}

pub async fn update_catalog_popup(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_uid): AxumPath<String>,
    Json(req): Json<UpdateCatalogPopupRequest>,
) -> ApiResult<Json<PopupCatalogItemResponseDto>> {
    let popup_uid = validate_popup_uid(&popup_uid)?.to_string();
    let local = read_local_config(&state)?;
    let api_key = require_api_key(local.api_key)?;

    let title = validate_title(&req.title)?;
    let description = validate_description(&req.description)?;
    let game_format = validate_game_format_write(&req.game_format)?;
    let table_size = validate_table_size_write(&req.table_size)?;
    let tags = normalize_tags(req.tags)?;
    let author_name = validate_author_name(&req.author_name)?;

    let pack = if let Some(pid) = req.popup_id {
        let state_cl = state.clone();
        let title_cl = title.clone();
        let built = tokio::task::spawn_blocking(move || {
            build_catalog_single_popup_pack(&state_cl, pid, &title_cl)
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
        Some(built)
    } else {
        None
    };

    let body = UpstreamWriteCatalogBody {
        title,
        description,
        game_format,
        table_size,
        tags,
        author_name,
        pack,
    };
    let url = format!("{}/api/v1/popups/catalog/{popup_uid}", local.base_url);
    let item = send_catalog_write_request(
        &state.bulochka_http,
        reqwest::Method::PUT,
        &url,
        &api_key,
        &body,
    )
    .await?;

    let installed_local_id = {
        let mut cfg = state
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        load_and_prune_installed_map(&mut cfg)?
            .get(&popup_uid)
            .copied()
    };

    Ok(Json(PopupCatalogItemResponseDto {
        ok: true,
        item,
        connected: true,
        installed_local_id,
    }))
}

#[derive(Serialize)]
pub struct DeleteCatalogPopupResponseDto {
    pub ok: bool,
    pub popup_uid: String,
    pub deleted: bool,
}

pub async fn delete_catalog_popup(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_uid): AxumPath<String>,
) -> ApiResult<Json<DeleteCatalogPopupResponseDto>> {
    let popup_uid = validate_popup_uid(&popup_uid)?.to_string();
    let local = read_local_config(&state)?;
    let api_key = require_api_key(local.api_key)?;

    let url = format!("{}/api/v1/popups/catalog/{popup_uid}", local.base_url);
    let resp = state
        .bulochka_http
        .delete(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| {
            ApiError::with_status(
                StatusCode::SERVICE_UNAVAILABLE,
                "UPSTREAM_UNAVAILABLE",
                format!("bulochka.gg недоступен: {e}"),
            )
        })?;
    let status = resp.status();
    let body_text = resp.text().await.map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("ошибка чтения ответа удаления: {e}"),
        )
    })?;
    if !status.is_success() {
        return Err(forward_upstream_error(status, &body_text));
    }

    let _ = update_installed_map(&state, &popup_uid, None);

    Ok(Json(DeleteCatalogPopupResponseDto {
        ok: true,
        popup_uid,
        deleted: true,
    }))
}

#[derive(Deserialize, Serialize)]
pub struct LikeCatalogPopupRequest {
    pub liked: bool,
}

#[derive(Deserialize, Serialize)]
pub struct LikeCatalogPopupResponseDto {
    pub ok: bool,
    pub popup_uid: String,
    pub liked: bool,
    pub likes_count: u64,
}

pub async fn like_catalog_popup(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_uid): AxumPath<String>,
    Json(req): Json<LikeCatalogPopupRequest>,
) -> ApiResult<Json<LikeCatalogPopupResponseDto>> {
    let popup_uid = validate_popup_uid(&popup_uid)?.to_string();
    let local = read_local_config(&state)?;
    let api_key = require_api_key(local.api_key)?;

    let url = format!("{}/api/v1/popups/catalog/{popup_uid}/like", local.base_url);
    let resp = state
        .bulochka_http
        .post(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Accept", "application/json")
        .json(&req)
        .send()
        .await
        .map_err(|e| {
            ApiError::with_status(
                StatusCode::SERVICE_UNAVAILABLE,
                "UPSTREAM_UNAVAILABLE",
                format!("bulochka.gg недоступен: {e}"),
            )
        })?;
    let status = resp.status();
    let body_text = resp.text().await.map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("ошибка чтения ответа лайка: {e}"),
        )
    })?;
    if !status.is_success() {
        return Err(forward_upstream_error(status, &body_text));
    }

    let parsed: LikeCatalogPopupResponseDto = serde_json::from_str(&body_text).map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("некорректный ответ лайка: {e}"),
        )
    })?;
    Ok(Json(parsed))
}

#[derive(Deserialize)]
struct UpstreamDownloadUrlResponse {
    #[serde(default)]
    version: u64,
    #[serde(default)]
    installs_count: u64,
    pack_sha256: String,
    download_url: String,
}

#[derive(Serialize)]
pub struct InstallCatalogPopupResponseDto {
    pub ok: bool,
    pub popup_uid: String,
    pub popup_id: i64,
    pub popup_name: String,
    pub updated_existing: bool,
    pub custom_stats_imported: usize,
    pub version: u64,
    pub installs_count: u64,
}

pub async fn install_catalog_popup(
    State(state): State<Arc<AppState>>,
    AxumPath(popup_uid): AxumPath<String>,
) -> ApiResult<Json<InstallCatalogPopupResponseDto>> {
    let popup_uid = validate_popup_uid(&popup_uid)?.to_string();
    let local = read_local_config(&state)?;

    let dl_meta_url = format!(
        "{}/api/v1/popups/catalog/{popup_uid}/download?format=url",
        local.base_url
    );
    let mut meta_req = state
        .bulochka_http
        .get(&dl_meta_url)
        .header("Accept", "application/json")
        .header("X-H2N5-Client-Id", &local.install_id);
    if let Some(ref key) = local.api_key {
        meta_req = meta_req.header("Authorization", format!("Bearer {key}"));
    }

    let meta_resp = meta_req.send().await.map_err(|e| {
        ApiError::with_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "UPSTREAM_UNAVAILABLE",
            format!("bulochka.gg недоступен: {e}"),
        )
    })?;
    let meta_status = meta_resp.status();
    let meta_text = meta_resp.text().await.map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("ошибка чтения ссылки скачивания: {e}"),
        )
    })?;
    if !meta_status.is_success() {
        return Err(forward_upstream_error(meta_status, &meta_text));
    }

    let dl_meta: UpstreamDownloadUrlResponse = serde_json::from_str(&meta_text).map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("некорректный JSON ссылки скачивания: {e}"),
        )
    })?;

    let expected_sha = dl_meta.pack_sha256.trim().to_ascii_lowercase();
    if expected_sha.len() != 64 || !expected_sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_INTEGRITY_ERROR",
            "Сервер вернул некорректную контрольную сумму SHA-256",
        ));
    }

    let validated_url = validate_download_url(&dl_meta.download_url, &local.base_url)?;

    // Fetch pack directly from R2 presigned URL using a headerless, redirect-disabled client
    // so bearer credentials NEVER leak outside bulochka.gg.
    let mut r2_resp = download_http_client()
        .get(validated_url)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| {
            ApiError::with_status(
                StatusCode::SERVICE_UNAVAILABLE,
                "UPSTREAM_UNAVAILABLE",
                format!("не удалось скачать файл попапа: {e}"),
            )
        })?;
    let r2_status = r2_resp.status();
    if !r2_status.is_success() {
        let err_snippet = r2_resp.text().await.unwrap_or_default();
        return Err(forward_upstream_error(r2_status, &err_snippet));
    }

    let mut raw_bytes = Vec::<u8>::new();
    while let Some(chunk) = r2_resp.chunk().await.map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("ошибка потока скачивания попапа: {e}"),
        )
    })? {
        if raw_bytes.len() + chunk.len() > MAX_CATALOG_DOWNLOAD_BYTES {
            return Err(ApiError::with_status(
                StatusCode::PAYLOAD_TOO_LARGE,
                "PAYLOAD_TOO_LARGE",
                "Размер скачиваемого попапа превышает лимит безопасности 14 МБ",
            ));
        }
        raw_bytes.extend_from_slice(&chunk);
    }

    let actual_sha = sha256_hex(&raw_bytes);
    if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
        return Err(ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_INTEGRITY_ERROR",
            "Контрольная сумма SHA-256 скачанного попапа не совпадает — установка отменена",
        ));
    }

    let mut raw_val: serde_json::Value = serde_json::from_slice(&raw_bytes).map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("повреждённый JSON пакета попапа: {e}"),
        )
    })?;
    // Never allow remote catalog popups to touch aliases, research scripts, or global sizing buckets
    // (strip before strongly-typed conversion so schema differences in ignored sections cannot break install).
    if let Some(obj) = raw_val.as_object_mut() {
        obj.remove("aliases");
        obj.remove("research_presets");
        obj.remove("sizing_buckets");
    }
    let mut pack: PortableConfigPack = serde_json::from_value(raw_val).map_err(|e| {
        ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            format!("повреждённый JSON пакета попапа: {e}"),
        )
    })?;
    if !pack.format.starts_with("hand2note5-pack-") || pack.popups.len() != 1 {
        return Err(ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            "Некорректный формат пакета попапа (ожидался 1 попап hand2note5-pack-v1)",
        ));
    }
    if pack.custom_stats.len() > MAX_CATALOG_CUSTOM_STATS {
        return Err(ApiError::with_status(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            "Пакет попапа превышает допустимое число кастомных статов",
        ));
    }
    for st in &pack.custom_stats {
        if !st.spec_json.trim().is_empty() {
            serde_json::from_str::<serde_json::Value>(&st.spec_json).map_err(|e| {
                ApiError::with_status(
                    StatusCode::BAD_GATEWAY,
                    "UPSTREAM_ERROR",
                    format!("Некорректный spec_json стата '{}': {e}", st.stat_id),
                )
            })?;
        }
    }

    pack.aliases.clear();
    pack.research_presets.clear();
    pack.sizing_buckets = None;

    let state_cl = state.clone();
    let uid_cl = popup_uid.clone();
    let version = dl_meta.version;
    let installs_count = dl_meta.installs_count;

    let result = tokio::task::spawn_blocking(move || -> ApiResult<InstallCatalogPopupResponseDto> {
        let mut entry = pack.popups.remove(0);
        crate::state::sanitize_imported_popup(&mut entry.layout);

        let raw_name = if entry.name.trim().is_empty() {
            entry.layout.name.clone()
        } else {
            entry.name.clone()
        };
        let clean_base = crate::dto::strip_nul(&raw_name).trim().to_string();
        let base_name = if clean_base.is_empty() {
            "Catalog Popup".to_string()
        } else {
            clean_base
        };

        let theme_json = if entry.theme_json.trim().is_empty() {
            "{}".to_string()
        } else {
            entry.theme_json
        };
        let src_trimmed = entry.source.trim().to_string();
        let src = if src_trimmed.is_empty()
            || src_trimmed.contains('/')
            || src_trimmed.contains('\\')
        {
            "native".to_string()
        } else {
            src_trimmed
        };

        let existing_pid = {
            let mut cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            let installed_map = load_and_prune_installed_map(&mut cfg)?;
            match installed_map.get(&uid_cl).copied() {
                Some(pid) if cfg.get_popup(pid)?.is_some() => Some(pid),
                _ => None,
            }
        };

        let mut custom_stats_imported = 0usize;
        if !pack.custom_stats.is_empty() {
            let custom_pack = PortableConfigPack {
                format: pack.format,
                app: pack.app,
                exported_at: pack.exported_at,
                pack_name: pack.pack_name,
                popups: Vec::new(),
                custom_stats: pack.custom_stats,
                research_presets: Vec::new(),
                aliases: Vec::new(),
                sizing_buckets: None,
            };
            // Always use `Rename` for colliding custom stats even on catalog updates,
            // so updating a catalog popup never overwrites another user's/popup's custom stat.
            let stats_res = apply_portable_pack(
                &state_cl,
                custom_pack,
                &ImportConfigRequest {
                    file_path: None,
                    pack: None,
                    import_popups: false,
                    import_custom_stats: true,
                    import_sizing_buckets: false,
                    import_research_presets: false,
                    import_aliases: false,
                    popup_conflict_policy: crate::handlers_db::PopupConflictPolicy::Rename,
                    dry_run: false,
                },
            )?;
            custom_stats_imported = stats_res.custom_stats_imported;
            if !stats_res.custom_stats_remapped.is_empty() {
                crate::handlers_db::rewrite_popup_stat_refs(
                    &mut entry.layout,
                    &stats_res.custom_stats_remapped,
                );
            }
        }

        let (rec, updated_existing) = {
            let mut cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            let mut installed_map = load_and_prune_installed_map(&mut cfg)?;
            let existing_opt = match existing_pid {
                Some(pid) => cfg.get_popup(pid)?,
                None => None,
            };

            let (rec, updated_existing) = if let Some(existing) = existing_opt {
                entry.layout.name = existing.name.clone();
                let layout_json = serde_json::to_string(&entry.layout)?;
                let updated = cfg
                    .update_popup_by_id(
                        existing.popup_id,
                        &existing.name,
                        &src,
                        &layout_json,
                        &theme_json,
                    )?
                    .ok_or_else(|| {
                        ApiError::internal("failed to update existing catalog popup")
                    })?;
                (updated, true)
            } else {
                let mut candidate = base_name.clone();
                let mut suffix_idx = 1usize;
                while cfg.get_popup_by_name(&candidate)?.is_some() {
                    candidate = if suffix_idx == 1 {
                        format!("{base_name} (Catalog)")
                    } else {
                        format!("{base_name} (Catalog {suffix_idx})")
                    };
                    suffix_idx += 1;
                }
                entry.layout.name = candidate.clone();
                let layout_json = serde_json::to_string(&entry.layout)?;
                let created = cfg.create_popup(&candidate, &src, &layout_json, &theme_json)?;
                (created, false)
            };

            installed_map.insert(uid_cl.clone(), rec.popup_id);
            let raw_map = serde_json::to_string(&installed_map)?;
            cfg.set_setting(SETTING_POPUP_CATALOG_INSTALLED, &raw_map)?;
            (rec, updated_existing)
        };
        state_cl.invalidate_popup_caches();

        Ok(InstallCatalogPopupResponseDto {
            ok: true,
            popup_uid: uid_cl,
            popup_id: rec.popup_id,
            popup_name: rec.name,
            updated_existing,
            custom_stats_imported,
            version,
            installs_count,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_download_url_blocks_ipv4_mapped_v6_and_reserved_ranges() {
        let base = "https://bulochka.gg";
        for bad in [
            "https://[::ffff:127.0.0.1]/pack",
            "https://[::ffff:169.254.169.254]/latest/meta-data",
            "https://[::ffff:10.0.0.1]/pack",
            "https://0.0.0.1/pack",
            "https://198.18.0.1/pack",
            "https://localhost./pack",
            "http://example.com/pack",
            "https://user:pass@r2.example.com/pack",
        ] {
            assert!(
                validate_download_url(bad, base).is_err(),
                "expected validate_download_url to reject {bad}"
            );
        }
        assert!(validate_download_url("https://r2.cloudflarestorage.com/obj", base).is_ok());
    }
}
