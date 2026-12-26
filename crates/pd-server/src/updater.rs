//! Cryptographically verified, user-initiated application updates (`Ed25519` + `SHA-256`).
//!
//! Security guarantees:
//! - Fail-closed: no trusted public keys => updates disabled (`not_configured`), zero auto-fallback.
//! - Anti-rollback: refuses manifests whose version is lower than the running binary.
//! - Strict artifact checks: `.msi` only, pinned HTTPS host allowlist (including redirects),
//!   exact byte length + streaming SHA-256 verification before atomic rename.
//! - Zero silent execution: downloads and installer launches happen ONLY on explicit user click,
//!   and the MSI SHA-256 is re-verified immediately before spawning `msiexec.exe`.

use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::Json;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use chrono::Utc;
use ed25519_dalek::{Signature, Verifier as _, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

pub const UPDATE_REPO: &str = "Atatapupu/bulochka-h5";
pub const PRIMARY_MANIFEST_URL: &str = "https://bulochka.gg/updates/h5/latest.json";
pub const FALLBACK_MANIFEST_URL: &str =
    "https://github.com/Atatapupu/bulochka-h5/releases/latest/download/latest.json";
pub const SETTING_AUTO_CHECK_UPDATES: &str = "auto_check_updates";

const SIGNED_ENVELOPE_FORMAT: &str = "h2n5-signed-update-v1";
const MANIFEST_DOMAIN_SEPARATOR: &[u8] = b"h2n5-update-manifest-v1\n";
const MIN_MSI_BYTES: u64 = 1_000_000;
const MAX_MSI_BYTES: u64 = 256 * 1024 * 1024;
const MAX_MANIFEST_BYTES: usize = 256 * 1024;

fn upstream_err(msg: impl Into<String>) -> ApiError {
    ApiError {
        status: axum::http::StatusCode::BAD_GATEWAY,
        code: "BAD_GATEWAY",
        message: msg.into(),
    }
}

const ALLOWED_HTTPS_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "bulochka.gg",
    "updates.bulochka.gg",
];

/// Hardcoded `(key_id, pubkey_b64)` pairs generated offline via `pd-sign keygen`.
pub const TRUSTED_UPDATE_PUBLIC_KEYS: &[(&str, &str)] = &[
    ("c7ade72c", "s2JsC4gXSJ+0pIe0qwA5XxlDZwJvwXFbUEtZ/ILAs/8="),
];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignedUpdateEnvelope {
    pub format: String,
    pub key_id: String,
    pub signature_b64: String,
    pub payload: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub schema_version: u32,
    pub version: String,
    pub published_at: String,
    pub repo: String,
    pub tag: String,
    pub commit: String,
    pub release_url: String,
    pub notes_ru: String,
    pub notes_en: String,
    pub windows_x64_msi: MsiArtifactSpec,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsiArtifactSpec {
    pub filename: String,
    pub url: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifyOutcome {
    NotConfigured,
    UpToDate(UpdateManifest),
    UpdateAvailable(UpdateManifest),
}

#[derive(Clone, Debug, Serialize)]
pub struct UpdateStatusDto {
    pub current_version: String,
    pub repo: String,
    pub key_configured: bool,
    /// `None` until the user has answered: the UI asks and sends nothing to the network before that.
    pub auto_check_updates: Option<bool>,
    pub status: String,
    pub latest_version: Option<String>,
    pub published_at: Option<String>,
    pub commit: Option<String>,
    pub release_url: Option<String>,
    pub notes_ru: Option<String>,
    pub notes_en: Option<String>,
    pub msi_filename: Option<String>,
    pub msi_size_bytes: Option<u64>,
    pub msi_sha256: Option<String>,
    pub downloaded_path: Option<String>,
    pub downloaded_verified: bool,
    pub last_checked_at: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct UpdatePrefsRequest {
    pub auto_check_updates: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct OpenFolderResponse {
    pub opened: bool,
    pub path: String,
}

#[derive(Clone, Debug, Default)]
pub struct UpdaterState {
    pub status: String,
    pub verified_manifest: Option<UpdateManifest>,
    pub downloaded_path: Option<PathBuf>,
    pub downloaded_sha256: Option<String>,
    pub last_checked_at: Option<String>,
    pub error: Option<String>,
}

pub fn parse_semver(s: &str) -> Result<(u64, u64, u64), String> {
    let mut parts = s.trim().split('.');
    let maj = parts
        .next()
        .ok_or_else(|| format!("invalid version '{s}'"))?
        .parse::<u64>()
        .map_err(|_| format!("invalid major version in '{s}'"))?;
    let min = parts
        .next()
        .ok_or_else(|| format!("invalid version '{s}'"))?
        .parse::<u64>()
        .map_err(|_| format!("invalid minor version in '{s}'"))?;
    let pat = parts
        .next()
        .ok_or_else(|| format!("invalid version '{s}'"))?
        .parse::<u64>()
        .map_err(|_| format!("invalid patch version in '{s}'"))?;
    if parts.next().is_some() {
        return Err(format!("invalid version '{s}' (expected MAJOR.MINOR.PATCH)"));
    }
    Ok((maj, min, pat))
}

fn validate_https_host(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .ok_or_else(|| format!("update URL must use https:// (got '{trimmed}')"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("invalid authority in update URL '{trimmed}'"));
    }
    let host = if let Some((h, port)) = authority.split_once(':') {
        if port.is_empty() || port.parse::<u16>().is_err() {
            return Err(format!("invalid port in update URL '{trimmed}'"));
        }
        h
    } else {
        authority
    };
    let low = host.to_ascii_lowercase();
    if !ALLOWED_HTTPS_HOSTS.contains(&low.as_str()) {
        return Err(format!("disallowed update host '{host}'"));
    }
    Ok(())
}

fn validate_msi_spec(version: &str, msi: &MsiArtifactSpec) -> Result<(), String> {
    let expected_bulochka = format!("Bulochka-h5-Setup-{version}.msi");
    let expected_legacy = format!("Hand2Note5-Setup-{version}.msi");
    if msi.filename != expected_bulochka && msi.filename != expected_legacy {
        return Err(format!(
            "unexpected MSI filename '{}' (expected '{expected_bulochka}' or '{expected_legacy}')",
            msi.filename
        ));
    }
    validate_https_host(&msi.url)?;
    if msi.sha256.len() != 64 || !msi.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid MSI sha256 digest in signed manifest".to_string());
    }
    if !(MIN_MSI_BYTES..=MAX_MSI_BYTES).contains(&msi.size_bytes) {
        return Err(format!(
            "unexpected MSI size {} bytes (must be {MIN_MSI_BYTES}..={MAX_MSI_BYTES})",
            msi.size_bytes
        ));
    }
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

pub fn verify_signed_envelope(
    raw_json: &str,
    current_version: &str,
    trusted_keys: &[(&str, &str)],
) -> Result<VerifyOutcome, String> {
    if trusted_keys.is_empty() {
        return Ok(VerifyOutcome::NotConfigured);
    }

    let envelope: SignedUpdateEnvelope = serde_json::from_str(raw_json)
        .map_err(|e| format!("invalid signed update manifest JSON: {e}"))?;
    if envelope.format != SIGNED_ENVELOPE_FORMAT {
        return Err(format!("unsupported envelope format '{}'", envelope.format));
    }

    let (_, pub_b64) = trusted_keys
        .iter()
        .find(|(id, _)| *id == envelope.key_id.as_str())
        .ok_or_else(|| format!("untrusted signing key_id '{}'", envelope.key_id))?;

    let pub_bytes = B64
        .decode(pub_b64.trim())
        .map_err(|e| format!("decode trusted pubkey: {e}"))?;
    let pub_arr: [u8; 32] = pub_bytes
        .try_into()
        .map_err(|_| "trusted pubkey must be 32 bytes".to_string())?;
    let verifying = VerifyingKey::from_bytes(&pub_arr)
        .map_err(|e| format!("invalid trusted Ed25519 pubkey: {e}"))?;

    let derived_key_id = hex_lower(&Sha256::digest(verifying.as_bytes())[..4]);
    if derived_key_id != envelope.key_id {
        return Err("signing key_id mismatch against trusted pubkey".to_string());
    }

    let sig_bytes = B64
        .decode(envelope.signature_b64.trim())
        .map_err(|e| format!("decode signature_b64: {e}"))?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| "signature_b64 must be 64 bytes".to_string())?;
    let signature = Signature::from_bytes(&sig_arr);

    let mut msg = Vec::with_capacity(MANIFEST_DOMAIN_SEPARATOR.len() + envelope.payload.len());
    msg.extend_from_slice(MANIFEST_DOMAIN_SEPARATOR);
    msg.extend_from_slice(envelope.payload.as_bytes());
    verifying
        .verify(&msg, &signature)
        .map_err(|_| "Ed25519 signature verification failed".to_string())?;

    let mut manifest: UpdateManifest = serde_json::from_str(&envelope.payload)
        .map_err(|e| format!("invalid signed manifest payload JSON: {e}"))?;
    if manifest.schema_version != 1 {
        return Err(format!(
            "unsupported manifest schema_version {}",
            manifest.schema_version
        ));
    }
    manifest.windows_x64_msi.sha256 = manifest.windows_x64_msi.sha256.to_ascii_lowercase();
    validate_msi_spec(&manifest.version, &manifest.windows_x64_msi)?;
    validate_https_host(&manifest.release_url)?;

    let manifest_ver = parse_semver(&manifest.version)?;
    let cur_ver = parse_semver(current_version)?;
    if manifest_ver < cur_ver {
        return Err(format!(
            "rollback rejected: manifest {} < running {}",
            manifest.version, current_version
        ));
    }
    if manifest_ver == cur_ver {
        Ok(VerifyOutcome::UpToDate(manifest))
    } else {
        Ok(VerifyOutcome::UpdateAvailable(manifest))
    }
}

pub fn verify_file_sha256_and_size(
    path: &Path,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<String, String> {
    let f = File::open(path).map_err(|e| format!("open '{}': {e}", path.display()))?;
    let mut reader = BufReader::with_capacity(256 * 1024, f);
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("read '{}': {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    if total != expected_size {
        return Err(format!(
            "downloaded MSI size mismatch: actual={total} != expected={expected_size}"
        ));
    }
    let actual_sha = hex_lower(&hasher.finalize());
    if actual_sha != expected_sha256.to_ascii_lowercase() {
        return Err(format!(
            "downloaded MSI SHA-256 mismatch: actual={actual_sha} != expected={expected_sha256}"
        ));
    }
    Ok(actual_sha)
}

fn updates_dir(state: &AppState) -> PathBuf {
    state
        .config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("updates")
}

fn read_auto_check_pref(state: &AppState) -> Option<bool> {
    state
        .global_config
        .lock()
        .ok()
        .and_then(|cfg| cfg.get_setting(SETTING_AUTO_CHECK_UPDATES).ok().flatten())
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "false" | "0" | "no"))
}

fn build_status_dto(state: &AppState, st: &UpdaterState) -> UpdateStatusDto {
    let key_configured = !TRUSTED_UPDATE_PUBLIC_KEYS.is_empty();
    let effective_status = if !key_configured {
        "not_configured".to_string()
    } else if st.status.is_empty() {
        "idle".to_string()
    } else {
        st.status.clone()
    };

    let (downloaded_path_str, downloaded_verified) = match (&st.downloaded_path, &st.verified_manifest) {
        (Some(p), Some(m)) if p.is_file() => {
            let ok = st
                .downloaded_sha256
                .as_deref()
                .is_some_and(|s| s == m.windows_x64_msi.sha256);
            (Some(p.display().to_string()), ok)
        }
        _ => (None, false),
    };

    let m = st.verified_manifest.as_ref();
    UpdateStatusDto {
        current_version: env!("H2N5_APP_VERSION").to_string(),
        repo: UPDATE_REPO.to_string(),
        key_configured,
        auto_check_updates: read_auto_check_pref(state),
        status: effective_status,
        latest_version: m.map(|x| x.version.clone()),
        published_at: m.map(|x| x.published_at.clone()),
        commit: m.map(|x| x.commit.clone()),
        release_url: m.map(|x| x.release_url.clone()),
        notes_ru: m.map(|x| x.notes_ru.clone()),
        notes_en: m.map(|x| x.notes_en.clone()),
        msi_filename: m.map(|x| x.windows_x64_msi.filename.clone()),
        msi_size_bytes: m.map(|x| x.windows_x64_msi.size_bytes),
        msi_sha256: m.map(|x| x.windows_x64_msi.sha256.clone()),
        downloaded_path: downloaded_path_str,
        downloaded_verified,
        last_checked_at: st.last_checked_at.clone(),
        error: st.error.clone(),
    }
}

fn build_update_http_client(timeout_secs: u64) -> ApiResult<reqwest::Client> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many HTTP redirects while fetching update");
        }
        if let Err(err) = validate_https_host(attempt.url().as_str()) {
            return attempt.error(err);
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .user_agent(concat!("Bulochka-h5/", env!("H2N5_APP_VERSION")))
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(timeout_secs))
        .redirect(policy)
        .build()
        .map_err(|e| ApiError::internal(format!("failed to initialize update HTTP client: {e}")))
}

async fn fetch_manifest_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    validate_https_host(url)?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("fetch {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("fetch {url}: HTTP {}", resp.status()));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("read {url}: {e}"))?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(format!(
            "manifest too large ({} bytes > {MAX_MANIFEST_BYTES})",
            bytes.len()
        ));
    }
    String::from_utf8(bytes.to_vec()).map_err(|e| format!("manifest UTF-8 decode: {e}"))
}

pub async fn get_status(State(state): State<Arc<AppState>>) -> ApiResult<Json<UpdateStatusDto>> {
    let guard = state
        .updater
        .lock()
        .map_err(|_| ApiError::internal("updater lock poisoned"))?;
    Ok(Json(build_status_dto(&state, &guard)))
}

pub async fn set_preferences(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpdatePrefsRequest>,
) -> ApiResult<Json<UpdateStatusDto>> {
    {
        let mut cfg = state
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("config lock poisoned"))?;
        cfg.set_setting(
            SETTING_AUTO_CHECK_UPDATES,
            if req.auto_check_updates { "true" } else { "false" },
        )?;
    }
    get_status(State(state)).await
}

pub async fn check_updates(State(state): State<Arc<AppState>>) -> ApiResult<Json<UpdateStatusDto>> {
    if TRUSTED_UPDATE_PUBLIC_KEYS.is_empty() {
        let mut guard = state
            .updater
            .lock()
            .map_err(|_| ApiError::internal("updater lock poisoned"))?;
        guard.status = "not_configured".to_string();
        guard.verified_manifest = None;
        guard.error = None;
        return Ok(Json(build_status_dto(&state, &guard)));
    }

    let client = build_update_http_client(15)?;
    let ts = Utc::now().timestamp();
    let primary_url = format!("{PRIMARY_MANIFEST_URL}?t={ts}");
    let fallback_url = format!("{FALLBACK_MANIFEST_URL}?t={ts}");
    let raw = match fetch_manifest_text(&client, &primary_url).await {
        Ok(txt) => Ok(txt),
        Err(primary_err) => match fetch_manifest_text(&client, &fallback_url).await {
            Ok(txt) => Ok(txt),
            Err(fallback_err) => Err(format!("{primary_err}; fallback failed: {fallback_err}")),
        },
    };

    let now_iso = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let current_ver = env!("H2N5_APP_VERSION");
    let dir = updates_dir(&state);

    let outcome = raw.and_then(|txt| verify_signed_envelope(&txt, current_ver, TRUSTED_UPDATE_PUBLIC_KEYS));
    let pre_verified = match &outcome {
        Ok(VerifyOutcome::UpdateAvailable(m)) => {
            let candidate = dir.join(&m.windows_x64_msi.filename);
            let exp_size = m.windows_x64_msi.size_bytes;
            let exp_sha = m.windows_x64_msi.sha256.clone();
            tokio::task::spawn_blocking(move || {
                if candidate.is_file() {
                    if let Ok(actual_sha) = verify_file_sha256_and_size(&candidate, exp_size, &exp_sha) {
                        return Some((candidate, actual_sha));
                    }
                }
                None
            })
            .await
            .ok()
            .flatten()
        }
        _ => None,
    };

    let mut guard = state
        .updater
        .lock()
        .map_err(|_| ApiError::internal("updater lock poisoned"))?;
    guard.last_checked_at = Some(now_iso);

    match outcome {
        Ok(VerifyOutcome::NotConfigured) => {
            guard.status = "not_configured".to_string();
            guard.verified_manifest = None;
            guard.error = None;
        }
        Ok(VerifyOutcome::UpToDate(m)) => {
            guard.status = "up_to_date".to_string();
            guard.verified_manifest = Some(m);
            guard.downloaded_path = None;
            guard.downloaded_sha256 = None;
            guard.error = None;
        }
        Ok(VerifyOutcome::UpdateAvailable(m)) => {
            if let Some((candidate, actual_sha)) = pre_verified {
                guard.downloaded_path = Some(candidate);
                guard.downloaded_sha256 = Some(actual_sha);
            } else {
                guard.downloaded_path = None;
                guard.downloaded_sha256 = None;
            }
            guard.status = "update_available".to_string();
            guard.verified_manifest = Some(m);
            guard.error = None;
        }
        Err(err) => {
            guard.status = "error".to_string();
            guard.error = Some(err);
        }
    }

    Ok(Json(build_status_dto(&state, &guard)))
}

pub async fn download_update(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<UpdateStatusDto>> {
    if TRUSTED_UPDATE_PUBLIC_KEYS.is_empty() {
        return Err(ApiError::bad_request(
            "Обновления отключены: в эту сборку ещё не вшит публичный ключ подписи.",
        ));
    }

    let manifest = {
        let guard = state
            .updater
            .lock()
            .map_err(|_| ApiError::internal("updater lock poisoned"))?;
        if guard.status != "update_available" {
            return Err(ApiError::bad_request(
                "Нет проверенного доступного обновления. Сначала нажмите «Проверить обновления».",
            ));
        }
        guard
            .verified_manifest
            .clone()
            .ok_or_else(|| ApiError::bad_request("Verified update manifest missing"))?
    };

    validate_msi_spec(&manifest.version, &manifest.windows_x64_msi)
        .map_err(ApiError::bad_request)?;

    let dir = updates_dir(&state);
    let dir_init = dir.clone();
    let final_path = dir.join(&manifest.windows_x64_msi.filename);
    let final_check = final_path.clone();
    let exp_size_pre = manifest.windows_x64_msi.size_bytes;
    let exp_sha_pre = manifest.windows_x64_msi.sha256.clone();

    let already_sha = tokio::task::spawn_blocking(move || -> ApiResult<Option<String>> {
        fs::create_dir_all(&dir_init).map_err(|e| {
            ApiError::internal(format!("create updates dir '{}': {e}", dir_init.display()))
        })?;
        if final_check.is_file() {
            if let Ok(actual_sha) =
                verify_file_sha256_and_size(&final_check, exp_size_pre, &exp_sha_pre)
            {
                return Ok(Some(actual_sha));
            }
        }
        Ok(None)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    if let Some(actual_sha) = already_sha {
        let mut guard = state
            .updater
            .lock()
            .map_err(|_| ApiError::internal("updater lock poisoned"))?;
        guard.downloaded_path = Some(final_path);
        guard.downloaded_sha256 = Some(actual_sha);
        guard.error = None;
        return Ok(Json(build_status_dto(&state, &guard)));
    }

    let part_path = dir.join(format!("{}.part", manifest.windows_x64_msi.filename));

    let client = build_update_http_client(180)?;
    let mut resp = client
        .get(&manifest.windows_x64_msi.url)
        .send()
        .await
        .map_err(|e| upstream_err(format!("не удалось скачать обновление: {e}")))?;
    if !resp.status().is_success() {
        return Err(upstream_err(format!(
            "сервер обновлений вернул HTTP {}",
            resp.status()
        )));
    }

    let expected_size = manifest.windows_x64_msi.size_bytes;
    let expected_sha = manifest.windows_x64_msi.sha256.clone();
    let part_bg = part_path.clone();
    let final_bg = final_path.clone();

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Bytes>(16);
    let writer_task = tokio::task::spawn_blocking(move || -> std::result::Result<String, String> {
        let _ = fs::remove_file(&part_bg);
        let run = (|| -> std::result::Result<String, String> {
            let out_file = File::create(&part_bg)
                .map_err(|e| format!("create '{}': {e}", part_bg.display()))?;
            let mut writer = BufWriter::with_capacity(256 * 1024, out_file);
            let mut hasher = Sha256::new();
            let mut total: u64 = 0;

            while let Some(chunk) = rx.blocking_recv() {
                let next_total = total.saturating_add(chunk.len() as u64);
                if next_total > expected_size {
                    return Err(format!(
                        "размер файла превысил подписанный ({next_total} > {expected_size})"
                    ));
                }
                writer
                    .write_all(&chunk)
                    .map_err(|e| format!("запись файла обновления: {e}"))?;
                hasher.update(&chunk);
                total = next_total;
            }
            writer
                .flush()
                .map_err(|e| format!("сброс буфера файла обновления: {e}"))?;
            drop(writer);

            if total != expected_size {
                return Err(format!(
                    "размер файла не совпал: получено {total} байт вместо {expected_size}"
                ));
            }
            let actual_sha = hex_lower(&hasher.finalize());
            if actual_sha != expected_sha {
                return Err(format!(
                    "контрольная сумма SHA-256 не совпала! Файл удалён ({actual_sha} != {expected_sha})"
                ));
            }
            if final_bg.exists() {
                let _ = fs::remove_file(&final_bg);
            }
            fs::rename(&part_bg, &final_bg).map_err(|e| format!("rename verified MSI: {e}"))?;
            Ok(actual_sha)
        })();
        if run.is_err() {
            let _ = fs::remove_file(&part_bg);
        }
        run
    });

    let mut stream_err: Option<String> = None;
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if tx.send(chunk).await.is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                stream_err = Some(format!("ошибка чтения потока загрузки: {e}"));
                break;
            }
        }
    }
    drop(tx);

    let writer_res = writer_task
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))?;
    if let Some(err) = stream_err {
        let _ = fs::remove_file(&part_path);
        return Err(upstream_err(err));
    }
    let actual_sha = writer_res.map_err(upstream_err)?;

    let mut guard = state
        .updater
        .lock()
        .map_err(|_| ApiError::internal("updater lock poisoned"))?;
    guard.downloaded_path = Some(final_path);
    guard.downloaded_sha256 = Some(actual_sha);
    guard.error = None;
    Ok(Json(build_status_dto(&state, &guard)))
}

pub(crate) const WINDOWS_UPDATE_RELAUNCH_CMD: &str = r#"@echo off
chcp 65001 >nul
setlocal DisableDelayedExpansion
set /a TRIES=0
set "TL_TMP=%TEMP%\pd_tl_%PD_WAIT_PID%.tmp"
:wait_exit
tasklist /FI "PID eq %PD_WAIT_PID%" /FO CSV /NH >"%TL_TMP%" 2>&1
if errorlevel 1 goto wait_ps
findstr /B /I /C:"ERROR:" "%TL_TMP%" >nul
if not errorlevel 1 goto wait_ps
findstr /C:",\"%PD_WAIT_PID%\"," "%TL_TMP%" >nul
if errorlevel 1 goto wait_settle
set /a TRIES+=1
if %TRIES% GEQ 30 goto wait_settle
ping -n 2 127.0.0.1 >nul
goto wait_exit
:wait_ps
powershell -NoProfile -NonInteractive -Command "for ($i = 0; $i -lt 30; $i++) { if (-not (Get-Process -Id ([int]$env:PD_WAIT_PID) -ErrorAction SilentlyContinue)) { exit 0 }; Start-Sleep -Seconds 1 }" >nul 2>&1
:wait_settle
if defined TL_TMP del /q "%TL_TMP%" 2>nul
ping -n 2 127.0.0.1 >nul
if not defined PD_WAIT_PID goto run_verify
"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -InputFormat None -Command "if (Get-Process -Id ([int]$env:PD_WAIT_PID) -ErrorAction SilentlyContinue) { exit 1 } else { exit 0 }" <nul >nul 2>&1
if errorlevel 1 goto wait_timeout
:run_verify
call :verify_msi
if errorlevel 1 goto cleanup
set /a LOCK_TRIES=0
:run_msi
msiexec.exe /i "%PD_MSI_PATH%" /qb REBOOT=ReallySuppress /l*v "%PD_UPDATE_LOG%"
set "MSI_RC=%ERRORLEVEL%"
if "%MSI_RC%"=="0" goto relaunch
if "%MSI_RC%"=="1618" goto retry_lock
if "%MSI_RC%"=="3010" goto cleanup
if "%MSI_RC%"=="1602" goto cleanup
if "%MSI_RC%"=="1638" goto cleanup
call :verify_msi
if errorlevel 1 goto cleanup
msiexec.exe /i "%PD_MSI_PATH%"
set "MSI_RC=%ERRORLEVEL%"
if "%MSI_RC%"=="0" goto relaunch
goto cleanup
:retry_lock
set /a LOCK_TRIES+=1
if %LOCK_TRIES% GEQ 3 goto fallback_ui
ping -n 4 127.0.0.1 >nul
call :verify_msi
if errorlevel 1 goto cleanup
goto run_msi
:fallback_ui
call :verify_msi
if errorlevel 1 goto cleanup
msiexec.exe /i "%PD_MSI_PATH%"
set "MSI_RC=%ERRORLEVEL%"
if "%MSI_RC%"=="0" goto relaunch
goto cleanup
:verify_msi
if not defined PD_MSI_PATH exit /b 2
if not defined PD_MSI_SHA256 exit /b 2
if not defined PD_MSI_SIZE exit /b 2
"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -InputFormat None -Command "$p=$env:PD_MSI_PATH; $it=Get-Item -LiteralPath $p -ErrorAction Stop; if ($it.Length -ne [int64]$env:PD_MSI_SIZE) { exit 2 }; $fs=[System.IO.File]::OpenRead($p); try { $sha=[System.Security.Cryptography.SHA256]::Create(); try { $h=[System.BitConverter]::ToString($sha.ComputeHash($fs)).Replace('-','').ToLowerInvariant() } finally { $sha.Dispose() } } finally { $fs.Dispose() }; if ($h -ne $env:PD_MSI_SHA256.ToLowerInvariant()) { exit 3 }" <nul >nul 2>&1
exit /b %ERRORLEVEL%
:relaunch
set "PD_TARGET_EXE="
set "PD_REG_DIR="
for /f "tokens=2,*" %%A in ('reg query "HKCU\Software\Hand2Note5\Installer" /v InstallFolder 2^>nul ^| find /I "InstallFolder"') do set "PD_REG_DIR=%%B"
if defined PD_REG_DIR if exist "%PD_REG_DIR%\Bulochka-h5.exe" set "PD_TARGET_EXE=%PD_REG_DIR%\Bulochka-h5.exe"
if not defined PD_TARGET_EXE if exist "%PD_RELAUNCH_EXE%" set "PD_TARGET_EXE=%PD_RELAUNCH_EXE%"
if not defined PD_TARGET_EXE if exist "%LOCALAPPDATA%\Programs\Bulochka-h5\Bulochka-h5.exe" set "PD_TARGET_EXE=%LOCALAPPDATA%\Programs\Bulochka-h5\Bulochka-h5.exe"
if not defined PD_TARGET_EXE if exist "%LOCALAPPDATA%\Programs\Hand2Note 5\Bulochka-h5.exe" set "PD_TARGET_EXE=%LOCALAPPDATA%\Programs\Hand2Note 5\Bulochka-h5.exe"
if not defined PD_TARGET_EXE goto cleanup
set "PD_TARGET_DIR="
for %%I in ("%PD_TARGET_EXE%") do set "PD_TARGET_DIR=%%~dpI"
set "PD_CMD_PATH="
set "PD_WAIT_PID="
set "PD_MSI_PATH="
set "PD_MSI_SHA256="
set "PD_MSI_SIZE="
set "PD_RELAUNCH_EXE="
set "PD_UPDATE_LOG="
start "" /D "%PD_TARGET_DIR%" "%PD_TARGET_EXE%"
goto cleanup
:wait_timeout
if defined PD_UPDATE_LOG echo [%DATE% %TIME%] Updater abort: target PID %PD_WAIT_PID% is still running after wait timeout >>"%PD_UPDATE_LOG%" 2>nul
:cleanup
set "PD_MSI_SHA256="
set "PD_MSI_SIZE="
del /f /q "%~f0" >nul 2>&1
"#;

pub(crate) fn write_windows_update_relaunch_script(
    updates_dir: &Path,
    parent_pid: u32,
) -> std::io::Result<PathBuf> {
    fs::create_dir_all(updates_dir)?;
    if let Ok(rd) = fs::read_dir(updates_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if name.starts_with("apply_update") && name.ends_with(".cmd") {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }
    let cmd_path = updates_dir.join(format!("apply_update_{parent_pid}.cmd"));
    let crlf = WINDOWS_UPDATE_RELAUNCH_CMD
        .replace("\r\n", "\n")
        .replace('\n', "\r\n");
    fs::write(&cmd_path, crlf.as_bytes())?;
    Ok(cmd_path)
}

#[cfg(windows)]
pub(crate) fn spawn_windows_msi_update_with_relaunch(
    msi_path: &Path,
    relaunch_exe: &Path,
    updates_dir: &Path,
    logs_dir: &Path,
    parent_pid: u32,
    expected_sha256: &str,
    expected_size: u64,
) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;

    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fs::create_dir_all(logs_dir)?;
    let log_path = logs_dir.join("msi_update.log");
    let cmd_script_path = write_windows_update_relaunch_script(updates_dir, parent_pid)?;

    let comspec = std::env::var_os("COMSPEC")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "cmd.exe".into());
    Command::new(comspec)
        .current_dir(updates_dir)
        .raw_arg("/D /S /C \"\"%PD_CMD_PATH%\"\"")
        .env("PD_CMD_PATH", cmd_script_path.as_os_str())
        .env("PD_WAIT_PID", parent_pid.to_string())
        .env("PD_MSI_PATH", msi_path.as_os_str())
        .env("PD_MSI_SHA256", expected_sha256)
        .env("PD_MSI_SIZE", expected_size.to_string())
        .env("PD_RELAUNCH_EXE", relaunch_exe.as_os_str())
        .env("PD_UPDATE_LOG", log_path.as_os_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()?;
    Ok(())
}

/// Schedules a short delayed desktop exit so HTTP 200 flushes cleanly before `Bulochka-h5.exe`
/// shuts down and releases its executable lock for Windows Installer (`msiexec.exe`).
pub(crate) fn schedule_desktop_exit_for_update(state: &Arc<AppState>, delay: Duration) {
    let Some(host) = state.window_host() else {
        return;
    };
    tokio::spawn(async move {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let _ = host.request_graceful_exit();
    });
}

pub async fn launch_installer(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<UpdateStatusDto>> {
    if state
        .update_launch_in_progress
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(ApiError::conflict(
            "Обновление уже запускается — дождитесь закрытия окна.",
        ));
    }
    struct UpdateLaunchResetGuard<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for UpdateLaunchResetGuard<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let mut launch_guard = Some(UpdateLaunchResetGuard(&state.update_launch_in_progress));

    let (msi_path, manifest) = {
        let guard = state
            .updater
            .lock()
            .map_err(|_| ApiError::internal("updater lock poisoned"))?;
        let p = guard.downloaded_path.clone().ok_or_else(|| {
            ApiError::bad_request("Сначала скачайте и проверьте файл обновления.")
        })?;
        let m = guard
            .verified_manifest
            .clone()
            .ok_or_else(|| ApiError::bad_request("Verified update manifest missing"))?;
        (p, m)
    };

    if msi_path
        .extension()
        .and_then(|s| s.to_str())
        .is_none_or(|ext| !ext.eq_ignore_ascii_case("msi"))
    {
        return Err(ApiError::bad_request("Refusing to launch non-MSI installer"));
    }

    // Re-verify SHA-256 and exact byte length immediately before launch (TOCTOU protection) off the async executor.
    let msi_verify_path = msi_path.clone();
    let exp_size = manifest.windows_x64_msi.size_bytes;
    let exp_sha = manifest.windows_x64_msi.sha256.clone();
    let exp_sha_verify = exp_sha.clone();
    tokio::task::spawn_blocking(move || verify_file_sha256_and_size(&msi_verify_path, exp_size, &exp_sha_verify))
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))?
        .map_err(ApiError::bad_request)?;

    #[cfg(windows)]
    {
        if state.window_host().is_some() {
            let updates_root = updates_dir(&state);
            let logs_dir = state
                .config_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join("logs");
            if let Ok(relaunch_exe) = std::env::current_exe() {
                spawn_windows_msi_update_with_relaunch(
                    &msi_path,
                    &relaunch_exe,
                    &updates_root,
                    &logs_dir,
                    std::process::id(),
                    &exp_sha,
                    exp_size,
                )
                .map_err(|e| ApiError::internal(format!("failed to launch updater helper: {e}")))?;
                schedule_desktop_exit_for_update(&state, Duration::from_millis(350));
                std::mem::forget(launch_guard.take());
            } else {
                Command::new("msiexec.exe")
                    .arg("/i")
                    .arg(&msi_path)
                    .spawn()
                    .map_err(|e| ApiError::internal(format!("failed to launch msiexec.exe: {e}")))?;
                schedule_desktop_exit_for_update(&state, Duration::from_millis(350));
                std::mem::forget(launch_guard.take());
            }
        } else {
            Command::new("msiexec.exe")
                .arg("/i")
                .arg(&msi_path)
                .spawn()
                .map_err(|e| ApiError::internal(format!("failed to launch msiexec.exe: {e}")))?;
        }
    }
    #[cfg(not(windows))]
    {
        return Err(ApiError::bad_request(
            "Interactive .msi installation is only supported on Windows",
        ));
    }

    drop(launch_guard);
    get_status(State(state)).await
}

pub async fn open_updates_folder(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<OpenFolderResponse>> {
    let dir = updates_dir(&state);
    fs::create_dir_all(&dir)
        .map_err(|e| ApiError::internal(format!("create updates dir '{}': {e}", dir.display())))?;

    #[cfg(windows)]
    {
        Command::new("explorer.exe")
            .arg(&dir)
            .spawn()
            .map_err(|e| ApiError::internal(format!("open explorer: {e}")))?;
    }

    Ok(Json(OpenFolderResponse {
        opened: true,
        path: dir.display().to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer as _, SigningKey};

    fn make_signed_envelope(
        signing: &SigningKey,
        version: &str,
        url: Option<&str>,
        filename_override: Option<&str>,
    ) -> String {
        let verifying = signing.verifying_key();
        let key_id = hex_lower(&Sha256::digest(verifying.as_bytes())[..4]);
        let filename = filename_override
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("Hand2Note5-Setup-{version}.msi"));
        let dl_url = url
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("https://github.com/Atatapupu/bulochka-h5/releases/download/v{version}/{filename}"));

        let manifest = UpdateManifest {
            schema_version: 1,
            version: version.to_string(),
            published_at: "2026-11-30T19:00:00Z".to_string(),
            repo: UPDATE_REPO.to_string(),
            tag: format!("v{version}"),
            commit: "abcdef123456".to_string(),
            release_url: format!("https://github.com/Atatapupu/bulochka-h5/releases/tag/v{version}"),
            notes_ru: "Ускорен парсер".to_string(),
            notes_en: "Faster parser".to_string(),
            windows_x64_msi: MsiArtifactSpec {
                filename,
                url: dl_url,
                size_bytes: 12_500_000,
                sha256: "a".repeat(64),
            },
        };
        let payload = serde_json::to_string(&manifest).unwrap();
        let mut msg = Vec::with_capacity(MANIFEST_DOMAIN_SEPARATOR.len() + payload.len());
        msg.extend_from_slice(MANIFEST_DOMAIN_SEPARATOR);
        msg.extend_from_slice(payload.as_bytes());
        let sig = signing.sign(&msg);
        serde_json::to_string(&SignedUpdateEnvelope {
            format: SIGNED_ENVELOPE_FORMAT.to_string(),
            key_id,
            signature_b64: B64.encode(sig.to_bytes()),
            payload,
        })
        .unwrap()
    }

    #[test]
    fn verifies_valid_up_to_date_and_rejects_rollback_tamper_wrong_key() {
        let signing = SigningKey::from_bytes(&[42u8; 32]);
        let verifying = signing.verifying_key();
        let key_id = hex_lower(&Sha256::digest(verifying.as_bytes())[..4]);
        let pub_b64 = B64.encode(verifying.as_bytes());
        let trusted = [(key_id.as_str(), pub_b64.as_str())];

        let raw_newer = make_signed_envelope(&signing, "5.0.32", None, None);

        // Empty trusted keys must stay fail-closed
        assert_eq!(
            verify_signed_envelope(&raw_newer, "5.0.31", &[]).unwrap(),
            VerifyOutcome::NotConfigured
        );

        // Newer version passes
        match verify_signed_envelope(&raw_newer, "5.0.31", &trusted).unwrap() {
            VerifyOutcome::UpdateAvailable(m) => assert_eq!(m.version, "5.0.32"),
            other => panic!("expected UpdateAvailable, got {other:?}"),
        }

        // Equal version -> UpToDate
        match verify_signed_envelope(&raw_newer, "5.0.32", &trusted).unwrap() {
            VerifyOutcome::UpToDate(m) => assert_eq!(m.version, "5.0.32"),
            other => panic!("expected UpToDate, got {other:?}"),
        }

        // Older version -> rollback rejected
        assert!(verify_signed_envelope(&raw_newer, "5.0.33", &trusted).is_err());

        // 1-byte tampered payload rejects
        let tampered = raw_newer.replace("abcdef123456", "abcdef123457");
        assert!(verify_signed_envelope(&tampered, "5.0.31", &trusted).is_err());

        // Wrong pubkey rejects
        let other = SigningKey::from_bytes(&[99u8; 32]);
        let other_raw = make_signed_envelope(&other, "5.0.32", None, None);
        assert!(verify_signed_envelope(&other_raw, "5.0.31", &trusted).is_err());

        // Disallowed URL host / http / bad filename rejects
        let bad_host = make_signed_envelope(
            &signing,
            "5.0.32",
            Some("https://evil.com/Hand2Note5-Setup-5.0.32.msi"),
            None,
        );
        assert!(verify_signed_envelope(&bad_host, "5.0.31", &trusted).is_err());

        let http_url = make_signed_envelope(
            &signing,
            "5.0.32",
            Some("http://github.com/Atatapupu/bulochka-h5/releases/download/v5.0.32/Hand2Note5-Setup-5.0.32.msi"),
            None,
        );
        assert!(verify_signed_envelope(&http_url, "5.0.31", &trusted).is_err());

        let bulochka_file = make_signed_envelope(
            &signing,
            "5.0.64",
            None,
            Some("Bulochka-h5-Setup-5.0.64.msi"),
        );
        assert!(verify_signed_envelope(&bulochka_file, "5.0.63", &trusted).is_ok());

        let legacy_file = make_signed_envelope(
            &signing,
            "5.0.64",
            None,
            Some("Hand2Note5-Setup-5.0.64.msi"),
        );
        assert!(verify_signed_envelope(&legacy_file, "5.0.63", &trusted).is_ok());

        let unknown_file = make_signed_envelope(
            &signing,
            "5.0.64",
            None,
            Some("OtherApp-Setup-5.0.64.msi"),
        );
        assert!(verify_signed_envelope(&unknown_file, "5.0.63", &trusted).is_err());

        let bad_file = make_signed_envelope(&signing, "5.0.32", None, Some("../trojan.exe"));
        assert!(verify_signed_envelope(&bad_file, "5.0.31", &trusted).is_err());
    }

    #[test]
    fn verifies_file_sha256_and_size_strictly() {
        let dir = std::env::temp_dir().join(format!("pd_updater_file_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Hand2Note5-Setup-5.0.32.msi");
        let content = vec![0x3Cu8; 4096];
        fs::write(&path, &content).unwrap();
        let expected_sha = hex_lower(&Sha256::digest(&content));

        assert_eq!(
            verify_file_sha256_and_size(&path, 4096, &expected_sha).unwrap(),
            expected_sha
        );
        assert!(verify_file_sha256_and_size(&path, 4095, &expected_sha).is_err());

        let mut tampered = content;
        tampered[500] ^= 0x01;
        fs::write(&path, &tampered).unwrap();
        assert!(verify_file_sha256_and_size(&path, 4096, &expected_sha).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pinned_production_keys_are_valid_and_match_key_id() {
        assert!(!TRUSTED_UPDATE_PUBLIC_KEYS.is_empty());
        for (key_id, pub_b64) in TRUSTED_UPDATE_PUBLIC_KEYS {
            let pub_bytes = B64.decode(pub_b64.trim()).expect("valid base64 pubkey");
            let pub_arr: [u8; 32] = pub_bytes.try_into().expect("32-byte Ed25519 pubkey");
            let vk = VerifyingKey::from_bytes(&pub_arr).expect("valid Ed25519 key");
            let derived = hex_lower(&Sha256::digest(vk.as_bytes())[..4]);
            assert_eq!(*key_id, derived, "pinned key_id mismatch");
        }
    }

    #[tokio::test]
    async fn schedule_desktop_exit_for_update_calls_host_and_skips_headless() {
        use crate::state::{DesktopWindowHost, OpenHandWindowRequest};
        use crate::ServerConfig;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ExitHost {
            calls: Arc<AtomicUsize>,
            notify: Arc<tokio::sync::Notify>,
        }

        impl DesktopWindowHost for ExitHost {
            fn open_hand_window(&self, _req: OpenHandWindowRequest) -> Result<u64, String> {
                Err("unused".to_string())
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
            fn request_graceful_exit(&self) -> Result<(), String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.notify.notify_one();
                Ok(())
            }
        }

        let dir = std::env::temp_dir().join(format!("pd_updater_exit_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let state = Arc::new(
            AppState::new_with_config_path(ServerConfig::default(), dir.join("config.sqlite"))
                .unwrap(),
        );
        // Headless server mode without DesktopWindowHost is a clean no-op
        schedule_desktop_exit_for_update(&state, Duration::from_millis(1));
        tokio::time::sleep(Duration::from_millis(25)).await;

        let calls = Arc::new(AtomicUsize::new(0));
        let notify = Arc::new(tokio::sync::Notify::new());
        state.set_window_host(Arc::new(ExitHost {
            calls: Arc::clone(&calls),
            notify: Arc::clone(&notify),
        }));

        schedule_desktop_exit_for_update(&state, Duration::from_millis(20));
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("graceful desktop exit should fire promptly");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5090_windows_update_relaunch_script_structure_and_pid_wait() {
        assert!(WINDOWS_UPDATE_RELAUNCH_CMD.is_ascii());
        for req in [
            "chcp 65001",
            "%PD_WAIT_PID%",
            "%PD_MSI_PATH%",
            "$env:PD_MSI_SHA256",
            "$env:PD_MSI_SIZE",
            "WindowsPowerShell\\v1.0\\powershell.exe",
            "SHA256]::Create()",
            "call :verify_msi",
            ":verify_msi",
            "%PD_RELAUNCH_EXE%",
            "%PD_UPDATE_LOG%",
            "REBOOT=ReallySuppress",
            "\"%MSI_RC%\"==\"0\"",
            "\"%MSI_RC%\"==\"1618\"",
            "\"%MSI_RC%\"==\"3010\"",
            "\"%MSI_RC%\"==\"1602\"",
            "\"%MSI_RC%\"==\"1638\"",
            "wait_timeout",
            ":wait_timeout",
            "if not defined PD_WAIT_PID goto run_verify",
            "start \"\" /D \"%PD_TARGET_DIR%\" \"%PD_TARGET_EXE%\"",
            "ping -n 2 127.0.0.1",
            "findstr /C:",
            "del /f /q \"%~f0\"",
        ] {
            assert!(
                WINDOWS_UPDATE_RELAUNCH_CMD.contains(req),
                "relaunch cmd script must contain {req}"
            );
        }

        let dir = std::env::temp_dir().join(format!(
            "pd upd & (тест)_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stale_old = dir.join("apply_update.cmd");
        let stale_pid = dir.join("apply_update_999999.cmd");
        fs::write(&stale_old, b"stale").unwrap();
        fs::write(&stale_pid, b"stale").unwrap();
        let cmd_path = write_windows_update_relaunch_script(&dir, std::process::id()).unwrap();
        assert_eq!(
            cmd_path.file_name().and_then(|n| n.to_str()),
            Some(format!("apply_update_{}.cmd", std::process::id()).as_str())
        );
        assert!(!stale_old.exists(), "stale apply_update.cmd should be cleaned");
        assert!(!stale_pid.exists(), "stale apply_update_*.cmd should be cleaned");
        let written = fs::read_to_string(&cmd_path).unwrap();
        assert!(written.contains("\r\n"), "Windows .cmd script must use CRLF");

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;

            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            // Probe env-var Unicode/spaces/&/() preservation + exact PID matching with /D /S /C
            let sleeper = Command::new("cmd.exe")
                .args(["/D", "/C", "ping -n 2 127.0.0.1 >nul"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .unwrap();
            let sleep_pid = sleeper.id();

            let unicode_val = dir.join("Файл (v5) & тест.msi");
            fs::write(&unicode_val, b"msi-placeholder").unwrap();

            let test_cmd = dir.join("probe (1) & тест.cmd");
            let marker_out = dir.join("out (1) & метка.txt");
            let script_body = concat!(
                "@echo off\r\n",
                "chcp 65001 >nul\r\n",
                "setlocal DisableDelayedExpansion\r\n",
                "set /a TRIES=0\r\n",
                "set \"TL_TMP=%TEMP%\\pd_tl_probe_%PD_WAIT_PID%.tmp\"\r\n",
                ":wait_exit\r\n",
                "tasklist /FI \"PID eq %PD_WAIT_PID%\" /FO CSV /NH >\"%TL_TMP%\" 2>&1\r\n",
                "if errorlevel 1 goto wait_ps\r\n",
                "findstr /B /I /C:\"ERROR:\" \"%TL_TMP%\" >nul\r\n",
                "if not errorlevel 1 goto wait_ps\r\n",
                "findstr /C:\",\\\"%PD_WAIT_PID%\\\",\" \"%TL_TMP%\" >nul\r\n",
                "if errorlevel 1 goto done_wait\r\n",
                "set /a TRIES+=1\r\n",
                "if %TRIES% GEQ 30 goto done_wait\r\n",
                "ping -n 2 127.0.0.1 >nul\r\n",
                "goto wait_exit\r\n",
                ":wait_ps\r\n",
                "powershell -NoProfile -NonInteractive -Command \"$n=0; while ($n -lt 30 -and (Get-Process -Id ([int]$env:PD_WAIT_PID) -ErrorAction SilentlyContinue)) { $n++; Start-Sleep -Seconds 1 }; exit $n\" >nul 2>&1\r\n",
                "set /a TRIES=%ERRORLEVEL%\r\n",
                ":done_wait\r\n",
                "if defined TL_TMP del /q \"%TL_TMP%\" 2>nul\r\n",
                "> \"%PD_OUT_FILE%\" echo tries=%TRIES%\r\n",
                "if exist \"%PD_UNICODE_ARG%\" >> \"%PD_OUT_FILE%\" echo unicode_ok=yes\r\n",
                "exit /b 0\r\n",
            );
            fs::write(&test_cmd, script_body.as_bytes()).unwrap();

            let t0 = std::time::Instant::now();
            let st = Command::new("cmd.exe")
                .current_dir(&dir)
                .raw_arg("/D /S /C \"\"%PD_CMD_PATH%\"\"")
                .env("PD_CMD_PATH", test_cmd.as_os_str())
                .env("PD_WAIT_PID", sleep_pid.to_string())
                .env("PD_OUT_FILE", marker_out.as_os_str())
                .env("PD_UNICODE_ARG", unicode_val.as_os_str())
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .unwrap();
            let elapsed = t0.elapsed();
            assert!(st.success(), "cmd probe script exited with {st}");
            let _ = { let mut c = sleeper; let _ = c.wait(); };
            assert!(
                elapsed >= Duration::from_millis(700),
                "PID waiter should wait for child process to exit before continuing (elapsed={elapsed:?})"
            );
            let out_txt = fs::read_to_string(&marker_out).unwrap();
            assert!(
                out_txt.contains("tries=1") || out_txt.contains("tries=2"),
                "unexpected tries output: {out_txt}"
            );
            assert!(
                out_txt.contains("unicode_ok=yes"),
                "cmd probe must see Unicode/space/& path via quoted env var: {out_txt}"
            );

            // Execute the exact `:verify_msi` subroutine extracted from `WINDOWS_UPDATE_RELAUNCH_CMD`
            assert!(!WINDOWS_UPDATE_RELAUNCH_CMD.contains("Get-FileHash"));
            let idx = WINDOWS_UPDATE_RELAUNCH_CMD
                .find("\n:verify_msi")
                .map(|i| i + 1)
                .expect(":verify_msi label must exist");
            let verify_sub = &WINDOWS_UPDATE_RELAUNCH_CMD[idx..];
            let msi_probe_file = dir.join("probe_installer.msi");
            let msi_bytes = b"simulated-msi-payload-v5100-check";
            fs::write(&msi_probe_file, msi_bytes).unwrap();
            let real_sha = format!("{:x}", Sha256::digest(msi_bytes));
            let verify_cmd = dir.join("verify_sub_probe.cmd");
            let verify_script = format!(
                "@echo off\r\nchcp 65001 >nul\r\nsetlocal DisableDelayedExpansion\r\ncall :verify_msi\r\nexit /b %ERRORLEVEL%\r\n{}",
                verify_sub.replace("\r\n", "\n").replace('\n', "\r\n")
            );
            fs::write(&verify_cmd, verify_script.as_bytes()).unwrap();

            let st_ok = Command::new("cmd.exe")
                .current_dir(&dir)
                .raw_arg("/D /S /C \"\"%PD_CMD_PATH%\"\"")
                .env("PD_CMD_PATH", verify_cmd.as_os_str())
                .env("PD_MSI_PATH", msi_probe_file.as_os_str())
                .env("PD_MSI_SHA256", &real_sha)
                .env("PD_MSI_SIZE", msi_bytes.len().to_string())
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .unwrap();
            assert!(st_ok.success(), ":verify_msi must succeed on matching size+SHA256");

            // Tampered byte with identical size must fail closed!
            let mut tampered = msi_bytes.to_vec();
            tampered[0] ^= 0xFF;
            fs::write(&msi_probe_file, &tampered).unwrap();
            let st_bad_sha = Command::new("cmd.exe")
                .current_dir(&dir)
                .raw_arg("/D /S /C \"\"%PD_CMD_PATH%\"\"")
                .env("PD_CMD_PATH", verify_cmd.as_os_str())
                .env("PD_MSI_PATH", msi_probe_file.as_os_str())
                .env("PD_MSI_SHA256", &real_sha)
                .env("PD_MSI_SIZE", msi_bytes.len().to_string())
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .unwrap();
            assert!(!st_bad_sha.success(), ":verify_msi must fail on tampered byte");

            // Size mismatch must fail closed!
            let st_bad_size = Command::new("cmd.exe")
                .current_dir(&dir)
                .raw_arg("/D /S /C \"\"%PD_CMD_PATH%\"\"")
                .env("PD_CMD_PATH", verify_cmd.as_os_str())
                .env("PD_MSI_PATH", msi_probe_file.as_os_str())
                .env("PD_MSI_SHA256", &real_sha)
                .env("PD_MSI_SIZE", (msi_bytes.len() + 1).to_string())
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .unwrap();
            assert!(!st_bad_size.success(), ":verify_msi must fail on size mismatch");

            // D-06: Wait-timeout guard before `:run_verify` must log abort and never enter install.
            let wait_idx = WINDOWS_UPDATE_RELAUNCH_CMD
                .find("\n:wait_settle")
                .map(|i| i + 1)
                .expect(":wait_settle label must exist");
            let run_verify_idx = WINDOWS_UPDATE_RELAUNCH_CMD
                .find("\n:run_verify")
                .map(|i| i + 1)
                .expect(":run_verify label must exist");
            let timeout_idx = WINDOWS_UPDATE_RELAUNCH_CMD
                .find("\n:wait_timeout")
                .map(|i| i + 1)
                .expect(":wait_timeout label must exist");
            let wait_slice = &WINDOWS_UPDATE_RELAUNCH_CMD[wait_idx..run_verify_idx];
            let timeout_slice = &WINDOWS_UPDATE_RELAUNCH_CMD[timeout_idx..];
            let marker_file = dir.join("ran_verify_marker.txt");
            let abort_log = dir.join("abort_timeout.log");
            let timeout_probe_cmd = dir.join("wait_timeout_probe.cmd");
            let timeout_script = format!(
                "@echo off\r\nchcp 65001 >nul\r\nsetlocal DisableDelayedExpansion\r\n{}\r\n:run_verify\r\necho REACHED_VERIFY >\"%PD_MARKER_FILE%\"\r\ngoto cleanup\r\n{}",
                wait_slice.replace("\r\n", "\n").replace('\n', "\r\n"),
                timeout_slice
                    .replace("del /f /q \"%~f0\" >nul 2>&1", "exit /b 0")
                    .replace("\r\n", "\n")
                    .replace('\n', "\r\n")
            );
            fs::write(&timeout_probe_cmd, timeout_script.as_bytes()).unwrap();
            assert!(timeout_probe_cmd.is_file(), "timeout probe script must exist on disk");

            let mut still_alive = Command::new("cmd.exe")
                .args(["/D", "/C", "ping -n 15 127.0.0.1 >nul"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .unwrap();
            let alive_pid = still_alive.id();
            let out_timeout = Command::new("cmd.exe")
                .current_dir(&dir)
                .raw_arg("/D /S /C \"\"%PD_CMD_PATH%\"\"")
                .env("PD_CMD_PATH", timeout_probe_cmd.as_os_str())
                .env("PD_WAIT_PID", alive_pid.to_string())
                .env("PD_UPDATE_LOG", abort_log.as_os_str())
                .env("PD_MARKER_FILE", marker_file.as_os_str())
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .unwrap();
            let _ = still_alive.kill();
            let _ = still_alive.wait();
            assert!(
                out_timeout.status.success(),
                "wait_timeout branch should exit cleanly (code={:?} stdout={} stderr={})",
                out_timeout.status.code(),
                String::from_utf8_lossy(&out_timeout.stdout),
                String::from_utf8_lossy(&out_timeout.stderr)
            );
            assert!(
                !marker_file.exists(),
                "must NOT reach :run_verify / msiexec when PD_WAIT_PID stays alive"
            );
            let abort_txt = fs::read_to_string(&abort_log).unwrap_or_default();
            assert!(
                abort_txt.contains("still running after wait timeout"),
                "expected timeout abort line in log, got: {abort_txt}"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
