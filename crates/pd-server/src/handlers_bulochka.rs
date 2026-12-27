//! Native Bulochka.gg integration (`Vychitka` batch analysis, interactive 3-model V7 evaluation,
//! and "Ask Bulochka" LLM hand discussions) with local SQLite caching, anti-double-charge tracking,
//! strict MTT/SNG NLH PokerStars UTC export, and zero secret exposure to frontend/exports.

use crate::dto::{
    build_query_filter, currency_symbol, game_format_str, resolve_subject_global,
    strip_windows_unc_prefix_str, FilterSpec, SubjectSpec,
};
use crate::error::{ApiError, ApiResult};
use crate::handlers_hands::HandDetailResponse;
use crate::state::{AppState, CancelOnDrop};
use axum::extract::{Path as AxumPath, Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use pd_model::{
    compute_hand_dedup_key, ev_flags, hand_flags, parse_units, pf_flags, units_to_f64, ActionKind,
    Card, Currency, GameFormat, GameType, HandRec, PlayerHandRec, Position, Room, Street, Units,
};
use pd_stats::{canonical_table_position, Subject};
use pd_storage::{
    compute_global_eval_key, compute_global_eval_key_for_room, normalize_room_hand_id_for_link,
    read_legacy_asks_from_inactive_db, read_legacy_study_data_from_inactive_db,
    read_player_names_from_inactive_db, AskPresenceSet, BulochkaBadgeRecord,
    BulochkaCabinetAskRecord, BulochkaCabinetMistakeRecord, BulochkaGlobalEvalRecord, BulochkaGlobalStudySetHandRecord, BulochkaHandAskRecord,
    BulochkaHandEvalRecord, BulochkaLocalBadgeRow, BulochkaStudySetHandRecord, BulochkaStudySetRecord,
    BulochkaUploadRecord, CabinetMistakeBadgeRow, Database, GlobalEvalBadgeRow, StoredHand,
    SETTING_BULOCHKA_API_KEY, SETTING_BULOCHKA_ASK_EFFORT, SETTING_BULOCHKA_ASK_MODEL,
    SETTING_BULOCHKA_BASE_URL, SETTING_BULOCHKA_INSTALL_ID, SETTING_BULOCHKA_SHOW_PROMO,
    SETTING_LAST_DB_PATH,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

pub const DEFAULT_BULOCHKA_BASE_URL: &str = "https://bulochka.gg";
pub(crate) const TARGET_BULOCHKA_MODEL_VER: u32 = 91;
const DEFAULT_ASK_MODEL: &str = "neon";
const DEFAULT_ASK_EFFORT: &str = "high";
const MAX_UPLOAD_CHUNK_HANDS: usize = 45_000;
const BULOCHKA_EST_ZIP_BYTES_PER_HAND: usize = 200;
const BULOCHKA_EST_TXT_BYTES_PER_HAND: usize = 1600;
const BULOCHKA_MAX_UPLOAD_EST_HANDS: usize = 100_000;
const MAX_PLAIN_TXT_UPLOAD_BYTES: usize = 120 * 1024 * 1024;
const BULK_UPLOAD_PUT_TIMEOUT: Duration = Duration::from_secs(180);

struct PreparedUploadFile {
    inner_name: String,
    txt_bytes: Vec<u8>,
    plain_txt_eligible: bool,
}

struct PreparedUploadChunk {
    single_txt_bytes: Vec<u8>,
    zip_bytes: Vec<u8>,
    sent_entries: Vec<(u64, u64, String)>,
    upload_name: String,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
enum VychitkaUploadBucket {
    RawPokerStars,
    RawGgPoker,
    RawWinamax,
    RawIpokerXmlRoot,
    RawIpokerXmlSession,
    Raw888,
    RawWpn,
    RawCoinPoker,
    RawClawPoker,
    RawH2n,
    FallbackH2nMtt,
    FallbackCash,
    FallbackPs,
}

impl VychitkaUploadBucket {
    fn canonical_room(self) -> Option<Room> {
        match self {
            Self::RawPokerStars => Some(Room::PokerStars),
            Self::RawGgPoker => Some(Room::GGPoker),
            Self::RawWinamax => Some(Room::Winamax),
            Self::RawIpokerXmlRoot | Self::RawIpokerXmlSession => Some(Room::IPoker),
            Self::Raw888 => Some(Room::Poker888),
            Self::RawWpn => Some(Room::Wpn),
            Self::RawCoinPoker => Some(Room::CoinPoker),
            Self::RawClawPoker => Some(Room::ClawPoker),
            Self::RawH2n
            | Self::FallbackH2nMtt
            | Self::FallbackCash
            | Self::FallbackPs => None,
        }
    }

    fn inner_filename(self, chunk_one_based: usize, room_id: u8) -> String {
        let room = Room::from_u8(room_id);
        let room_tag = room.as_str();
        let room_suffix = if room == Room::Unknown && room_id != 0 {
            format!("unknown_{room_id}")
        } else {
            room_tag.to_string()
        };
        let extra = match self.canonical_room() {
            Some(canon) if canon != room || (room == Room::Unknown && room_id != 0) => {
                format!("_{room_suffix}")
            }
            _ => String::new(),
        };
        match self {
            Self::RawPokerStars => format!("h2n5_part_{chunk_one_based}_pokerstars{extra}.txt"),
            Self::RawGgPoker => format!("h2n5_part_{chunk_one_based}_ggpoker{extra}.txt"),
            Self::RawWinamax => format!("h2n5_part_{chunk_one_based}_winamax{extra}.txt"),
            Self::RawIpokerXmlRoot => {
                format!("h2n5_part_{chunk_one_based}_ipoker_root{extra}.xml")
            }
            Self::RawIpokerXmlSession => {
                format!("h2n5_part_{chunk_one_based}_ipoker_session{extra}.xml")
            }
            Self::Raw888 => format!("h2n5_part_{chunk_one_based}_888{extra}.txt"),
            Self::RawWpn => format!("h2n5_part_{chunk_one_based}_wpn{extra}.txt"),
            Self::RawCoinPoker => format!("h2n5_part_{chunk_one_based}_coinpoker{extra}.txt"),
            Self::RawClawPoker => format!("h2n5_part_{chunk_one_based}_clawpoker{extra}.txt"),
            Self::RawH2n => format!("h2n5_part_{chunk_one_based}_{room_suffix}_h2n.txt"),
            Self::FallbackH2nMtt => {
                format!("h2n5_part_{chunk_one_based}_{room_suffix}_fallback_h2n.txt")
            }
            Self::FallbackCash => {
                format!("h2n5_part_{chunk_one_based}_{room_suffix}_fallback_cash.txt")
            }
            Self::FallbackPs => {
                format!("h2n5_part_{chunk_one_based}_{room_suffix}_fallback_ps.txt")
            }
        }
    }

    fn is_plain_txt_eligible(self) -> bool {
        !matches!(self, Self::RawIpokerXmlRoot | Self::RawIpokerXmlSession)
    }

    fn entry_separator(self) -> &'static str {
        match self {
            Self::RawIpokerXmlRoot | Self::RawIpokerXmlSession => "\n",
            _ => "\n\n",
        }
    }
}

#[inline]
fn bulochka_est_hands(bytes: usize, is_zip: bool) -> usize {
    if bytes == 0 {
        return 0;
    }
    if is_zip {
        let payload = bytes.saturating_sub(256).max(1);
        payload.div_ceil(BULOCHKA_EST_ZIP_BYTES_PER_HAND).max(1)
    } else {
        bytes.div_ceil(BULOCHKA_EST_TXT_BYTES_PER_HAND).max(1)
    }
}

#[inline]
fn should_prefer_plain_txt(
    txt_len: usize,
    zip_len: usize,
    remaining_budget: Option<u64>,
) -> bool {
    if txt_len == 0 || txt_len > MAX_PLAIN_TXT_UPLOAD_BYTES {
        return false;
    }
    let est_txt = bulochka_est_hands(txt_len, false);
    let est_zip = bulochka_est_hands(zip_len, true);
    est_txt < est_zip
        && (est_zip > BULOCHKA_MAX_UPLOAD_EST_HANDS
            || remaining_budget.is_some_and(|left| est_zip as u64 > left))
}

fn extract_uint_after(text: &str, prefix: &str) -> Option<u64> {
    let idx = text.find(prefix)?;
    let tail = &text[idx + prefix.len()..];
    let mut digits = String::new();
    let mut started = false;
    for ch in tail.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            started = true;
        } else if matches!(ch, ' ' | '\u{00a0}' | '\u{202f}') {
            if started {
                // Allow thousand separators only when immediately followed by another digit.
                continue;
            }
        } else if ch == ',' || ch == '.' {
            if !started {
                return None;
            }
            break;
        } else {
            break;
        }
    }
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u64>().ok()
    }
}

fn format_size_estimate_quota_error(raw_msg: &str, actual_hands: usize) -> Option<String> {
    if !raw_msg.contains("оценка по размеру") || actual_hands == 0 {
        return None;
    }
    let need = extract_uint_after(raw_msg, "около ")?;
    let left = extract_uint_after(raw_msg, "осталось ")?;
    let held = extract_uint_after(raw_msg, "из них около ").unwrap_or(0);
    let available = left.saturating_sub(held);
    if need == 0 || available == 0 || actual_hands as u64 > available || need <= available {
        return None;
    }
    let safe = ((actual_hands as u128 * available as u128) / need as u128)
        .saturating_sub(25)
        .max(1)
        .min(actual_hands.saturating_sub(1).max(1) as u128) as usize;
    Some(format!(
        "Bulochka-h5 отобрала ровно {actual_hands} раздач, но сервер bulochka.gg предварительно оценил размер файла как ~{need} раздач при доступном остатке {available} (реальное списание идёт строго по числу разобранных рук). Отправьте {safe} раздач сейчас и оставшиеся сразу следом."
    ))
}
const DEFAULT_EVAL_MIN_AGE_MINUTES: u64 = 0;
const GLOBAL_STUDY_ASK_SCOPE: &str = "global_study";

#[inline]
pub(crate) fn is_retired_ask_model(id: &str) -> bool {
    matches!(id.trim().to_ascii_lowercase().as_str(), "gemini" | "carbon")
}

#[inline]
pub(crate) fn normalize_ask_model(raw: &str) -> String {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty() || is_retired_ask_model(&norm) {
        DEFAULT_ASK_MODEL.to_string()
    } else {
        norm
    }
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn normalize_study_folder_path(raw: &str) -> String {
    raw.split(['/', '\\'])
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .collect::<Vec<_>>()
        .join("/")
}

fn is_valid_cloud_set_id(set_id: &str) -> bool {
    let s = set_id.trim();
    !s.is_empty()
        && s.len() <= 80
        && s != SINGLE_EVALS_SET_ID
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn validate_and_clean_base_url(raw: &str) -> std::result::Result<String, &'static str> {
    let t = raw.trim().trim_end_matches('/');
    if t.is_empty() || t.contains('@') || t.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err("Разрешён только официальный сервер https://bulochka.gg");
    }
    if t.eq_ignore_ascii_case(DEFAULT_BULOCHKA_BASE_URL) {
        return Ok(DEFAULT_BULOCHKA_BASE_URL.to_string());
    }
    let allow_local = cfg!(any(test, debug_assertions))
        || std::env::var("H2N5_ALLOW_LOCAL_BULOCHKA_URL")
            .ok()
            .as_deref()
            == Some("1");
    if allow_local {
        if let Some(auth) = t
            .strip_prefix("http://")
            .or_else(|| t.get(..7).filter(|s| s.eq_ignore_ascii_case("http://")).map(|_| &t[7..]))
        {
            if !auth.contains(['/', '?', '#']) {
                if let Some((host, port)) = auth.rsplit_once(':') {
                    let host_ok =
                        host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost");
                    let port_ok = !port.is_empty()
                        && port.bytes().all(|b| b.is_ascii_digit())
                        && port.parse::<u16>().is_ok_and(|p| p > 0);
                    if host_ok && port_ok {
                        let canon_host = if host.eq_ignore_ascii_case("localhost") {
                            "localhost"
                        } else {
                            "127.0.0.1"
                        };
                        return Ok(format!("http://{canon_host}:{port}"));
                    }
                }
            }
        }
    }
    Err("Разрешён только официальный сервер https://bulochka.gg")
}

fn clean_base_url(raw: &str) -> String {
    validate_and_clean_base_url(raw).unwrap_or_else(|_| DEFAULT_BULOCHKA_BASE_URL.to_string())
}

fn mask_last4(key: &str) -> Option<String> {
    let trimmed = key.trim();
    if trimmed.len() >= 4 {
        Some(trimmed[trimmed.len() - 4..].to_string())
    } else {
        None
    }
}

fn is_valid_api_key_format(key: &str) -> bool {
    let k = key.trim();
    k.starts_with("vyk_")
        && k.len() >= 20
        && k.len() <= 128
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub(crate) fn sha256_hex(input: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(input);
    let bytes = h.finalize();
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn ensure_install_id(state: &AppState) -> ApiResult<String> {
    let mut cfg = state
        .global_config
        .lock()
        .map_err(|_| ApiError::internal("global config lock poisoned"))?;
    if let Some(existing) = cfg.get_setting(SETTING_BULOCHKA_INSTALL_ID)? {
        let t = existing.trim();
        if t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(t.to_string());
        }
    }
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown-host".to_string());
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".to_string());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seed = format!(
        "h2n5-install-v1:{host}:{user}:{}:{nanos}",
        state.config_path.display()
    );
    let id = sha256_hex(seed.as_bytes());
    cfg.set_setting(SETTING_BULOCHKA_INSTALL_ID, &id)?;
    Ok(id)
}

#[derive(Clone, Debug)]
pub(crate) struct LocalBulochkaConfig {
    pub(crate) api_key: Option<String>,
    pub(crate) base_url: String,
    pub(crate) ask_model: String,
    pub(crate) ask_effort: String,
    pub(crate) show_promo_without_key: bool,
    pub(crate) install_id: String,
}

pub(crate) fn read_local_config(state: &AppState) -> ApiResult<LocalBulochkaConfig> {
    let install_id = ensure_install_id(state)?;
    let cfg = state
        .global_config
        .lock()
        .map_err(|_| ApiError::internal("global config lock poisoned"))?;
    let api_key = cfg
        .get_setting(SETTING_BULOCHKA_API_KEY)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let base_url = cfg
        .get_setting(SETTING_BULOCHKA_BASE_URL)?
        .map(|s| clean_base_url(&s))
        .unwrap_or_else(|| DEFAULT_BULOCHKA_BASE_URL.to_string());
    let ask_model = cfg
        .get_setting(SETTING_BULOCHKA_ASK_MODEL)?
        .map(|s| normalize_ask_model(&s))
        .unwrap_or_else(|| DEFAULT_ASK_MODEL.to_string());
    let ask_effort = cfg
        .get_setting(SETTING_BULOCHKA_ASK_EFFORT)?
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_ASK_EFFORT.to_string());
    let show_promo_without_key = cfg
        .get_setting(SETTING_BULOCHKA_SHOW_PROMO)?
        .map(|s| s.trim() != "0" && !s.trim().eq_ignore_ascii_case("false"))
        .unwrap_or(true);

    Ok(LocalBulochkaConfig {
        api_key,
        base_url,
        ask_model,
        ask_effort,
        show_promo_without_key,
        install_id,
    })
}

// ============================================================================
// Wire & Public DTOs matching the frozen H2N5 <-> bulochka.gg API Contract
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BulochkaPlanDto {
    pub kind: Option<String>,
    pub name: Option<String>,
    pub expires_at: Option<String>,
    #[serde(default)]
    pub renews: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BulochkaTrialDto {
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub ask_models_allowed: Vec<String>,
    #[serde(default)]
    pub eval_left: Option<u64>,
    #[serde(default)]
    pub daily_hands_limit: Option<u64>,
    #[serde(default)]
    pub daily_hands_used: Option<u64>,
    #[serde(default)]
    pub eval_per_hour_limit: Option<u32>,
    #[serde(default)]
    pub neon_reward_status: Option<String>,
    #[serde(default)]
    pub neon_reward_hands_done: Option<u64>,
    #[serde(default)]
    pub neon_reward_hands_need: Option<u64>,
    #[serde(default)]
    pub neon_reward_credits: Option<u32>,
    #[serde(default)]
    pub neon_reward_retry_after_s: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BulochkaAskModelDto {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub label_ru: Option<String>,
    #[serde(default)]
    pub label_en: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub model_label: Option<String>,
    pub credits: u32,
    #[serde(default)]
    pub efforts: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BulochkaLimitsDto {
    pub upload_max_files: u32,
    pub upload_max_file_bytes: u64,
    pub upload_max_hands: u64,
    pub evaluate_price_hands: u32,
    pub evaluate_min_age_minutes: u64,
    pub evaluate_rate_per_minute: u32,
}

impl Default for BulochkaLimitsDto {
    fn default() -> Self {
        Self {
            upload_max_files: 50,
            upload_max_file_bytes: 314_572_800,
            upload_max_hands: 100_000,
            evaluate_price_hands: 20,
            evaluate_min_age_minutes: DEFAULT_EVAL_MIN_AGE_MINUTES,
            evaluate_rate_per_minute: 12,
        }
    }
}

pub(crate) fn default_ask_models() -> Vec<BulochkaAskModelDto> {
    vec![
        BulochkaAskModelDto {
            id: "neon".into(),
            label: "Gemini 4 Neon".into(),
            label_ru: Some("Неоновая".into()),
            label_en: Some("Gemini 4 Neon".into()),
            model: None,
            model_label: None,
            credits: 1,
            efforts: vec!["low".into(), "medium".into(), "high".into()],
        },
        BulochkaAskModelDto {
            id: "astra".into(),
            label: "GPT-6.3 Astra".into(),
            label_ru: Some("Космобулка".into()),
            label_en: Some("GPT-6.3 Astra".into()),
            model: None,
            model_label: None,
            credits: 1,
            efforts: vec!["medium".into(), "high".into(), "xhigh".into()],
        },
        BulochkaAskModelDto {
            id: "sol".into(),
            label: "GPT-6.2 SOL".into(),
            label_ru: Some("Солнечная".into()),
            label_en: Some("GPT-6.2 SOL".into()),
            model: None,
            model_label: None,
            credits: 1,
            efforts: vec!["medium".into(), "high".into(), "xhigh".into()],
        },
        BulochkaAskModelDto {
            id: "k3".into(),
            label: "Kimi K3.1 Pro".into(),
            label_ru: Some("Кимчи".into()),
            label_en: Some("Kimi K3.1 Pro".into()),
            model: None,
            model_label: None,
            credits: 1,
            efforts: vec!["high".into()],
        },
        BulochkaAskModelDto {
            id: "opus".into(),
            label: "Claude Opus 5.5".into(),
            label_ru: Some("Венская".into()),
            label_en: Some("Claude Opus 5.5".into()),
            model: None,
            model_label: None,
            credits: 2,
            efforts: vec!["medium".into(), "high".into(), "xhigh".into()],
        },
        BulochkaAskModelDto {
            id: "fable".into(),
            label: "Claude Fable 5.2".into(),
            label_ru: Some("Фаберже".into()),
            label_en: Some("Claude Fable 5.2".into()),
            model: None,
            model_label: None,
            credits: 3,
            efforts: vec!["medium".into(), "high".into(), "xhigh".into()],
        },
        BulochkaAskModelDto {
            id: "deepseek".into(),
            label: "DeepSeek Flash".into(),
            label_ru: Some("Китайская".into()),
            label_en: Some("DeepSeek Flash".into()),
            model: None,
            model_label: None,
            credits: 1,
            efforts: vec!["high".into(), "max".into()],
        },
    ]
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BulochkaAccountDto {
    pub hands_left: Option<u64>,
    pub hands_held: u64,
    #[serde(default)]
    pub eval_left: Option<u64>,
    pub credits_balance: Option<u64>,
    pub credits_held: u64,
    pub coach_mode: bool,
    pub plan: Option<BulochkaPlanDto>,
    pub trial: Option<BulochkaTrialDto>,
    pub ask_models: Vec<BulochkaAskModelDto>,
    pub limits: BulochkaLimitsDto,
    /// `true` when `/api/v1/me` responded; `false` when using legacy fallback `/api/v1/uploads` + `/players`.
    pub supports_me_endpoint: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct BulochkaStatusDto {
    pub connected: bool,
    pub key_last4: Option<String>,
    pub base_url: String,
    pub ask_model: String,
    pub ask_effort: String,
    pub show_promo_without_key: bool,
    pub account: Option<BulochkaAccountDto>,
    pub remote_error: Option<String>,
    pub keys_url: String,
    pub h2n5_onboard_url: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BulochkaModelVoteDto {
    pub model: String,
    pub fold: f64,
    pub check: f64,
    pub call: f64,
    pub raise: f64,
    pub allin: f64,
    #[serde(default)]
    pub raise_size_pot: Option<f64>,
    #[serde(default)]
    pub bins: Option<Vec<f64>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BulochkaDecisionDto {
    pub street: String,
    pub pot_bb: f64,
    pub to_call_bb: f64,
    pub hero_action: String,
    pub models_consensus: String,
    /// `"<10%"`, `"10-20%"`, or `"ok"`
    pub zone: String,
    #[serde(default)]
    pub hero_dec_index: Option<u32>,
    #[serde(default)]
    pub hero_action_prob_avg: Option<f64>,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub decision: Option<String>,
    #[serde(default)]
    pub tournament_type: Option<String>,
    #[serde(default)]
    pub bounty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agree: Option<bool>,
    #[serde(default, alias = "allinEff", skip_serializing_if = "Option::is_none")]
    pub allin_eff: Option<bool>,
    pub models: Vec<BulochkaModelVoteDto>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BulochkaEvalPayload {
    pub hand_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hero: Option<String>,
    pub source: String,
    #[serde(default)]
    pub model_ver: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stakes: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models_order: Vec<String>,
    #[serde(default)]
    pub flag_key: Option<String>,
    #[serde(default)]
    pub flag_keys: Vec<String>,
    #[serde(default)]
    pub month: Option<String>,
    #[serde(default)]
    pub size_lo: Vec<f64>,
    #[serde(default)]
    pub size_hi: Vec<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_room: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tournament_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tournament_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tournament_buyin: Option<String>,
    pub decisions: Vec<BulochkaDecisionDto>,
}

fn clean_opt_nonempty_str(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn clean_tournament_id_str(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && *s != "0")
        .map(String::from)
}

/// Canonical Hero selector for Bulochka perspective & HH generation:
/// 1. Explicit seated `target_pid` (> 0).
/// 2. Seated `preferred_pids` (prefer `(IS_HERO && hole_len >= 2)` -> `hole_len >= 2` -> `IS_HERO` -> any seated member).
/// 3. Exact case-insensitive `nick_hint` seated in the hand.
/// 4. Seated `IS_HERO` (`hole_len >= 2` first, then `IS_HERO` with hidden cards — NEVER swap Hero out for a villain who showed at showdown!).
/// 5. ONLY if no player has `IS_HERO`: first seated player with `hole_len >= 2`.
/// 6. Optional `players.first()` when `allow_any_seat_fallback` is true.
fn select_bulochka_hero_rec<'a, F>(
    players: &'a [PlayerHandRec],
    target_pid: Option<u64>,
    preferred_pids: Option<&[u64]>,
    nick_hint: Option<&str>,
    resolve_name: F,
    allow_any_seat_fallback: bool,
) -> Option<&'a PlayerHandRec>
where
    F: Fn(u64) -> Option<String>,
{
    if let Some(pid) = target_pid.filter(|&p| p > 0) {
        if let Some(p) = players.iter().find(|p| p.player_id == pid) {
            return Some(p);
        }
    }
    if let Some(pids) = preferred_pids.filter(|s| !s.is_empty()) {
        if let Some(p) = players
            .iter()
            .find(|p| pids.contains(&p.player_id) && (p.preflop_flags & pf_flags::IS_HERO) != 0 && p.hole_len >= 2)
            .or_else(|| players.iter().find(|p| pids.contains(&p.player_id) && p.hole_len >= 2))
            .or_else(|| players.iter().find(|p| pids.contains(&p.player_id) && (p.preflop_flags & pf_flags::IS_HERO) != 0))
            .or_else(|| players.iter().find(|p| pids.contains(&p.player_id)))
        {
            return Some(p);
        }
    }
    if let Some(needle) = nick_hint.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(p) = players.iter().find(|p| {
            resolve_name(p.player_id).is_some_and(|nm| nm.trim().eq_ignore_ascii_case(needle))
        }) {
            return Some(p);
        }
    }
    let has_any_hero = players
        .iter()
        .any(|p| (p.preflop_flags & pf_flags::IS_HERO) != 0);
    if has_any_hero {
        if let Some(p) = players
            .iter()
            .find(|p| (p.preflop_flags & pf_flags::IS_HERO) != 0 && p.hole_len >= 2)
            .or_else(|| {
                players
                    .iter()
                    .find(|p| (p.preflop_flags & pf_flags::IS_HERO) != 0)
            })
        {
            return Some(p);
        }
    } else if let Some(p) = players.iter().find(|p| p.hole_len >= 2) {
        return Some(p);
    }
    if allow_any_seat_fallback {
        players.first()
    } else {
        None
    }
}

fn eval_payload_matches_hero_nick(
    payload: &BulochkaEvalPayload,
    want_nick: Option<&str>,
    allow_hero_alias: bool,
    other_seat_nicks: &[String],
) -> bool {
    let Some(ph) = payload.hero.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return allow_hero_alias;
    };
    bulochka_nick_matches_strict_excluding(ph, want_nick, allow_hero_alias, other_seat_nicks).is_some()
}

fn eval_payload_matches_hero_nick_for_row(
    payload: &BulochkaEvalPayload,
    hero_player_id: u64,
    want_nick: Option<&str>,
    allow_hero_alias: bool,
    other_seat_nicks: &[String],
) -> bool {
    let Some(ph) = payload.hero.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return allow_hero_alias || hero_player_id > 0;
    };
    bulochka_nick_matches_strict_excluding(ph, want_nick, allow_hero_alias, other_seat_nicks)
        .is_some()
}

fn normalize_bulochka_game_format(raw: Option<&str>) -> Option<&'static str> {
    let s = raw?.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if s == "cash_hu" || s == "hu_cash" || s == "cash-hu" {
        return Some("cash_hu");
    }
    if s == "cash" || s == "snap" || s == "zoom" || s == "snap_zoom" {
        return Some("cash");
    }
    if s == "spin" || s == "blast_spin" || s == "spingo" || s == "spin_go" {
        return Some("spin");
    }
    if s == "mtt" || s == "fz" || s == "pko" || s == "myst" || s == "mystery" || s == "sat" || s == "sng" {
        return Some("mtt");
    }
    None
}

fn infer_payload_game_format(ev: &BulochkaEvalPayload) -> Option<&'static str> {
    if let Some(gf) = normalize_bulochka_game_format(ev.game_format.as_deref()) {
        return Some(gf);
    }
    for d in &ev.decisions {
        if let Some(gf) = normalize_bulochka_game_format(d.tournament_type.as_deref()) {
            return Some(gf);
        }
    }
    if ev
        .stakes
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        let is_hu_model = |m: &str| {
            m.eq_ignore_ascii_case("Scalpel")
                || m.eq_ignore_ascii_case("Katana")
                || m.eq_ignore_ascii_case("Kruassan")
        };
        return Some(
            if ev.decisions.iter().any(|d| {
                !d.models.is_empty() && d.models.iter().all(|m| is_hu_model(&m.model))
            }) {
                "cash_hu"
            } else {
                "cash"
            },
        );
    }
    None
}

fn is_payload_cash(ev: &BulochkaEvalPayload) -> bool {
    matches!(infer_payload_game_format(ev), Some("cash" | "cash_hu"))
}

fn infer_currency_from_stakes(stakes: &str) -> (&'static str, &'static str) {
    if stakes.contains('€') {
        ("eur", "€")
    } else if stakes.contains('£') {
        ("gbp", "£")
    } else if stakes.contains('¥') {
        ("cny", "¥")
    } else if stakes.contains('₽') {
        ("rub", "₽")
    } else if stakes.contains('₮') {
        ("usdt", "₮")
    } else if stakes.contains("R$") {
        ("brl", "R$")
    } else {
        ("usd", "$")
    }
}

fn extract_cash_stakes_from_raw(raw_text: &str) -> Option<String> {
    let header = raw_text.trim().lines().find(|l| !l.trim().is_empty())?;
    let (_, _, _, slice) = pd_parsers::parse_blinds_paren_with_slice(header)?;
    let trimmed = slice.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed.split('/').map(str::trim).collect();
    if parts.len() != 2 {
        return None;
    }
    let sym = if trimmed.contains('€') {
        "€"
    } else if trimmed.contains('£') {
        "£"
    } else if trimmed.contains('¥') {
        "¥"
    } else if trimmed.contains('₽') {
        "₽"
    } else if trimmed.contains('₮') {
        "₮"
    } else if trimmed.contains('$') {
        "$"
    } else {
        return None;
    };
    let clean_num = |tok: &str| -> String {
        let stripped = tok
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_start_matches(|c: char| !c.is_ascii_digit() && c != '.');
        if stripped.is_empty() {
            String::new()
        } else {
            format!("{sym}{stripped}")
        }
    };
    let a = clean_num(parts[0]);
    let b = clean_num(parts[1]);
    if a.is_empty() || b.is_empty() {
        None
    } else {
        Some(format!("{a}/{b}"))
    }
}

fn extract_payload_model_ver(payload_json: &str) -> u32 {
    #[derive(Deserialize)]
    struct VerOnly {
        #[serde(default)]
        model_ver: u32,
    }
    serde_json::from_str::<VerOnly>(payload_json).map_or(0, |v| v.model_ver)
}

fn eval_candidate_beats_current(
    cand_source: &str,
    cand_ver: u32,
    cand_updated: i64,
    cur_source: &str,
    cur_ver: u32,
    cur_updated: i64,
) -> bool {
    let cand_is_eval = cand_source == "evaluate";
    let cur_is_eval = cur_source == "evaluate";
    if cand_is_eval != cur_is_eval {
        return cand_is_eval;
    }
    if cand_ver != cur_ver {
        return cand_ver > cur_ver;
    }
    cand_updated > cur_updated
}

#[inline]
fn normalize_eval_action_key(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fold" => "fold",
        "check" => "check",
        "call" => "call",
        "raise" | "bet" | "raise/bet" | "bet/raise" => "raise",
        "allin" | "all-in" | "all_in" => "allin",
        _ => "check",
    }
}

pub(crate) fn compute_decision_consensus_rust(
    d: &BulochkaDecisionDto,
) -> (bool, String, Vec<(String, String, f64)>) {
    if d.models.is_empty() {
        return (
            d.agree == Some(false),
            normalize_eval_action_key(&d.models_consensus).to_string(),
            Vec::new(),
        );
    }
    let actions = ["fold", "check", "call", "raise", "allin"];
    let mut tops: Vec<(String, String, f64)> = Vec::with_capacity(d.models.len());
    let mut counts: [usize; 5] = [0; 5];
    let mut sums: [f64; 5] = [0.0; 5];
    for m in &d.models {
        let probs = [m.fold, m.check, m.call, m.raise, m.allin];
        sums[0] += m.fold;
        sums[1] += m.check;
        sums[2] += m.call;
        sums[3] += m.raise;
        sums[4] += m.allin;
        let mut best_i = 0usize;
        let mut best_p = probs[0];
        for i in 1..5 {
            if probs[i] > best_p {
                best_p = probs[i];
                best_i = i;
            }
        }
        counts[best_i] += 1;
        tops.push((m.model.clone(), actions[best_i].to_string(), best_p));
    }
    let unique_count = counts.iter().filter(|&&c| c > 0).count();
    let is_split = d.agree == Some(false) || unique_count > 1;
    let majority_idx = counts.iter().position(|&c| c >= 2);
    let cons_idx = majority_idx.unwrap_or_else(|| {
        let mut bi = 0usize;
        for i in 1..5 {
            if sums[i] > sums[bi] {
                bi = i;
            }
        }
        bi
    });
    (is_split, actions[cons_idx].to_string(), tops)
}

const DB_SETTING_BULOCHKA_CABINET_STATE: &str = "bulochka_cabinet_state";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BulochkaCabinetState {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub school_auto_upload: bool,
    #[serde(default)]
    pub total_hands: u64,
    #[serde(default)]
    pub first_day: Option<String>,
    #[serde(default)]
    pub last_day: Option<String>,
    #[serde(default)]
    pub last_hand_at_ms: Option<i64>,
    #[serde(default)]
    pub days: BTreeMap<String, u64>,
    #[serde(default)]
    pub month_versions: HashMap<String, String>,
    #[serde(default)]
    pub synced_mistakes_total: u64,
    #[serde(default)]
    pub last_synced_at: i64,
    #[serde(default)]
    pub supports_cabinet_api: bool,
    #[serde(default)]
    pub key_last4: Option<String>,
    #[serde(default)]
    pub player_scope: Option<String>,
    #[serde(default)]
    pub matched_hero_pids: Vec<u64>,
    #[serde(default)]
    pub matched_hero_nicks: Vec<String>,
}

pub(crate) fn is_active_upload_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "uploading" | "queued" | "running" | "processing"
    )
}

fn cabinet_matches_scope(
    cab: &BulochkaCabinetState,
    key_last4: Option<&str>,
    player_scope: Option<&str>,
) -> bool {
    if let Some(saved_k) = cab.key_last4.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if key_last4 != Some(saved_k) {
            return false;
        }
    }
    let saved_p = cab
        .player_scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cur_p = player_scope.map(str::trim).filter(|s| !s.is_empty());
    match (saved_p, cur_p) {
        (None, None) => true,
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

/// Returns whether the currently selected subject belongs to the synced `bulochka.gg` cabinet owner
/// (or student when coach scope matches). On synced cabinets with known hero identity, foreign mining
/// opponents always return `false` so cabinet dates never suppress spot/player hands.
fn subject_matches_cabinet_owner(
    db: &Database,
    cab: &BulochkaCabinetState,
    hero_pids: &[u64],
    hero_nick: Option<&str>,
) -> bool {
    let mut effective_pids: HashSet<u64> = cab.matched_hero_pids.iter().copied().collect();
    let mut effective_nicks_lower: HashSet<String> = cab
        .matched_hero_nicks
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    // Legacy v5.0.30 backfill: recover owner hero IDs from previously synced non-evaluate eval rows.
    if effective_pids.is_empty()
        && effective_nicks_lower.is_empty()
        && cab.last_synced_at > 0
        && cab.synced_mistakes_total > 0
    {
        if let Ok((_, rows)) =
            db.list_bulochka_hand_evals_for_players(None, Some("all"), None, None, false, false, 200, 0)
        {
            for r in rows {
                if r.hero_player_id > 0 && r.source != "evaluate" {
                    effective_pids.insert(r.hero_player_id);
                    if let Some((_, nm)) = db.player_name_owned(r.hero_player_id) {
                        let lc = nm.trim().to_ascii_lowercase();
                        if !lc.is_empty() {
                            effective_nicks_lower.insert(lc);
                        }
                    }
                }
            }
        }
    }

    if !effective_pids.is_empty() || !effective_nicks_lower.is_empty() {
        for &pid in hero_pids {
            if effective_pids.contains(&pid) {
                return true;
            }
        }
        let target_lc = cab.target.trim().to_ascii_lowercase();
        let label_lc = cab.label.trim().to_ascii_lowercase();
        let mut subject_nicks_lc: Vec<String> = Vec::new();
        if let Some(hn) = hero_nick.map(str::trim).filter(|s| !s.is_empty()) {
            subject_nicks_lc.push(hn.to_ascii_lowercase());
        }
        for &pid in hero_pids {
            if let Some((_, nm)) = db.player_name_owned(pid) {
                let lc = nm.trim().to_ascii_lowercase();
                if !lc.is_empty() {
                    subject_nicks_lc.push(lc);
                }
            }
        }
        for sn in subject_nicks_lc {
            if effective_nicks_lower.contains(&sn)
                || (!target_lc.is_empty() && sn == target_lc)
                || (!label_lc.is_empty() && sn == label_lc)
            {
                return true;
            }
        }
        return false;
    }

    // Unsynced or zero-mistake cabinet: stay provisionally true so pre-sync school guard holds
    // on own Hero while post-scan `is_mining_sample` rejects foreign mining players.
    true
}

/// Format UTC unix timestamp into MSK calendar day `"YYYY-MM-DD"`, matching `bulochka.gg` `dayOf(o)` (`UTC+3`).
fn day_msk_from_utc_secs(ts_utc: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts_utc.saturating_add(3 * 3600), 0)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// Format UTC unix timestamp into MSK calendar month `"YYYY-MM"`, matching `bulochka.gg` `vy_marks.month`.
fn month_msk_from_utc_secs(ts_utc: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts_utc.saturating_add(3 * 3600), 0)
        .map(|d| d.format("%Y-%m").to_string())
        .unwrap_or_default()
}

/// Returns `true` if a local hand played at `ts_utc` is already covered by a previously synced
/// `bulochka.gg` cabinet day (school auto-upload or prior web upload), preventing accidental
/// double-upload and double quota charge without falsely blocking days where only a partial batch
/// (e.g. H2N5 upload chunks or a spot analysis batch) was uploaded.
fn is_hand_covered_by_cabinet(
    cab: &BulochkaCabinetState,
    ts_utc: i64,
    db_sent_total: u64,
    db_sent_on_day: u64,
    unsent_local_on_day: Option<u64>,
) -> bool {
    if cab.days.is_empty() && cab.last_hand_at_ms.is_none() {
        return false;
    }
    let cab_effective_total = cab.total_hands.max(cab.days.values().copied().sum::<u64>());
    if cab_effective_total > 0 && db_sent_total >= cab_effective_total {
        return false;
    }
    let day = day_msk_from_utc_secs(ts_utc);
    let Some(&day_cab_count) = cab.days.get(&day).filter(|&&n| n > 0) else {
        return false;
    };
    let external_on_day = day_cab_count.saturating_sub(db_sent_on_day);
    if external_on_day == 0 {
        return false;
    }
    if let Some(last_ms) = cab.last_hand_at_ms {
        if cab.last_day.as_deref() == Some(day.as_str())
            && ts_utc.saturating_mul(1000) > last_ms
        {
            return false;
        }
    }
    if !cab.school_auto_upload {
        if let Some(local_unsent) = unsent_local_on_day {
            let covered_enough = local_unsent <= external_on_day.saturating_add(5)
                || external_on_day.saturating_mul(100) >= local_unsent.saturating_mul(80);
            if !covered_enough {
                return false;
            }
        }
    }
    true
}

fn load_cabinet_state(db: &Database) -> Option<BulochkaCabinetState> {
    let raw = db.get_db_setting(DB_SETTING_BULOCHKA_CABINET_STATE).ok()??;
    serde_json::from_str::<BulochkaCabinetState>(&raw).ok()
}

fn load_cabinet_state_for_scope(
    db: &Database,
    key_last4: Option<&str>,
    player_scope: Option<&str>,
) -> Option<BulochkaCabinetState> {
    let st = load_cabinet_state(db)?;
    if cabinet_matches_scope(&st, key_last4, player_scope) {
        Some(st)
    } else {
        None
    }
}

fn save_cabinet_state(db: &Database, st: &BulochkaCabinetState) -> ApiResult<()> {
    let json = serde_json::to_string(st)?;
    db.set_db_setting(DB_SETTING_BULOCHKA_CABINET_STATE, &json)?;
    Ok(())
}

pub(crate) const UPLOAD_SCOPE_STATE_KEY: &str = "__upload_scope__";

pub(crate) fn cabinet_scope_key(base_url: &str, api_key: &str, player_scope: Option<&str>) -> String {
    let url = clean_base_url(base_url);
    let key_hash = sha256_hex(api_key.trim().as_bytes());
    let ps = player_scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    format!("{url}|{}|{ps}", &key_hash[..16.min(key_hash.len())])
}

pub(crate) fn cabinet_scope_key_from_state(
    state: &AppState,
    player_scope: Option<&str>,
) -> ApiResult<Option<String>> {
    let local = read_local_config(state)?;
    let Some(api_key) = local.api_key else {
        return Ok(None);
    };
    Ok(Some(cabinet_scope_key(
        &local.base_url,
        &api_key,
        player_scope,
    )))
}

fn active_db_opt(
    state: &AppState,
) -> Option<(std::path::PathBuf, Arc<std::sync::RwLock<Database>>)> {
    let mgr = state.db_mgr.read().ok()?;
    let active = mgr.active_path.as_ref()?;
    let db = mgr.databases.get(active).cloned()?;
    Some((active.clone(), db))
}

fn load_cabinet_state_global(
    state: &AppState,
    player_scope: Option<&str>,
) -> Option<BulochkaCabinetState> {
    let scope_key = cabinet_scope_key_from_state(state, player_scope).ok()??;
    let raw = state
        .bulochka_cabinet
        .lock()
        .ok()?
        .get_cabinet_state_json(&scope_key)
        .ok()??;
    serde_json::from_str::<BulochkaCabinetState>(&raw).ok()
}

fn save_cabinet_state_global(
    state: &AppState,
    player_scope: Option<&str>,
    st: &BulochkaCabinetState,
) -> ApiResult<()> {
    let Some(scope_key) = cabinet_scope_key_from_state(state, player_scope)? else {
        return Ok(());
    };
    let json = serde_json::to_string(st)?;
    let store = state
        .bulochka_cabinet
        .lock()
        .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
    store.save_cabinet_state_json(&scope_key, &json)?;
    Ok(())
}

fn join_cards(bytes: &[u8], max_len: usize) -> String {
    bytes
        .iter()
        .take(max_len)
        .filter_map(|&b| {
            let c = Card(b);
            c.is_valid().then(|| c.to_string())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Clone, Debug, Default)]
struct HandSnapshot {
    eval_key: String,
    dedup_key: u64,
    room_hand_id: String,
    room: String,
    hero_nick: String,
    position: String,
    hole_cards: String,
    board_cards: String,
    timestamp_utc: i64,
    net_bb: f64,
    raw_text: String,
}

pub fn normalize_study_db_path_key(path: &Path) -> String {
    let norm = AppState::normalize_db_path(path);
    let s = strip_windows_unc_prefix_str(&norm.display().to_string());
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s
    }
}

fn build_hand_snapshot_from_stored<F>(
    stored: &StoredHand,
    hero_player_id: u64,
    fallback_hero_nick: Option<&str>,
    fallback_room_hand_id: Option<&str>,
    source_db_key: &str,
    include_raw_text: bool,
    resolve_name: F,
) -> HandSnapshot
where
    F: Fn(u64) -> Option<String>,
{
    let h = &stored.hand;
    let nick_needle = fallback_hero_nick
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let hero_rec = select_bulochka_hero_rec(
        &stored.players,
        (hero_player_id > 0).then_some(hero_player_id),
        None,
        nick_needle,
        &resolve_name,
        true,
    );

    let eff_pid = hero_rec.map_or(hero_player_id, |p| p.player_id);
    let hero_nick = hero_rec
        .and_then(|p| resolve_name(p.player_id))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| nick_needle.map(String::from))
        .unwrap_or_else(|| "Hero".to_string());

    let room = Room::from_u8(h.room_id).as_str().to_string();
    let position = hero_rec
        .map(|p| Position::from_u8(canonical_table_position(h, p)).as_str().to_string())
        .unwrap_or_default();
    let hole_cards = hero_rec
        .map(|p| join_cards(&p.hole_cards, p.hole_len as usize))
        .unwrap_or_default();
    let board_cards = join_cards(&h.boards[..5], h.board_lens[0] as usize);
    let net_bb = hero_rec.map_or(0.0, |p| (p.net_units as f64) / (h.bb_units.max(1) as f64));

    let raw_text = if !include_raw_text {
        String::new()
    } else if !stored.raw_text.trim().is_empty() {
        stored.raw_text.clone()
    } else {
        format_hand_as_ps_tournament_utc_with_names(stored, eff_pid, &resolve_name)
            .map(|(_, _, hh)| hh)
            .unwrap_or_default()
    };

    let room_hand_id = extract_room_hand_id_from_raw(&stored.raw_text)
        .or_else(|| extract_room_hand_id_from_raw(&raw_text))
        .or_else(|| {
            fallback_room_hand_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
        .unwrap_or_default();
    let dedup_key = h.dedup_key;
    let eval_key = compute_global_eval_key(
        dedup_key,
        &room_hand_id,
        &hero_nick,
        source_db_key,
        h.hand_uid,
        eff_pid,
    );

    HandSnapshot {
        eval_key,
        dedup_key,
        room_hand_id,
        room,
        hero_nick,
        position,
        hole_cards,
        board_cards,
        timestamp_utc: h.timestamp_utc,
        net_bb,
        raw_text,
    }
}

fn build_global_eval_record(
    rec: &BulochkaHandEvalRecord,
    snap: &HandSnapshot,
    source_db_key: &str,
) -> BulochkaGlobalEvalRecord {
    BulochkaGlobalEvalRecord {
        eval_key: snap.eval_key.clone(),
        dedup_key: snap.dedup_key,
        room_hand_id: snap.room_hand_id.clone(),
        room: snap.room.clone(),
        hero_nick: snap.hero_nick.clone(),
        position: snap.position.clone(),
        hole_cards: snap.hole_cards.clone(),
        board_cards: snap.board_cards.clone(),
        timestamp_utc: snap.timestamp_utc,
        net_bb: snap.net_bb,
        source: rec.source.clone(),
        worst_zone: rec.worst_zone.clone(),
        primary_topic: rec.primary_topic.clone(),
        primary_street: rec.primary_street.clone(),
        hero_dec_index: rec.hero_dec_index,
        min_hero_prob: rec.min_hero_prob,
        reviewed: rec.reviewed,
        starred: rec.starred,
        payload_json: rec.payload_json.clone(),
        raw_text: snap.raw_text.clone(),
        source_db_path: source_db_key.to_string(),
        source_hand_uid: rec.hand_uid,
        source_hero_pid: rec.hero_player_id,
        updated_at: rec.updated_at,
    }
}

fn global_eval_to_local_record(
    rec: &BulochkaGlobalEvalRecord,
    hand_uid: u64,
    hero_player_id: u64,
) -> BulochkaHandEvalRecord {
    BulochkaHandEvalRecord {
        hand_uid,
        hero_player_id,
        source: rec.source.clone(),
        worst_zone: rec.worst_zone.clone(),
        primary_topic: rec.primary_topic.clone(),
        primary_street: rec.primary_street.clone(),
        hero_dec_index: rec.hero_dec_index,
        min_hero_prob: rec.min_hero_prob,
        reviewed: rec.reviewed,
        starred: rec.starred,
        payload_json: rec.payload_json.clone(),
        updated_at: rec.updated_at,
    }
}

fn cabinet_mistake_to_local_record(
    rec: &BulochkaCabinetMistakeRecord,
    hand_uid: u64,
    hero_player_id: u64,
) -> BulochkaHandEvalRecord {
    BulochkaHandEvalRecord {
        hand_uid,
        hero_player_id,
        source: "vychitka".to_string(),
        worst_zone: rec.worst_zone.clone(),
        primary_topic: rec.primary_topic.clone(),
        primary_street: rec.primary_street.clone(),
        hero_dec_index: rec.hero_dec_index,
        min_hero_prob: rec.min_hero_prob,
        reviewed: rec.reviewed,
        starred: rec.starred,
        payload_json: rec.payload_json.clone(),
        updated_at: rec.updated_at,
    }
}

fn cabinet_ask_to_local_record(
    rec: &BulochkaCabinetAskRecord,
    hand_uid: u64,
    hero_player_id: u64,
) -> BulochkaHandAskRecord {
    BulochkaHandAskRecord {
        ask_id: rec.ask_id.clone(),
        hand_uid,
        hero_player_id,
        thread_id: rec.thread_id.clone(),
        model: rec.model.clone(),
        effort: rec.effort.clone(),
        prompt_text: rec.prompt_text.clone(),
        status: rec.status.clone(),
        answer_md: rec.answer_md.clone(),
        answered_by: rec.answered_by.clone(),
        price_credits: rec.price_credits,
        error_text: rec.error_text.clone(),
        created_at: rec.created_at,
        updated_at: rec.updated_at,
    }
}

fn ask_status_rank(status: &str) -> u8 {
    match status {
        "done" => 3,
        "refused" => 2,
        "error" => 1,
        _ => 0,
    }
}

fn merge_asks_dedup(
    primary: Vec<BulochkaHandAskRecord>,
    secondary: Vec<BulochkaHandAskRecord>,
) -> Vec<BulochkaHandAskRecord> {
    let mut by_id: HashMap<String, BulochkaHandAskRecord> =
        HashMap::with_capacity(primary.len() + secondary.len());
    for rec in primary.into_iter().chain(secondary.into_iter()) {
        if rec.ask_id.trim().is_empty() {
            continue;
        }
        match by_id.get_mut(&rec.ask_id) {
            None => {
                by_id.insert(rec.ask_id.clone(), rec);
            }
            Some(cur) => {
                let incoming_wins = (
                    ask_status_rank(&rec.status),
                    rec.updated_at,
                    u8::from(!rec.answer_md.trim().is_empty()),
                ) > (
                    ask_status_rank(&cur.status),
                    cur.updated_at,
                    u8::from(!cur.answer_md.trim().is_empty()),
                );
                if incoming_wins {
                    let keep_prompt = rec.prompt_text.trim().is_empty() && !cur.prompt_text.trim().is_empty();
                    let keep_thread = rec.thread_id.trim().is_empty() && !cur.thread_id.trim().is_empty();
                    let keep_uid = rec.hand_uid == 0 && cur.hand_uid > 0;
                    let keep_pid = rec.hero_player_id == 0 && cur.hero_player_id > 0;
                    let saved_prompt = if keep_prompt { cur.prompt_text.clone() } else { rec.prompt_text.clone() };
                    let saved_thread = if keep_thread { cur.thread_id.clone() } else { rec.thread_id.clone() };
                    let saved_uid = if keep_uid { cur.hand_uid } else { rec.hand_uid };
                    let saved_pid = if keep_pid { cur.hero_player_id } else { rec.hero_player_id };
                    *cur = rec;
                    cur.prompt_text = saved_prompt;
                    cur.thread_id = saved_thread;
                    cur.hand_uid = saved_uid;
                    cur.hero_player_id = saved_pid;
                } else {
                    if cur.prompt_text.trim().is_empty() && !rec.prompt_text.trim().is_empty() {
                        cur.prompt_text = rec.prompt_text;
                    }
                    if cur.thread_id.trim().is_empty() && !rec.thread_id.trim().is_empty() {
                        cur.thread_id = rec.thread_id;
                    }
                    if cur.hand_uid == 0 && rec.hand_uid > 0 {
                        cur.hand_uid = rec.hand_uid;
                    }
                    if cur.hero_player_id == 0 && rec.hero_player_id > 0 {
                        cur.hero_player_id = rec.hero_player_id;
                    }
                }
            }
        }
    }
    let mut out: Vec<BulochkaHandAskRecord> = by_id.into_values().collect();
    out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.ask_id.cmp(&b.ask_id)));
    out
}

fn collect_candidate_dedups(
    raw_dedup: u64,
    room_hint: Option<&str>,
    raw_room_hand_id: Option<&str>,
) -> Vec<u64> {
    let mut out = Vec::with_capacity(4);
    if raw_dedup != 0 {
        out.push(raw_dedup);
    }
    if let Some(rid) = raw_room_hand_id.map(str::trim).filter(|s| !s.is_empty()) {
        for dk in candidate_dedup_keys_for_remote_hand(room_hint, rid) {
            if dk != 0 && !out.contains(&dk) {
                out.push(dk);
            }
        }
    }
    out
}

fn compute_local_hand_ask_link(
    db: &Database,
    stored: &StoredHand,
    hero_pid: u64,
    db_path_key: &str,
) -> (String, u64, String, String) {
    let hero_nick = if hero_pid > 0 {
        db.player_name_owned(hero_pid)
            .map(|(_, n)| n.trim().to_string())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let room_hand_id = extract_room_hand_id_from_raw(&stored.raw_text).unwrap_or_default();
    let dedup_key = stored.hand.dedup_key;
    let eval_key = compute_global_eval_key(
        dedup_key,
        &room_hand_id,
        &hero_nick,
        db_path_key,
        stored.hand.hand_uid,
        hero_pid,
    );
    (eval_key, dedup_key, room_hand_id, hero_nick)
}

pub(crate) fn collect_other_seat_nicks<F>(
    players: &[PlayerHandRec],
    hero_pid: u64,
    want_nick: Option<&str>,
    mut resolve_name: F,
) -> Vec<String>
where
    F: FnMut(u64) -> Option<String>,
{
    let want = want_nick.map(str::trim).filter(|s| !s.is_empty());
    let mut out: Vec<String> = Vec::new();
    for p in players {
        if hero_pid > 0 && p.player_id == hero_pid {
            continue;
        }
        let Some(raw) = resolve_name(p.player_id) else {
            continue;
        };
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        if want.is_some_and(|w| w.eq_ignore_ascii_case(t)) {
            continue;
        }
        if !out.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            out.push(t.to_string());
        }
    }
    out
}

pub(crate) fn bulochka_nick_matches_strict(
    row_nick: &str,
    want_nick: Option<&str>,
    allow_hero_alias: bool,
) -> Option<u8> {
    let row_hn = row_nick.trim();
    match want_nick.map(str::trim).filter(|s| !s.is_empty()) {
        Some(w) if row_hn.eq_ignore_ascii_case(w) => Some(0),
        Some(w)
            if allow_hero_alias
                && (w.eq_ignore_ascii_case("Hero") || row_hn.eq_ignore_ascii_case("Hero")) =>
        {
            Some(1)
        }
        Some(_) if row_hn.is_empty() && allow_hero_alias => Some(2),
        Some(_) => None,
        None => Some(if row_hn.is_empty() { 2 } else { 1 }),
    }
}

pub(crate) fn bulochka_nick_matches_strict_excluding(
    row_nick: &str,
    want_nick: Option<&str>,
    allow_hero_alias: bool,
    other_seat_nicks: &[String],
) -> Option<u8> {
    let row_hn = row_nick.trim();
    if let Some(w) = want_nick.map(str::trim).filter(|s| !s.is_empty()) {
        if row_hn.eq_ignore_ascii_case(w) {
            return Some(0);
        }
    }
    if !row_hn.is_empty()
        && other_seat_nicks
            .iter()
            .any(|s| s.trim().eq_ignore_ascii_case(row_hn))
    {
        return None;
    }
    bulochka_nick_matches_strict(row_nick, want_nick, allow_hero_alias)
}

pub fn migrate_live_db_study_data_if_needed(
    state: &AppState,
    db: &Database,
    db_path: &Path,
) -> ApiResult<(usize, usize)> {
    let db_key = normalize_study_db_path_key(db_path);
    {
        let store = state
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        if store.is_legacy_study_db_migrated(&db_key)? {
            return Ok((0, 0));
        }
    }

    let sets = db.list_bulochka_study_sets(500)?;
    let single_evals = db.list_bulochka_single_eval_hands(None, 5_000)?;
    let mut set_hands_map: HashMap<String, Vec<BulochkaStudySetHandRecord>> = HashMap::new();
    let mut ref_uids: HashSet<u64> = HashSet::new();
    for s in &sets {
        let rows = db.list_bulochka_study_set_hands(&s.set_id)?;
        for r in &rows {
            ref_uids.insert(r.hand_uid);
        }
        set_hands_map.insert(s.set_id.clone(), rows);
    }

    let mut eval_map: HashMap<(u64, u64), BulochkaHandEvalRecord> = HashMap::new();
    for ev in single_evals {
        eval_map.insert((ev.hand_uid, ev.hero_player_id), ev);
    }
    if !ref_uids.is_empty() {
        let ref_vec: Vec<u64> = ref_uids.iter().copied().collect();
        let ref_evals = db.get_bulochka_hand_evals_for_uids(&ref_vec, None)?;
        for (_, ev) in ref_evals {
            eval_map.entry((ev.hand_uid, ev.hero_player_id)).or_insert(ev);
        }
    }

    if sets.is_empty() && eval_map.is_empty() {
        let store = state
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        store.mark_legacy_study_db_migrated(&db_key, 0, 0)?;
        return Ok((0, 0));
    }

    let mut all_eval_uids: HashSet<u64> = ref_uids;
    for &(uid, _) in eval_map.keys() {
        all_eval_uids.insert(uid);
    }
    let mut stored_cache: HashMap<u64, StoredHand> = HashMap::new();
    for uid in all_eval_uids {
        if let Ok(Some(st)) = db.get_hand_by_uid(uid) {
            stored_cache.insert(uid, st);
        }
    }

    let resolve_name = |pid: u64| db.player_name_owned(pid).map(|(_, n)| n.to_string());
    let mut snap_cache: HashMap<(u64, u64, bool), HandSnapshot> = HashMap::new();
    let mut get_snap = |uid: u64, pid: u64, room_hid: Option<&str>, include_raw: bool| -> HandSnapshot {
        if let Some(s) = snap_cache.get(&(uid, pid, include_raw)) {
            return s.clone();
        }
        let snap = if let Some(stored) = stored_cache.get(&uid) {
            build_hand_snapshot_from_stored(
                stored,
                pid,
                None,
                room_hid,
                &db_key,
                include_raw,
                resolve_name,
            )
        } else {
            let hn = if pid > 0 {
                resolve_name(pid).unwrap_or_default()
            } else {
                String::new()
            };
            let rid = room_hid.unwrap_or("").trim().to_string();
            HandSnapshot {
                eval_key: compute_global_eval_key(0, &rid, &hn, &db_key, uid, pid),
                dedup_key: 0,
                room_hand_id: rid,
                hero_nick: hn,
                ..Default::default()
            }
        };
        snap_cache.insert((uid, pid, include_raw), snap.clone());
        snap
    };

    let mut global_evals: Vec<BulochkaGlobalEvalRecord> = Vec::with_capacity(eval_map.len());
    for (_, ev) in &eval_map {
        let parsed_hid = serde_json::from_str::<BulochkaEvalPayload>(&ev.payload_json)
            .ok()
            .map(|p| p.hand_id);
        let snap = get_snap(ev.hand_uid, ev.hero_player_id, parsed_hid.as_deref(), true);
        global_evals.push(build_global_eval_record(ev, &snap, &db_key));
    }

    let mut global_sets_hands: Vec<(BulochkaStudySetRecord, Vec<BulochkaGlobalStudySetHandRecord>)> =
        Vec::with_capacity(sets.len());
    for s in &sets {
        let rows = set_hands_map.get(&s.set_id).map(Vec::as_slice).unwrap_or(&[]);
        let include_raw = s.mode == "study_all" || rows.len() <= 1_000;
        let mut g_rows = Vec::with_capacity(rows.len());
        for hr in rows {
            let snap = get_snap(hr.hand_uid, hr.hero_player_id, None, include_raw);
            g_rows.push(BulochkaGlobalStudySetHandRecord {
                set_id: hr.set_id.clone(),
                ord: hr.ord,
                eval_key: snap.eval_key,
                hand_uid: hr.hand_uid,
                hero_player_id: hr.hero_player_id,
                dedup_key: snap.dedup_key,
                room_hand_id: snap.room_hand_id,
                room: snap.room,
                hero_nick: snap.hero_nick,
                position: snap.position,
                hole_cards: snap.hole_cards,
                board_cards: snap.board_cards,
                timestamp_utc: snap.timestamp_utc,
                net_bb: snap.net_bb,
                raw_text: snap.raw_text,
                status: hr.status.clone(),
                error_text: hr.error_text.clone(),
            });
        }
        global_sets_hands.push((s.clone(), g_rows));
    }

    let mut store = state
        .bulochka_cabinet
        .lock()
        .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
    if !store.is_legacy_study_db_migrated(&db_key)? {
        let evals_cnt = store.upsert_global_hand_evals(&global_evals)?;
        for (set_rec, hand_rows) in &global_sets_hands {
            store.upsert_global_study_set(set_rec, &db_key)?;
            store.replace_global_study_set_hands(&set_rec.set_id, hand_rows)?;
        }
        store.mark_legacy_study_db_migrated(&db_key, global_sets_hands.len(), evals_cnt)?;
        return Ok((global_sets_hands.len(), evals_cnt));
    }
    Ok((0, 0))
}

pub fn migrate_inactive_db_study_data_if_needed(
    state: &AppState,
    db_path: &Path,
) -> ApiResult<(usize, usize)> {
    let db_key = normalize_study_db_path_key(db_path);
    {
        let store = state
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        if store.is_legacy_study_db_migrated(&db_key)? {
            return Ok((0, 0));
        }
    }
    if !db_path.join("meta.sqlite").is_file() || !db_path.join("manifest.json").is_file() {
        return Ok((0, 0));
    }
    let Some(mut legacy) = read_legacy_study_data_from_inactive_db(db_path)? else {
        let store = state
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        store.mark_legacy_study_db_migrated(&db_key, 0, 0)?;
        return Ok((0, 0));
    };

    let mut uid_set: HashSet<u64> = HashSet::new();
    for ev in &legacy.evals {
        uid_set.insert(ev.hand_uid);
    }
    for rows in legacy.set_hands.values() {
        for r in rows {
            uid_set.insert(r.hand_uid);
        }
    }
    let uids: Vec<u64> = uid_set.into_iter().collect();
    let stored_map = Database::extract_hands_from_inactive_db(db_path, &uids).unwrap_or_default();

    let mut missing_pids: Vec<u64> = Vec::new();
    for st in stored_map.values() {
        for p in &st.players {
            if p.player_id > 0 && !legacy.player_names.contains_key(&p.player_id) {
                missing_pids.push(p.player_id);
            }
        }
    }
    if !missing_pids.is_empty() {
        if let Ok(extra_names) = read_player_names_from_inactive_db(db_path, &missing_pids) {
            legacy.player_names.extend(extra_names);
        }
    }

    let resolve_name = |pid: u64| legacy.player_names.get(&pid).cloned();
    let mut snap_cache: HashMap<(u64, u64, bool), HandSnapshot> = HashMap::new();
    let mut get_snap = |uid: u64, pid: u64, room_hid: Option<&str>, include_raw: bool| -> HandSnapshot {
        if let Some(s) = snap_cache.get(&(uid, pid, include_raw)) {
            return s.clone();
        }
        let snap = if let Some(stored) = stored_map.get(&uid) {
            build_hand_snapshot_from_stored(
                stored,
                pid,
                None,
                room_hid,
                &db_key,
                include_raw,
                resolve_name,
            )
        } else {
            let hn = if pid > 0 {
                resolve_name(pid).unwrap_or_default()
            } else {
                String::new()
            };
            let rid = room_hid.unwrap_or("").trim().to_string();
            HandSnapshot {
                eval_key: compute_global_eval_key(0, &rid, &hn, &db_key, uid, pid),
                dedup_key: 0,
                room_hand_id: rid,
                hero_nick: hn,
                ..Default::default()
            }
        };
        snap_cache.insert((uid, pid, include_raw), snap.clone());
        snap
    };

    let mut global_evals: Vec<BulochkaGlobalEvalRecord> = Vec::with_capacity(legacy.evals.len());
    for ev in &legacy.evals {
        let parsed_hid = serde_json::from_str::<BulochkaEvalPayload>(&ev.payload_json)
            .ok()
            .map(|p| p.hand_id);
        let snap = get_snap(ev.hand_uid, ev.hero_player_id, parsed_hid.as_deref(), true);
        global_evals.push(build_global_eval_record(ev, &snap, &db_key));
    }

    let mut global_sets_hands: Vec<(BulochkaStudySetRecord, Vec<BulochkaGlobalStudySetHandRecord>)> =
        Vec::with_capacity(legacy.sets.len());
    for s in &legacy.sets {
        let rows = legacy.set_hands.get(&s.set_id).map(Vec::as_slice).unwrap_or(&[]);
        let include_raw = s.mode == "study_all" || rows.len() <= 1_000;
        let mut g_rows = Vec::with_capacity(rows.len());
        for hr in rows {
            let snap = get_snap(hr.hand_uid, hr.hero_player_id, None, include_raw);
            g_rows.push(BulochkaGlobalStudySetHandRecord {
                set_id: hr.set_id.clone(),
                ord: hr.ord,
                eval_key: snap.eval_key,
                hand_uid: hr.hand_uid,
                hero_player_id: hr.hero_player_id,
                dedup_key: snap.dedup_key,
                room_hand_id: snap.room_hand_id,
                room: snap.room,
                hero_nick: snap.hero_nick,
                position: snap.position,
                hole_cards: snap.hole_cards,
                board_cards: snap.board_cards,
                timestamp_utc: snap.timestamp_utc,
                net_bb: snap.net_bb,
                raw_text: snap.raw_text,
                status: hr.status.clone(),
                error_text: hr.error_text.clone(),
            });
        }
        global_sets_hands.push((s.clone(), g_rows));
    }

    let mut store = state
        .bulochka_cabinet
        .lock()
        .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
    if !store.is_legacy_study_db_migrated(&db_key)? {
        let evals_cnt = store.upsert_global_hand_evals(&global_evals)?;
        for (set_rec, hand_rows) in &global_sets_hands {
            store.upsert_global_study_set(set_rec, &db_key)?;
            store.replace_global_study_set_hands(&set_rec.set_id, hand_rows)?;
        }
        store.mark_legacy_study_db_migrated(&db_key, global_sets_hands.len(), evals_cnt)?;
        return Ok((global_sets_hands.len(), evals_cnt));
    }
    Ok((0, 0))
}

pub fn ensure_all_known_study_dbs_migrated(state: &AppState) {
    if state.legacy_study_dbs_migrated.load(Ordering::Acquire)
        || state.auto_import.shutdown.load(Ordering::Relaxed)
    {
        return;
    }
    let _migrate_guard = state
        .legacy_study_migrate_mu
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if state.legacy_study_dbs_migrated.load(Ordering::Acquire)
        || state.auto_import.shutdown.load(Ordering::Relaxed)
    {
        return;
    }

    let mut all_checked = true;
    let mut seen_keys: HashSet<String> = HashSet::new();
    if let Some((active_path, db_arc)) = active_db_opt(state) {
        seen_keys.insert(normalize_study_db_path_key(&active_path));
        match db_arc.try_read() {
            Ok(db) => {
                if migrate_live_db_study_data_if_needed(state, &db, &active_path).is_err() {
                    all_checked = false;
                }
            }
            Err(_) => {
                all_checked = false;
            }
        }
    }

    let mut candidate_paths: Vec<PathBuf> = Vec::new();
    if let Ok(cfg) = state.global_config.lock() {
        if let Ok(recent) = cfg.get_recent_dbs() {
            for r in recent {
                candidate_paths.push(PathBuf::from(r));
            }
        }
        if let Ok(Some(last)) = cfg.get_setting(SETTING_LAST_DB_PATH) {
            if !last.trim().is_empty() {
                candidate_paths.push(PathBuf::from(last));
            }
        }
    } else {
        all_checked = false;
    }

    for p in candidate_paths {
        if state.auto_import.shutdown.load(Ordering::Relaxed) {
            all_checked = false;
            break;
        }
        let k = normalize_study_db_path_key(&p);
        if !seen_keys.insert(k) {
            continue;
        }
        if state.is_db_deleting_public(&p) {
            all_checked = false;
            continue;
        }
        if p.is_dir() && p.join("meta.sqlite").is_file() && p.join("manifest.json").is_file() {
            if migrate_inactive_db_study_data_if_needed(state, &p).is_err() {
                all_checked = false;
            }
        }
    }

    if all_checked && !state.auto_import.shutdown.load(Ordering::Relaxed) {
        state
            .legacy_study_dbs_migrated
            .store(true, Ordering::Release);
    }
}

fn build_global_ask_from_local_ask(
    ask: &BulochkaHandAskRecord,
    eval_key: String,
    dedup_key: u64,
    room_hand_id: String,
    hero_nick: String,
) -> BulochkaCabinetAskRecord {
    let remote_hand_id = if !eval_key.is_empty() {
        eval_key.clone()
    } else {
        format!("local:{}:{}", ask.hand_uid, ask.hero_player_id)
    };
    BulochkaCabinetAskRecord {
        ask_id: ask.ask_id.clone(),
        scope_key: GLOBAL_STUDY_ASK_SCOPE.to_string(),
        remote_hand_id,
        eval_key,
        dedup_key,
        room_hand_id,
        hero_nick,
        thread_id: ask.thread_id.clone(),
        model: ask.model.clone(),
        effort: ask.effort.clone(),
        prompt_text: ask.prompt_text.clone(),
        status: ask.status.clone(),
        answer_md: ask.answer_md.clone(),
        answered_by: ask.answered_by.clone(),
        price_credits: ask.price_credits,
        error_text: ask.error_text.clone(),
        created_at: ask.created_at,
        updated_at: ask.updated_at,
    }
}

fn migrate_live_db_asks_if_needed(
    state: &AppState,
    db: &Database,
    db_path: &Path,
) -> ApiResult<usize> {
    let db_key = normalize_study_db_path_key(db_path);
    {
        let store = state
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        if store
            .get_cloud_sync_value("legacy_ask_migrated_v1", &db_key)?
            .as_deref()
            == Some("1")
        {
            return Ok(0);
        }
    }

    let asks = db.list_all_bulochka_hand_asks(10_000)?;
    let mut stored_cache: HashMap<u64, Option<StoredHand>> = HashMap::new();
    let mut cab_asks = Vec::with_capacity(asks.len());
    for a in &asks {
        let st_opt = stored_cache
            .entry(a.hand_uid)
            .or_insert_with(|| db.get_hand_by_uid(a.hand_uid).ok().flatten());
        let (eval_key, dedup_key, room_hand_id, hero_nick) = if let Some(stored) = st_opt.as_ref() {
            let eff_pid = select_bulochka_hero_rec(
                &stored.players,
                (a.hero_player_id > 0).then_some(a.hero_player_id),
                None,
                None,
                |_| None,
                false,
            )
            .map_or(0, |p| p.player_id);
            compute_local_hand_ask_link(db, stored, eff_pid, &db_key)
        } else {
            let hn = if a.hero_player_id > 0 {
                db.player_name_owned(a.hero_player_id)
                    .map(|(_, n)| n.trim().to_string())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let ek = compute_global_eval_key(0, "", &hn, &db_key, a.hand_uid, a.hero_player_id);
            (ek, 0, String::new(), hn)
        };
        cab_asks.push(build_global_ask_from_local_ask(
            a,
            eval_key,
            dedup_key,
            room_hand_id,
            hero_nick,
        ));
    }

    let store = state
        .bulochka_cabinet
        .lock()
        .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
    if store
        .get_cloud_sync_value("legacy_ask_migrated_v1", &db_key)?
        .as_deref()
        == Some("1")
    {
        return Ok(0);
    }
    let cnt = cab_asks.len();
    for ca in &cab_asks {
        let _ = store.upsert_cabinet_ask(ca);
    }
    store.set_cloud_sync_value("legacy_ask_migrated_v1", &db_key, "1")?;
    Ok(cnt)
}

fn migrate_inactive_db_asks_if_needed(state: &AppState, db_path: &Path) -> ApiResult<usize> {
    let db_key = normalize_study_db_path_key(db_path);
    {
        let store = state
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        if store
            .get_cloud_sync_value("legacy_ask_migrated_v1", &db_key)?
            .as_deref()
            == Some("1")
        {
            return Ok(0);
        }
    }
    if !db_path.join("meta.sqlite").is_file() || !db_path.join("manifest.json").is_file() {
        return Ok(0);
    }
    let asks = read_legacy_asks_from_inactive_db(db_path)?;
    if asks.is_empty() {
        let store = state
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        store.set_cloud_sync_value("legacy_ask_migrated_v1", &db_key, "1")?;
        return Ok(0);
    }

    let mut uid_set: HashSet<u64> = HashSet::new();
    let mut pid_set: HashSet<u64> = HashSet::new();
    for a in &asks {
        uid_set.insert(a.hand_uid);
        if a.hero_player_id > 0 {
            pid_set.insert(a.hero_player_id);
        }
    }
    let uids: Vec<u64> = uid_set.into_iter().collect();
    let stored_map = Database::extract_hands_from_inactive_db(db_path, &uids).unwrap_or_default();
    for st in stored_map.values() {
        for p in &st.players {
            if p.player_id > 0 {
                pid_set.insert(p.player_id);
            }
        }
    }
    let pids: Vec<u64> = pid_set.into_iter().collect();
    let player_names = read_player_names_from_inactive_db(db_path, &pids).unwrap_or_default();
    let resolve_name = |pid: u64| player_names.get(&pid).cloned();

    let mut cab_asks = Vec::with_capacity(asks.len());
    for a in &asks {
        let (eval_key, dedup_key, room_hand_id, hero_nick) = if let Some(stored) =
            stored_map.get(&a.hand_uid)
        {
            let snap = build_hand_snapshot_from_stored(
                stored,
                a.hero_player_id,
                None,
                None,
                &db_key,
                false,
                resolve_name,
            );
            (snap.eval_key, snap.dedup_key, snap.room_hand_id, snap.hero_nick)
        } else {
            let hn = if a.hero_player_id > 0 {
                resolve_name(a.hero_player_id).unwrap_or_default()
            } else {
                String::new()
            };
            let ek = compute_global_eval_key(0, "", &hn, &db_key, a.hand_uid, a.hero_player_id);
            (ek, 0, String::new(), hn)
        };
        cab_asks.push(build_global_ask_from_local_ask(
            a,
            eval_key,
            dedup_key,
            room_hand_id,
            hero_nick,
        ));
    }

    let store = state
        .bulochka_cabinet
        .lock()
        .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
    if store
        .get_cloud_sync_value("legacy_ask_migrated_v1", &db_key)?
        .as_deref()
        == Some("1")
    {
        return Ok(0);
    }
    let cnt = cab_asks.len();
    for ca in &cab_asks {
        let _ = store.upsert_cabinet_ask(ca);
    }
    store.set_cloud_sync_value("legacy_ask_migrated_v1", &db_key, "1")?;
    Ok(cnt)
}

pub fn ensure_all_known_db_asks_migrated(state: &AppState) {
    if state.auto_import.shutdown.load(Ordering::Relaxed) {
        return;
    }
    let active_opt = active_db_opt(state);
    let mut candidate_paths: Vec<PathBuf> = Vec::new();
    if let Some((ref ap, _)) = active_opt {
        candidate_paths.push(ap.clone());
    }
    if let Ok(cfg) = state.global_config.lock() {
        if let Ok(recent) = cfg.get_recent_dbs() {
            for r in recent {
                candidate_paths.push(PathBuf::from(r));
            }
        }
        if let Ok(Some(last)) = cfg.get_setting(SETTING_LAST_DB_PATH) {
            if !last.trim().is_empty() {
                candidate_paths.push(PathBuf::from(last));
            }
        }
    }

    let need_work = {
        let guard = state
            .legacy_ask_migrated_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        candidate_paths
            .iter()
            .any(|p| !guard.contains(&normalize_study_db_path_key(p)))
    };
    if !need_work {
        return;
    }

    let _migrate_guard = state
        .legacy_ask_migrate_mu
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let mut seen_keys: HashSet<String> = state
        .legacy_ask_migrated_keys
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    if let Some((ref active_path, ref db_arc)) = active_opt {
        let db_key = normalize_study_db_path_key(active_path);
        if seen_keys.insert(db_key.clone()) {
            if let Ok(db) = db_arc.try_read() {
                if migrate_live_db_asks_if_needed(state, &db, active_path).is_ok() {
                    state
                        .legacy_ask_migrated_keys
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(db_key);
                }
            }
        }
    }

    for p in candidate_paths {
        if state.auto_import.shutdown.load(Ordering::Relaxed) {
            break;
        }
        let db_key = normalize_study_db_path_key(&p);
        if !seen_keys.insert(db_key.clone()) {
            continue;
        }
        if state.is_db_deleting_public(&p) {
            continue;
        }
        if p.is_dir() && p.join("meta.sqlite").is_file() && p.join("manifest.json").is_file() {
            if migrate_inactive_db_asks_if_needed(state, &p).is_ok() {
                state
                    .legacy_ask_migrated_keys
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(db_key);
            }
        }
    }
}

fn build_cabinet_mistake_record(
    scope_key: &str,
    item: &ParsedRemoteMistake,
    db_opt: Option<&Database>,
    fallback_hero_pid: u64,
) -> ApiResult<BulochkaCabinetMistakeRecord> {
    let eval_rec = build_eval_record(0, 0, &item.payload)?;
    let mut room = item
        .room
        .as_deref()
        .and_then(|s| parse_remote_room(Some(s)))
        .map(|r| r.as_str().to_string())
        .unwrap_or_else(|| item.room.clone().unwrap_or_default());
    let mut room_hand_id = item
        .hand_history
        .as_deref()
        .and_then(extract_room_hand_id_from_raw)
        .unwrap_or_else(|| item.hand_id.clone());
    let mut hero_nick = item
        .hero_nick
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let mut position = String::new();
    let mut hole_cards = String::new();
    let mut board_cards = String::new();
    let mut timestamp_utc = 0i64;
    let mut net_bb = 0.0f64;
    let mut raw_text = item
        .hand_history
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let mut dedup_key = 0u64;
    let mut parsed_from_raw = false;

    if !raw_text.is_empty() {
        let (mut canonical, _) = crate::importer::process_hand_chunk(vec![raw_text.clone()], true, 1);
        if let Some(ch) = canonical.pop() {
            parsed_from_raw = true;
            let parsed_room = Room::from_u8(ch.hand_rec.room_id);
            let explicit_room = parse_remote_room(item.room.as_deref())
                .filter(|r| !matches!(r, Room::Unknown));
            if explicit_room.is_none() || room.is_empty() {
                room = parsed_room.as_str().to_string();
            }
            if !ch.room_hand_id.trim().is_empty() {
                room_hand_id = ch.room_hand_id.clone();
            }
            let raw_item_id = item.hand_id.trim();
            let has_gg_prefix = ["TM", "SG", "MB", "BR", "HD", "RC"]
                .iter()
                .any(|p| raw_item_id.to_ascii_uppercase().starts_with(p));
            dedup_key = if explicit_room == Some(Room::GGPoker) && has_gg_prefix {
                compute_hand_dedup_key(Room::GGPoker, raw_item_id)
            } else {
                compute_hand_dedup_key(parsed_room, &room_hand_id)
            };
            timestamp_utc = ch.hand_rec.timestamp_utc;
            board_cards = join_cards(&ch.hand_rec.boards[..5], ch.hand_rec.board_lens[0] as usize);
            let bb_f = (ch.hand_rec.bb_units.max(1)) as f64;
            let hero_p = (!hero_nick.is_empty())
                .then(|| {
                    ch.players
                        .iter()
                        .find(|p| p.player_name.eq_ignore_ascii_case(&hero_nick))
                })
                .flatten()
                .or_else(|| {
                    ch.players
                        .iter()
                        .find(|p| (p.rec.preflop_flags & pf_flags::IS_HERO) != 0)
                })
                .or_else(|| ch.players.iter().find(|p| p.rec.hole_len >= 2))
                .or_else(|| ch.players.first());
            if let Some(hp) = hero_p {
                if hero_nick.is_empty() && !hp.player_name.trim().is_empty() {
                    hero_nick = hp.player_name.trim().to_string();
                }
                position = Position::from_u8(canonical_table_position(&ch.hand_rec, &hp.rec))
                    .as_str()
                    .to_string();
                hole_cards = join_cards(&hp.rec.hole_cards, hp.rec.hole_len as usize);
                net_bb = (hp.rec.net_units as f64) / bb_f;
            }
        }
    }

    if !parsed_from_raw {
        if let Some(db) = db_opt {
            let mut hit: Option<u64> = None;
            if db.fast_live_hand_count() <= 2_000_000 {
                let ks: HashSet<u64> =
                    candidate_dedup_keys_for_remote_hand(item.room.as_deref(), &item.hand_id)
                        .into_iter()
                        .collect();
                if !ks.is_empty() {
                    let hits = db.lookup_hand_uids_by_dedup_keys(&ks)?;
                    hit = ks.iter().find_map(|k| hits.get(k).copied());
                }
            }
            if hit.is_none() {
                if let Ok(Some((uid, _))) = db.lookup_bulochka_sent_hand_by_room_id(None, &item.hand_id) {
                    hit = Some(uid);
                }
            }
            if let Some(uid) = hit {
                if let Ok(Some(stored)) = db.get_hand_by_uid(uid) {
                    let h = &stored.hand;
                    let db_room = Room::from_u8(h.room_id);
                    room = db_room.as_str().to_string();
                    timestamp_utc = h.timestamp_utc;
                    board_cards = join_cards(&h.boards[..5], h.board_lens[0] as usize);
                    let hero_pid = resolve_hero_pid_in_hand(
                        db,
                        uid,
                        item.hero_nick.as_deref(),
                        fallback_hero_pid,
                    );
                    let bb_f = (h.bb_units.max(1)) as f64;
                    let hero_p = select_bulochka_hero_rec(
                        &stored.players,
                        (hero_pid > 0).then_some(hero_pid),
                        None,
                        item.hero_nick.as_deref(),
                        |pid| db.player_name_owned(pid).map(|(_, n)| n.to_string()),
                        false,
                    );
                    if let Some(hp) = hero_p {
                        if hero_nick.is_empty() {
                            if let Some((_, nm)) = db.player_name_owned(hp.player_id) {
                                hero_nick = nm.trim().to_string();
                            }
                        }
                        position = Position::from_u8(canonical_table_position(h, hp))
                            .as_str()
                            .to_string();
                        hole_cards = join_cards(&hp.hole_cards, hp.hole_len as usize);
                        net_bb = (hp.net_units as f64) / bb_f;
                    }
                    if raw_text.is_empty() {
                        if !stored.raw_text.trim().is_empty() {
                            raw_text = stored.raw_text.clone();
                        } else if let Some((ps_id, hn, ps_hh)) =
                            format_hand_as_ps_tournament_utc(db, &stored, hero_pid)
                        {
                            if hero_nick.is_empty() {
                                hero_nick = hn;
                            }
                            if room_hand_id.is_empty() {
                                room_hand_id = ps_id;
                            }
                            raw_text = ps_hh;
                        }
                    }
                    if let Some(rid) = extract_room_hand_id_from_raw(&raw_text) {
                        room_hand_id = rid;
                    }
                    dedup_key = compute_hand_dedup_key(db_room, &room_hand_id);
                }
            }
        }
        if dedup_key == 0 {
            if let Some(r) = parse_remote_room(Some(&room)) {
                dedup_key = compute_hand_dedup_key(r, &room_hand_id);
            }
        }
    }

    Ok(BulochkaCabinetMistakeRecord {
        scope_key: scope_key.to_string(),
        remote_hand_id: item.hand_id.clone(),
        room_hand_id,
        room,
        hero_nick,
        position,
        hole_cards,
        board_cards,
        timestamp_utc,
        net_bb,
        worst_zone: eval_rec.worst_zone,
        primary_topic: eval_rec.primary_topic,
        primary_street: eval_rec.primary_street,
        hero_dec_index: eval_rec.hero_dec_index,
        min_hero_prob: eval_rec.min_hero_prob,
        reviewed: item.done,
        starred: item.starred,
        payload_json: eval_rec.payload_json,
        raw_text,
        dedup_key,
        updated_at: now_unix_secs(),
    })
}

#[derive(Default, Clone)]
struct CabinetPrunePlan {
    emptied_months: HashSet<String>,
    fetched_month_ids: HashMap<String, HashSet<String>>,
    full_keep_ids: Option<HashSet<String>>,
}

fn mirror_parsed_mistakes_to_global_cabinet(
    state: &AppState,
    scope_key: &str,
    by_hid: &HashMap<String, ParsedRemoteMistake>,
    db_opt: Option<&Database>,
    fallback_hero_pid: u64,
    prune_plan: &CabinetPrunePlan,
) -> ApiResult<(Vec<String>, u64)> {
    let mut recs: Vec<BulochkaCabinetMistakeRecord> = Vec::with_capacity(by_hid.len());
    let mut nicks_map: HashMap<String, String> = HashMap::new();
    for item in by_hid.values() {
        let rec = build_cabinet_mistake_record(scope_key, item, db_opt, fallback_hero_pid)?;
        let n = rec.hero_nick.trim();
        if !n.is_empty() {
            nicks_map
                .entry(n.to_ascii_lowercase())
                .or_insert_with(|| n.to_string());
        }
        recs.push(rec);
    }
    let mut cab = state
        .bulochka_cabinet
        .lock()
        .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
    cab.upsert_cabinet_mistakes_with_flags(&recs, true)?;
    if !prune_plan.emptied_months.is_empty() {
        let empty_keep = HashSet::new();
        for month in &prune_plan.emptied_months {
            let _ = cab.prune_cabinet_mistakes_for_month(scope_key, month, &empty_keep)?;
        }
    }
    for (month, keep_ids) in &prune_plan.fetched_month_ids {
        let _ = cab.prune_cabinet_mistakes_for_month(scope_key, month, keep_ids)?;
    }
    if let Some(ref all_keep) = prune_plan.full_keep_ids {
        let _ = cab.prune_cabinet_mistakes_not_in(scope_key, all_keep)?;
    }
    let (cab_total, _) = cab.list_cabinet_mistakes(
        scope_key,
        Some("20"),
        None,
        None,
        None,
        false,
        false,
        1,
        0,
    )?;
    let mut nicks: Vec<String> = nicks_map.into_values().collect();
    nicks.sort();
    Ok((nicks, cab_total))
}

const ALL_ROOMS: [Room; 19] = [
    Room::PokerStars,
    Room::GGPoker,
    Room::CoinPoker,
    Room::Winamax,
    Room::Wpn,
    Room::Poker888,
    Room::IPoker,
    Room::Chico,
    Room::ClubGG,
    Room::WptGlobal,
    Room::Suprema,
    Room::ClawPoker,
    Room::PartyPoker,
    Room::PPPoker,
    Room::Pokerdom,
    Room::XPoker,
    Room::VBet,
    Room::AutopilotPoker,
    Room::Unknown,
];

/// Extracts the original room hand ID (matching `bulochka.gg` `HAND_RE = /^[\w-]{1,40}$/`) from raw hand text
/// so uploads from Hand2Note 5 share exact `hand_id` identity with school auto-uploads & web uploads (zero duplicate flags!).
pub(crate) fn extract_room_hand_id_from_raw(raw_text: &str) -> Option<String> {
    if raw_text.trim().is_empty() {
        return None;
    }
    trait TakeIdChars {
        fn take_while_id_chars(&self) -> String;
    }
    impl TakeIdChars for str {
        fn take_while_id_chars(&self) -> String {
            self.chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                .collect()
        }
    }
    let clean_token = |raw: &str| -> Option<String> {
        let tok: String = raw
            .trim()
            .trim_start_matches('#')
            .take_while_id_chars();
        let tok = tok.trim_end_matches('.').to_string();
        if !tok.is_empty() && tok.len() <= 40 && tok.chars().any(|c| c.is_ascii_digit()) {
            Some(tok)
        } else {
            None
        }
    };

    let line_limit = if raw_text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with('<')
    {
        120
    } else {
        15
    };
    for line in raw_text.lines().filter(|l| !l.trim().is_empty()).take(line_limit) {
        let l = line.trim().trim_start_matches('\u{feff}');
        let l_low = l.to_ascii_lowercase();

        // Winamax `HandId: #...` / `HandId:#...`
        if let Some(pos) = l_low.find("handid:") {
            let rest = l[pos + "handid:".len()..].trim_start_matches([' ', ':', '#']);
            if let Some(id) = clean_token(rest) {
                return Some(id);
            }
        }
        // PokerStars / GGPoker / WPN `Hand #...`
        if let Some(pos) = l_low.find("hand #") {
            if let Some(id) = clean_token(&l[pos + "hand #".len()..]) {
                return Some(id);
            }
        }
        // 888poker `#Game No : ...`
        if let Some(pos) = l_low.find("game no") {
            let rest = l[pos + "game no".len()..].trim_start_matches([' ', ':', '#']);
            if let Some(id) = clean_token(rest) {
                return Some(id);
            }
        }
        // PartyPoker / 888 `Hand History for Game 123456`
        if let Some(pos) = l_low.find("hand history for game ") {
            let rest = l[pos + "hand history for game ".len()..].trim_start_matches([' ', ':', '#']);
            if let Some(id) = clean_token(rest) {
                return Some(id);
            }
        }
        // Generic `Game #...` / `GAME #...`
        if let Some(pos) = l_low.find("game #") {
            if let Some(id) = clean_token(&l[pos + "game #".len()..]) {
                return Some(id);
            }
        }
        // ClubGG `ROUND #ID:`
        if let Some(pos) = l_low.find("round #") {
            if let Some(id) = clean_token(&l[pos + "round #".len()..]) {
                return Some(id);
            }
        }
        // ClubGG banner `==== ID ====`
        if l.starts_with("====") && l.ends_with("====") && l.len() > 8 {
            let inner = l.trim_matches('=').trim();
            if let Some(id) = clean_token(inner) {
                return Some(id);
            }
        }
        // iPoker XML `gamecode="..."` or `gamecode='...'`
        for marker in ["gamecode=\"", "gamecode='"] {
            if let Some(pos) = l_low.find(marker) {
                let quote = marker.as_bytes()[marker.len() - 1] as char;
                let rest = &l[pos + marker.len()..];
                if let Some(end) = rest.find(quote) {
                    if let Some(id) = clean_token(&rest[..end]) {
                        return Some(id);
                    }
                }
            }
        }
    }
    None
}

pub(crate) fn parse_remote_room(room_str: Option<&str>) -> Option<Room> {
    let r = room_str?.trim().to_ascii_lowercase();
    if r.is_empty() {
        return None;
    }
    if r.contains("pokerstars") || r == "ps" {
        Some(Room::PokerStars)
    } else if r.contains("ggpoker") || r == "gg" || r.contains("pokerok") {
        Some(Room::GGPoker)
    } else if r.contains("coinpoker") || r == "cpr" {
        Some(Room::CoinPoker)
    } else if r.contains("winamax") {
        Some(Room::Winamax)
    } else if r.contains("wpn") || r.contains("acr") {
        Some(Room::Wpn)
    } else if r.contains("888") {
        Some(Room::Poker888)
    } else if r.contains("ipoker") || r.contains("redstar") {
        Some(Room::IPoker)
    } else if r.contains("chico") {
        Some(Room::Chico)
    } else if r.contains("clubgg") || r.contains("ggclub") {
        Some(Room::ClubGG)
    } else if r.contains("wpt") {
        Some(Room::WptGlobal)
    } else if r.contains("suprema") {
        Some(Room::Suprema)
    } else if r.contains("claw") {
        Some(Room::ClawPoker)
    } else if r.contains("party") || r.contains("bwin") {
        Some(Room::PartyPoker)
    } else if r.contains("pppoker") || r == "ppp" {
        Some(Room::PPPoker)
    } else if r.contains("pokerdom") || r == "pdom" {
        Some(Room::Pokerdom)
    } else if r.contains("xpoker") || r.contains("x-poker") || r == "xpk" {
        Some(Room::XPoker)
    } else if r.contains("vbet") {
        Some(Room::VBet)
    } else if r.contains("autopilot") {
        Some(Room::AutopilotPoker)
    } else {
        None
    }
}

pub(crate) fn candidate_dedup_keys_for_remote_hand(room_str: Option<&str>, hand_id: &str) -> Vec<u64> {
    let hid = hand_id.trim();
    if hid.is_empty() {
        return Vec::new();
    }
    // Put mapped room first for highest matching priority, then ALWAYS include every other room
    // as fallback — school auto-uploads often convert GG/iPoker/WPN hands into PokerStars syntax
    // so `mistake.room` can be `"PokerStars"` while the local `.pddb` hand sits under `Room::GGPoker` etc.
    let mut rooms: Vec<Room> = Vec::with_capacity(ALL_ROOMS.len() + 1);
    if let Some(r) = parse_remote_room(room_str) {
        rooms.push(r);
    }
    for r in ALL_ROOMS {
        if !rooms.contains(&r) {
            rooms.push(r);
        }
    }
    let stripped = hid.trim_start_matches(|c: char| !c.is_ascii_digit());
    let has_stripped = !stripped.is_empty() && stripped != hid;
    let is_all_digits = !hid.is_empty() && hid.bytes().all(|b| b.is_ascii_digit());
    let mut out = Vec::with_capacity(rooms.len() * 2 + 8);
    for r in rooms {
        let k = compute_hand_dedup_key(r, hid);
        if !out.contains(&k) {
            out.push(k);
        }
        // Also try stripping non-numeric prefix (e.g. GG "TM12345" vs "12345") if present
        if has_stripped {
            let ks = compute_hand_dedup_key(r, stripped);
            if !out.contains(&ks) {
                out.push(ks);
            }
        }
    }
    if is_all_digits {
        for pref in ["TM", "SG", "MB", "BR", "HD", "RC"] {
            let k = compute_hand_dedup_key(Room::GGPoker, &format!("{pref}{hid}"));
            if !out.contains(&k) {
                out.push(k);
            }
        }
        let k_cgg = compute_hand_dedup_key(Room::ClubGG, &format!("CGG{hid}"));
        if !out.contains(&k_cgg) {
            out.push(k_cgg);
        }
    }
    out
}

// ============================================================================
// Upstream HTTP Helpers (strictly via Rust `reqwest` + `rustls`, zero CORS issues)
// ============================================================================

async fn fetch_remote_account(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
) -> std::result::Result<BulochkaAccountDto, (u16, String)> {
    let auth = format!("Bearer {}", api_key.trim());
    let me_url = format!("{base_url}/api/v1/me");
    let resp = client
        .get(&me_url)
        .header("Authorization", &auth)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| (503, format!("bulochka.gg недоступен: {e}")))?;

    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return Err((401, "API-ключ отклонён или отозван на bulochka.gg".to_string()));
    }
    if status == 200 {
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| (502, format!("некорректный ответ /api/v1/me: {e}")))?;
        let hands_left = v.get("hands_left").and_then(|x| x.as_u64());
        let hands_held = v.get("hands_held").and_then(|x| x.as_u64()).unwrap_or(0);
        let eval_left = v.get("eval_left").and_then(|x| x.as_u64());
        let credits_balance = v.get("credits_balance").and_then(|x| x.as_u64());
        let credits_held = v.get("credits_held").and_then(|x| x.as_u64()).unwrap_or(0);
        let coach_mode = v
            .get("coach_mode")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        let plan: Option<BulochkaPlanDto> = v
            .get("plan")
            .and_then(|x| serde_json::from_value(x.clone()).ok());
        let trial: Option<BulochkaTrialDto> = v
            .get("trial")
            .and_then(|x| serde_json::from_value(x.clone()).ok());
        let ask_models: Vec<BulochkaAskModelDto> = v
            .get("ask_models")
            .and_then(|x| serde_json::from_value::<Vec<BulochkaAskModelDto>>(x.clone()).ok())
            .map(|list| {
                list.into_iter()
                    .filter(|m| !is_retired_ask_model(&m.id))
                    .collect::<Vec<_>>()
            })
            .filter(|m: &Vec<BulochkaAskModelDto>| !m.is_empty())
            .unwrap_or_else(default_ask_models);
        let limits: BulochkaLimitsDto = v
            .get("limits")
            .and_then(|x| serde_json::from_value(x.clone()).ok())
            .unwrap_or_default();
        return Ok(BulochkaAccountDto {
            hands_left,
            hands_held,
            eval_left: eval_left.or_else(|| trial.as_ref().and_then(|t| t.eval_left)),
            credits_balance,
            credits_held,
            coach_mode,
            plan,
            trial,
            ask_models,
            limits,
            supports_me_endpoint: true,
        });
    }

    // Graceful fallback when `/api/v1/me` (Package A) is not yet deployed on prod:
    // verify key & read `hands_left` via `/api/v1/uploads` and `coach_mode` via `/api/v1/players`.
    let up_url = format!("{base_url}/api/v1/uploads");
    let up_resp = client
        .get(&up_url)
        .header("Authorization", &auth)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| (503, format!("bulochka.gg недоступен: {e}")))?;
    let up_status = up_resp.status().as_u16();
    if up_status == 401 || up_status == 403 {
        return Err((401, "API-ключ отклонён или отозван на bulochka.gg".to_string()));
    }
    if up_status >= 400 {
        let txt = up_resp.text().await.unwrap_or_default();
        return Err((up_status, format!("Ошибка bulochka.gg ({up_status}): {txt}")));
    }
    let up_v: serde_json::Value = up_resp
        .json()
        .await
        .map_err(|e| (502, format!("некорректный ответ /api/v1/uploads: {e}")))?;
    let hands_left = up_v.get("hands_left").and_then(|x| x.as_u64());

    let coach_mode = match client
        .get(format!("{base_url}/api/v1/players"))
        .header("Authorization", &auth)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|j| j.get("coach_mode").and_then(|b| b.as_bool()))
            .unwrap_or(false),
        _ => false,
    };

    Ok(BulochkaAccountDto {
        hands_left,
        hands_held: 0,
        eval_left: None,
        credits_balance: None,
        credits_held: 0,
        coach_mode,
        plan: None,
        trial: None,
        ask_models: default_ask_models(),
        limits: BulochkaLimitsDto::default(),
        supports_me_endpoint: false,
    })
}

// ============================================================================
// Status, Connect, Preferences, Disconnect, Loopback 1-Click Onboarding
// ============================================================================

#[derive(Deserialize, Default)]
pub struct StatusQuery {
    #[serde(default)]
    pub refresh: Option<bool>,
}

pub async fn get_status(
    State(state): State<Arc<AppState>>,
    Query(q): Query<StatusQuery>,
) -> ApiResult<Json<BulochkaStatusDto>> {
    let local = read_local_config(&state)?;
    let connected = local.api_key.is_some();
    let key_last4 = local.api_key.as_deref().and_then(mask_last4);
    let keys_url = format!("{}/account#keys", local.base_url);
    let h2n5_onboard_url = format!("{}/h2n5", local.base_url);

    let mut account = None;
    let mut remote_error = None;

    if let Some(ref key) = local.api_key {
        let cache_ttl_expired = state
            .bulochka_account_cached_at
            .lock()
            .ok()
            .and_then(|g| *g)
            .is_some_and(|t| t.elapsed() > Duration::from_secs(900));
        let should_refresh = q.refresh.unwrap_or(false) || cache_ttl_expired;
        if should_refresh {
            match fetch_remote_account(&state.bulochka_http, &local.base_url, key).await {
                Ok(acc) => {
                    if let Ok(mut cache) = state.bulochka_account_cache.lock() {
                        *cache = Some(acc.clone());
                    }
                    if let Ok(mut ts) = state.bulochka_account_cached_at.lock() {
                        *ts = Some(std::time::Instant::now());
                    }
                    account = Some(acc);
                }
                Err((_code, msg)) => {
                    remote_error = Some(msg);
                    if let Ok(cache) = state.bulochka_account_cache.lock() {
                        account = cache.clone();
                    }
                }
            }
        } else if let Ok(cache) = state.bulochka_account_cache.lock() {
            account = cache.clone();
        }
    }

    Ok(Json(BulochkaStatusDto {
        connected,
        key_last4,
        base_url: local.base_url,
        ask_model: local.ask_model,
        ask_effort: local.ask_effort,
        show_promo_without_key: local.show_promo_without_key,
        account,
        remote_error,
        keys_url,
        h2n5_onboard_url,
    }))
}

#[derive(Deserialize)]
pub struct ConnectRequest {
    pub api_key: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub ask_model: Option<String>,
    #[serde(default)]
    pub ask_effort: Option<String>,
}

pub async fn connect_key(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ConnectRequest>,
) -> ApiResult<Json<BulochkaStatusDto>> {
    let key = req.api_key.trim().to_string();
    if !is_valid_api_key_format(&key) {
        return Err(ApiError::bad_request(
            "Неверный формат ключа — нужен личный API-ключ bulochka.gg, начинающийся с vyk_",
        ));
    }
    let local_before = read_local_config(&state)?;
    let base_url = match req.base_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(u) => validate_and_clean_base_url(u).map_err(ApiError::bad_request)?,
        None => local_before.base_url,
    };

    // Always verify against bulochka.gg before saving so broken/revoked keys fail loudly right away.
    let acc = fetch_remote_account(&state.bulochka_http, &base_url, &key)
        .await
        .map_err(|(code, msg)| {
            if code == 401 {
                ApiError::bad_request(msg)
            } else {
                ApiError::internal(msg)
            }
        })?;

    {
        let mut cfg = state
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        cfg.set_setting(SETTING_BULOCHKA_API_KEY, &key)?;
        cfg.set_setting(SETTING_BULOCHKA_BASE_URL, &base_url)?;
        if let Some(ref m) = req.ask_model {
            if !m.trim().is_empty() {
                let norm = normalize_ask_model(m);
                cfg.set_setting(SETTING_BULOCHKA_ASK_MODEL, &norm)?;
            }
        }
        if let Some(ref e) = req.ask_effort {
            let e = e.trim().to_ascii_lowercase();
            if !e.is_empty() {
                cfg.set_setting(SETTING_BULOCHKA_ASK_EFFORT, &e)?;
            }
        }
    }
    if let Ok(mut cache) = state.bulochka_account_cache.lock() {
        *cache = Some(acc.clone());
    }
    if let Ok(mut ts) = state.bulochka_account_cached_at.lock() {
        *ts = Some(std::time::Instant::now());
    }

    let local = read_local_config(&state)?;
    Ok(Json(BulochkaStatusDto {
        connected: true,
        key_last4: mask_last4(&key),
        keys_url: format!("{}/account#keys", local.base_url),
        h2n5_onboard_url: format!("{}/h2n5", local.base_url),
        base_url: local.base_url,
        ask_model: local.ask_model,
        ask_effort: local.ask_effort,
        show_promo_without_key: local.show_promo_without_key,
        account: Some(acc),
        remote_error: None,
    }))
}

#[derive(Deserialize, Default)]
pub struct PreferencesRequest {
    #[serde(default)]
    pub ask_model: Option<String>,
    #[serde(default)]
    pub ask_effort: Option<String>,
    #[serde(default)]
    pub show_promo_without_key: Option<bool>,
    #[serde(default)]
    pub base_url: Option<String>,
}

pub async fn update_preferences(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PreferencesRequest>,
) -> ApiResult<Json<BulochkaStatusDto>> {
    {
        let mut cfg = state
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        if let Some(ref m) = req.ask_model {
            if !m.trim().is_empty() {
                let norm = normalize_ask_model(m);
                cfg.set_setting(SETTING_BULOCHKA_ASK_MODEL, &norm)?;
            }
        }
        if let Some(ref e) = req.ask_effort {
            let e = e.trim().to_ascii_lowercase();
            if matches!(e.as_str(), "low" | "medium" | "high" | "xhigh" | "max") {
                cfg.set_setting(SETTING_BULOCHKA_ASK_EFFORT, &e)?;
            }
        }
        if let Some(show) = req.show_promo_without_key {
            cfg.set_setting(SETTING_BULOCHKA_SHOW_PROMO, if show { "1" } else { "0" })?;
        }
        if let Some(ref u) = req.base_url {
            if !u.trim().is_empty() {
                let cleaned = validate_and_clean_base_url(u).map_err(ApiError::bad_request)?;
                cfg.set_setting(SETTING_BULOCHKA_BASE_URL, &cleaned)?;
            }
        }
    }
    get_status(State(state), Query(StatusQuery { refresh: Some(false) })).await
}

pub async fn disconnect_key(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<BulochkaStatusDto>> {
    {
        let mut cfg = state
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        let _ = cfg.delete_setting(SETTING_BULOCHKA_API_KEY)?;
    }
    if let Ok(mut cache) = state.bulochka_account_cache.lock() {
        *cache = None;
    }
    if let Ok(mut ts) = state.bulochka_account_cached_at.lock() {
        *ts = None;
    }
    get_status(State(state), Query(StatusQuery { refresh: Some(false) })).await
}

#[derive(Serialize)]
pub struct StartBrowserAuthResponse {
    pub auth_url: String,
    pub open_url: String,
    pub fallback_keys_url: String,
    pub state: String,
    pub callback_port: u16,
    pub expires_in_s: u64,
}

/// Starts a short-lived loopback listener (`127.0.0.1:<port>/bulochka/callback`) matching the
/// Package C one-time code exchange protocol (`POST /api/v1/h2n5/exchange`), never exposing `vyk_` in URLs.
pub async fn start_browser_connect(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<StartBrowserAuthResponse>> {
    let local = read_local_config(&state)?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| ApiError::internal(format!("failed to bind loopback callback: {e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| ApiError::internal(format!("local_addr failed: {e}")))?
        .port();

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let auth_state = sha256_hex(format!("h2n5-cb:{port}:{nanos}:{}", local.install_id).as_bytes())
        [..32]
        .to_string();
    let callback_encoded = format!("http%3A%2F%2F127.0.0.1%3A{port}%2Fbulochka%2Fcallback");
    let auth_url = format!(
        "{}/h2n5?callback={}&state={}&install_id={}",
        local.base_url, callback_encoded, auth_state, local.install_id
    );
    let fallback_keys_url = format!("{}/account#keys", local.base_url);

    let st_cl = state.clone();
    let expected_state = auth_state.clone();
    let install_id = local.install_id.clone();
    let base_url = local.base_url.clone();

    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
        while tokio::time::Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(Ok((mut sock, _addr))) = tokio::time::timeout(rem, listener.accept()).await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let Ok(n) = sock.read(&mut buf).await else {
                continue;
            };
            let req_str = String::from_utf8_lossy(&buf[..n]);
            let first_line = req_str.lines().next().unwrap_or("");
            let path = first_line.split_whitespace().nth(1).unwrap_or("");
            if !path.starts_with("/bulochka/callback") {
                let _ = sock
                    .write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n")
                    .await;
                continue;
            }
            let query = path.split_once('?').map(|x| x.1).unwrap_or("");
            let mut params_map: HashMap<String, String> = HashMap::new();
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    params_map.insert(k.to_string(), url_decode_simple(v));
                }
            }
            let got_state = params_map.get("state").map(String::as_str).unwrap_or("");
            let got_code = params_map.get("code").map(String::as_str).unwrap_or("");
            if got_state != expected_state || got_code.is_empty() {
                let body = render_callback_html(
                    false,
                    "Неверный или устаревший запрос подключения. Повторите попытку из Bulochka-h5.",
                );
                let _ = write_http_html(&mut sock, 400, &body).await;
                continue;
            }

            // Exchange one-time code for `vyk_` key server-to-server (never exposed in browser URL!).
            let ex_url = format!("{base_url}/api/v1/h2n5/exchange");
            let ex_res = st_cl
                .bulochka_http
                .post(&ex_url)
                .json(&serde_json::json!({
                    "code": got_code,
                    "install_id": install_id,
                }))
                .send()
                .await;

            let mut ok = false;
            let mut msg = "Не удалось завершить обмен кода на bulochka.gg.".to_string();
            if let Ok(resp) = ex_res {
                if resp.status().is_success() {
                    if let Ok(v) = resp.json::<serde_json::Value>().await {
                        if let Some(key) = v.get("key").and_then(|x| x.as_str()) {
                            if is_valid_api_key_format(key) {
                                if let Ok(mut cfg) = st_cl.global_config.lock() {
                                    let _ = cfg.set_setting(SETTING_BULOCHKA_API_KEY, key);
                                }
                                if let Ok(acc) =
                                    fetch_remote_account(&st_cl.bulochka_http, &base_url, key).await
                                {
                                    if let Ok(mut cache) = st_cl.bulochka_account_cache.lock() {
                                        *cache = Some(acc);
                                    }
                                    if let Ok(mut ts) = st_cl.bulochka_account_cached_at.lock() {
                                        *ts = Some(std::time::Instant::now());
                                    }
                                }
                                ok = true;
                                msg = "Bulochka.gg подключена к Bulochka-h5! Эту вкладку можно закрыть."
                                    .to_string();
                            }
                        }
                    }
                }
            }
            let body = render_callback_html(ok, &msg);
            let _ = write_http_html(&mut sock, if ok { 200 } else { 400 }, &body).await;
            if ok {
                break;
            }
        }
    });

    Ok(Json(StartBrowserAuthResponse {
        open_url: auth_url.clone(),
        auth_url,
        fallback_keys_url,
        state: auth_state,
        callback_port: port,
        expires_in_s: 300,
    }))
}

fn url_decode_simple(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn render_callback_html(ok: bool, msg: &str) -> String {
    let accent = if ok { "#3ddc84" } else { "#f2777a" };
    let title = if ok {
        "Подключено к Bulochka-h5"
    } else {
        "Ошибка подключения"
    };
    format!(
        "<!doctype html><html lang=\"ru\"><head><meta charset=\"utf-8\"><title>{title}</title>\
         <style>body{{margin:0;background:#111315;color:#efebe4;font:15px/1.5 system-ui,sans-serif;\
         display:grid;place-items:center;min-height:100vh}} .card{{background:#1a1d20;\
         border:1px solid #2a2e31;border-radius:12px;padding:28px 32px;max-width:440px;\
         text-align:center}} h1{{margin:0 0 10px;font-size:19px;color:{accent}}} p{{margin:0;color:#aaa8a3}}</style>\
         </head><body><div class=\"card\"><h1>{title}</h1><p>{msg}</p></div></body></html>"
    )
}

async fn write_http_html(
    sock: &mut tokio::net::TcpStream,
    code: u16,
    body: &str,
) -> std::io::Result<()> {
    let reason = if code == 200 { "OK" } else { "Bad Request" };
    let resp = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(resp.as_bytes()).await
}

// ============================================================================
// Canonical PokerStars NLH (UTC) Exporter — MTT & no-ante Cash 2–6max
// Works for ALL rooms and even databases imported without `raw_text`!
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BulochkaDiscipline {
    Mtt,
    Cash,
    CashHu,
}

impl BulochkaDiscipline {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mtt => "mtt",
            Self::Cash => "cash",
            Self::CashHu => "cash_hu",
        }
    }

    #[inline]
    pub const fn is_cash(self) -> bool {
        matches!(self, Self::Cash | Self::CashHu)
    }
}

pub fn classify_bulochka_format(hand: &HandRec) -> Option<BulochkaDiscipline> {
    if GameType::from_u8(hand.game_type) != GameType::Nlh {
        return None;
    }
    if (hand.flags
        & (hand_flags::HAS_RIT
            | hand_flags::HAS_TWO_BOARDS
            | hand_flags::HAS_STRADDLE
            | hand_flags::HAS_BOMB_POT
            | hand_flags::HAS_SPLASH))
        != 0
        || hand.straddle_units > 0
    {
        return None;
    }
    let fmt = GameFormat::from_u8(hand.format);
    if fmt.is_tournament() {
        return is_supported_mtt_nlh_format(hand).then_some(BulochkaDiscipline::Mtt);
    }
    if matches!(fmt, GameFormat::Cash | GameFormat::SnapZoom) {
        if hand.ante_units > 0 || hand.n_players < 2 || hand.n_players >= 7 {
            return None;
        }
        if hand.sb_units <= 0 || hand.bb_units <= 0 || hand.bb_units < hand.sb_units {
            return None;
        }
        return Some(if hand.n_players == 2 {
            BulochkaDiscipline::CashHu
        } else {
            BulochkaDiscipline::Cash
        });
    }
    None
}

#[inline]
pub fn is_supported_bulochka_format(hand: &HandRec) -> bool {
    classify_bulochka_format(hand).is_some()
}

fn active_cash_players_sorted(stored: &StoredHand) -> Vec<pd_model::PlayerHandRec> {
    let mut acted_indices: HashSet<u8> = HashSet::with_capacity(stored.players.len());
    for ev in &stored.events {
        acted_indices.insert(ev.actor_seat);
    }
    let mut out: Vec<pd_model::PlayerHandRec> = if acted_indices.is_empty() {
        stored.players.clone()
    } else {
        stored
            .players
            .iter()
            .filter(|p| p.hole_len >= 2 || acted_indices.contains(&p.seat_idx))
            .copied()
            .collect()
    };
    out.sort_by_key(|p| p.seat_no);
    out
}

#[inline]
fn contains_ascii_word_ci(haystack_lower: &str, word_lower: &[u8]) -> bool {
    let b = haystack_lower.as_bytes();
    if word_lower.is_empty() || b.len() < word_lower.len() {
        return false;
    }
    let mut pos = 0usize;
    while pos + word_lower.len() <= b.len() {
        if b[pos..].starts_with(word_lower) {
            let prev_ok = pos == 0 || (!b[pos - 1].is_ascii_alphanumeric() && b[pos - 1] != b'_');
            let end = pos + word_lower.len();
            let next_ok = end == b.len() || (!b[end].is_ascii_alphanumeric() && b[end] != b'_');
            if prev_ok && next_ok {
                return true;
            }
        }
        pos += 1;
    }
    false
}

pub fn classify_bulochka_stored(stored: &StoredHand) -> Option<BulochkaDiscipline> {
    let disc = classify_bulochka_format(&stored.hand)?;
    if disc == BulochkaDiscipline::Mtt {
        return (!raw_text_looks_like_cash(&stored.raw_text)).then_some(BulochkaDiscipline::Mtt);
    }
    if stored.events.iter().any(|ev| {
        matches!(
            ActionKind::from_u8(ev.action),
            ActionKind::PostAnte
                | ActionKind::PostStraddle
                | ActionKind::PostDead
                | ActionKind::PostAutoAllin
        )
    }) {
        return None;
    }
    let raw_trimmed = stored.raw_text.trim();
    if !raw_trimmed.is_empty() {
        let lo = raw_trimmed.to_ascii_lowercase();
        if lo.contains("bomb pot")
            || lo.contains("cash drop")
            || contains_ascii_word_ci(&lo, b"straddle")
            || lo.contains("run it twice")
            || lo.contains("first flop")
            || lo.contains("second flop")
        {
            return None;
        }
    }
    let active = active_cash_players_sorted(stored);
    if !(2..=6).contains(&active.len()) {
        return None;
    }
    Some(if active.len() == 2 {
        BulochkaDiscipline::CashHu
    } else {
        BulochkaDiscipline::Cash
    })
}

#[inline]
pub fn is_supported_bulochka_stored(stored: &StoredHand) -> bool {
    classify_bulochka_stored(stored).is_some()
}

pub fn is_supported_mtt_nlh_format(hand: &HandRec) -> bool {
    if GameType::from_u8(hand.game_type) != GameType::Nlh {
        return false;
    }
    if (hand.flags
        & (hand_flags::HAS_RIT
            | hand_flags::HAS_TWO_BOARDS
            | hand_flags::HAS_STRADDLE
            | hand_flags::HAS_BOMB_POT
            | hand_flags::HAS_CASHOUT
            | hand_flags::HAS_SPLASH))
        != 0
    {
        return false;
    }
    if hand.rake_units > 0 || hand.straddle_units > 0 {
        return false;
    }
    if Currency::from_u8(hand.currency) != Currency::Chips {
        return false;
    }
    if !matches!(
        GameFormat::from_u8(hand.format),
        GameFormat::Mtt
            | GameFormat::Pko
            | GameFormat::MysteryBounty
            | GameFormat::Sng
            | GameFormat::BlastSpin
            | GameFormat::Satellite
            | GameFormat::BattleRoyale
            | GameFormat::RocketDash
    ) {
        return false;
    }
    // Legacy Winamax Cash preflop-fold guard (pre-v5.0.60 DBs where cash had 0 rake & GameFormat::Mtt)
    if Room::from_u8(hand.room_id) == Room::Winamax
        && hand.buyin_cents == 0
        && hand.tournament_level == 0
        && hand.bounty_pool_cents == 0
        && (hand.flags & hand_flags::HAS_PKO) == 0
        && hand.ante_units == 0
    {
        return false;
    }
    true
}

pub fn raw_text_looks_like_cash(raw_text: &str) -> bool {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(header) = trimmed.lines().find(|l| !l.trim().is_empty()) {
        let h_lo = header.trim().to_ascii_lowercase();
        if h_lo.starts_with("winamax poker - cashgame") {
            return true;
        }
        let has_tour_kw = h_lo.contains("tournament")
            || h_lo.contains("tourney")
            || h_lo.contains("buyin:")
            || h_lo.contains("level")
            || h_lo.contains("expresso")
            || h_lo.contains("sit&go")
            || h_lo.contains("sit & go")
            || h_lo.contains("spin")
            || h_lo.contains("sng")
            || h_lo.contains("twister")
            || h_lo.contains("blast")
            || h_lo.contains("freeroll")
            || h_lo.contains("satellite");
        if !has_tour_kw
            && (h_lo.contains("cashgame")
                || h_lo.contains("cash game")
                || h_lo.contains("go fast")
                || h_lo.contains("gofast")
                || h_lo.contains("hold-up")
                || h_lo.contains("holdup")
                || h_lo.contains("short track")
                || h_lo.contains("incognito")
                || h_lo.contains("fight club")
                || h_lo.contains("escape"))
        {
            return true;
        }
        if !has_tour_kw {
            if let Some((_, _, _, blinds_slice)) =
                pd_parsers::parse_blinds_paren_with_slice(header)
            {
                if pd_parsers::slice_has_currency_marker(blinds_slice) {
                    return true;
                }
            }
        }
    }
    if let Some(sum_pos) = trimmed.find("*** SUMMARY ***") {
        for raw_line in trimmed[sum_pos..].lines().skip(1) {
            let line = raw_line.trim();
            let line_lo = line.to_ascii_lowercase();
            if line_lo.starts_with("total pot") || line_lo.starts_with("rake") {
                for part in line.split('|') {
                    let p = part.trim();
                    let p_lo = p.to_ascii_lowercase();
                    let rake_tail = if let Some(rest) = p_lo.strip_prefix("rake") {
                        rest.starts_with(' ').then_some(&p[4..]).or_else(|| {
                            rest.starts_with(':').then_some(&p[4..])
                        })
                    } else if let Some(pos) = p_lo.find(" rake") {
                        let tail = &p[pos + 5..];
                        if tail.starts_with(' ') || tail.starts_with(':') {
                            Some(tail)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(orig_rest) = rake_tail {
                        let tok = orig_rest
                            .trim_start_matches(|c: char| c == ':' || c.is_whitespace())
                            .split_whitespace()
                            .next()
                            .unwrap_or("");
                        if let Some(rake_u) = parse_units(tok) {
                            if rake_u > 0 {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

pub fn is_supported_mtt_nlh_stored(stored: &StoredHand) -> bool {
    is_supported_mtt_nlh_format(&stored.hand) && !raw_text_looks_like_cash(&stored.raw_text)
}

fn fmt_cash_ps(units: i64, sym: &str) -> String {
    let v = units_to_f64(units.max(0));
    if (v - v.round()).abs() < 1e-4 {
        return format!("{sym}{:.0}", v.round());
    }
    let c = v * 100.0;
    if (c - c.round()).abs() < 1e-3 {
        return format!("{sym}{v:.2}");
    }
    let s = format!("{v:.4}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    format!("{sym}{s}")
}

fn format_hand_stakes_str(h: &HandRec) -> String {
    let (sym, _) = crate::handlers_hands::cash_currency_ps(Currency::from_u8(h.currency));
    let sb_safe = if h.sb_units > 0 {
        h.sb_units
    } else {
        (h.bb_units / 2).max(1)
    };
    format!(
        "{}/{}",
        fmt_cash_ps(sb_safe, sym),
        fmt_cash_ps(h.bb_units.max(1), sym)
    )
}

fn fmt_chips_ps(units: i64) -> String {
    let v = units_to_f64(units.max(0));
    if (v - v.round()).abs() < 1e-4 {
        format!("{:.0}", v.round())
    } else {
        let s = format!("{v:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn fmt_cards_vec(raw: &[u8], len: usize) -> String {
    let mut parts = Vec::with_capacity(len);
    for &b in raw.iter().take(len) {
        let c = Card(b);
        if c.is_valid() {
            parts.push(c.to_string());
        }
    }
    parts.join(" ")
}

fn roman_level(lvl: i16) -> String {
    let n = lvl.clamp(1, 50) as u32;
    let table = [
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut rem = n;
    let mut out = String::new();
    for (v, s) in table {
        while rem >= v {
            out.push_str(s);
            rem -= v;
        }
    }
    out
}

/// Formats a numeric PokerStars hand ID token accepted by `bulochka.gg` (`/^PokerStars (?:Zoom )?Hand #(\d+)/`),
/// stripping letter prefixes like GGPoker `TM`/`SG`/`MB`/`BR` or ClubGG `CGG` while preserving Winamax `a-b-c`.
/// Non-conforming tokens (e.g. dotted IDs like `2599.162101`) fall back deterministically to `fallback_uid`.
pub(crate) fn ps_export_hand_id(raw_id: Option<&str>, fallback_uid: u64) -> String {
    if let Some(s) = raw_id {
        let trimmed = s.trim().trim_start_matches(|c: char| !c.is_ascii_digit());
        if !trimmed.is_empty() && trimmed.len() <= 40 {
            if trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return trimmed.to_string();
            }
            if trimmed.bytes().all(|b| b.is_ascii_digit() || b == b'-')
                && trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit)
                && trimmed.as_bytes().last().is_some_and(u8::is_ascii_digit)
                && !trimmed.contains("--")
            {
                return trimmed.to_string();
            }
        }
    }
    fallback_uid.to_string()
}

/// Renders any canonical `StoredHand` as a clean, valid PokerStars NLH hand history
/// (Tournament `#` + `Level` for MTT/SNG, or bare blinds `($0.50/$1 USD)` without `Tournament #`
/// for no-ante Cash 2–6max) with strict UTC timestamp (`YYYY/MM/DD HH:MM:SS UTC`),
/// single `Dealt to <hero>`, and `*** SUMMARY ***`.
pub fn format_hand_as_ps_tournament_utc(
    db: &Database,
    stored: &StoredHand,
    hero_player_id: u64,
) -> Option<(String, String, String)> {
    let tour_hash = db
        .segment_by_id(stored.segment_id)
        .map(|seg| seg.tournament_hash(stored.local_idx))
        .filter(|&th| th != 0);
    format_hand_as_ps_tournament_utc_impl(stored, hero_player_id, tour_hash, |pid| {
        db.player_name_owned(pid).map(|(_, n)| n.to_string())
    })
}

pub fn format_hand_as_ps_tournament_utc_with_names<F>(
    stored: &StoredHand,
    hero_player_id: u64,
    resolve_name: F,
) -> Option<(String, String, String)>
where
    F: Fn(u64) -> Option<String>,
{
    format_hand_as_ps_tournament_utc_impl(stored, hero_player_id, None, resolve_name)
}

fn format_hand_as_ps_tournament_utc_impl<F>(
    stored: &StoredHand,
    hero_player_id: u64,
    tournament_hash_override: Option<u64>,
    resolve_name: F,
) -> Option<(String, String, String)>
where
    F: Fn(u64) -> Option<String>,
{
    let h = &stored.hand;
    let disc = classify_bulochka_stored(stored)?;
    let is_cash = disc.is_cash();

    let mut players_sorted = if is_cash {
        active_cash_players_sorted(stored)
    } else {
        let mut v = stored.players.clone();
        v.sort_by_key(|p| p.seat_no);
        v
    };

    let hero_rec = select_bulochka_hero_rec(
        &players_sorted,
        (hero_player_id > 0).then_some(hero_player_id),
        None,
        None,
        &resolve_name,
        false,
    )?
    .clone();
    if hero_rec.hole_len < 2 {
        return None;
    }
    let has_hero_dec = stored
        .events
        .iter()
        .any(|e| e.actor_seat == hero_rec.seat_idx && ActionKind::from_u8(e.action).is_decision());
    if !has_hero_dec {
        return None;
    }

    let mut seat_name: HashMap<u8, String> = HashMap::new();
    let mut seat_no_map: HashMap<u8, u8> = HashMap::new();
    players_sorted.sort_by_key(|p| p.seat_no);

    let room = Room::from_u8(h.room_id);
    let mut prepared_seats: Vec<(u8, u8, String, bool)> = Vec::with_capacity(players_sorted.len());
    let mut used_names: HashSet<String> = HashSet::with_capacity(players_sorted.len());
    for p in &players_sorted {
        let raw_name = resolve_name(p.player_id)
            .unwrap_or_else(|| format!("Player_{}", p.player_id));
        // Sanitize colons/newlines in player nicks so PS regex never breaks.
        let mut clean = raw_name.replace(['\r', '\n', ':'], "_").trim().to_string();
        if clean.is_empty() {
            clean = format!("Player_{}", p.player_id);
        }
        // Protect non-ClawPoker rooms from worker `Seat \d+: CLAW_` misrouting (`R17-P1-32`).
        let needs_claw_rewrite =
            ((is_cash && room != Room::ClawPoker) || (!is_cash && room == Room::PokerStars))
                && clean.starts_with("CLAW_");
        let sno = p.seat_no.max(1);
        seat_no_map.insert(p.seat_idx, sno);
        if !needs_claw_rewrite {
            used_names.insert(clean.clone());
            seat_name.insert(p.seat_idx, clean.clone());
        }
        prepared_seats.push((p.seat_idx, sno, clean, needs_claw_rewrite));
    }
    for (seat_idx, sno, clean, needs_claw_rewrite) in prepared_seats {
        if !needs_claw_rewrite {
            continue;
        }
        let base = format!("Claw_{}", &clean[5..]);
        let unique = if !used_names.contains(&base) {
            base
        } else {
            let mut cand = format!("{base}_s{sno}");
            let mut k = 2usize;
            while used_names.contains(&cand) {
                cand = format!("{base}_s{sno}_{k}");
                k += 1;
            }
            cand
        };
        used_names.insert(unique.clone());
        seat_name.insert(seat_idx, unique);
    }

    let hero_name = seat_name
        .get(&hero_rec.seat_idx)
        .cloned()
        .unwrap_or_else(|| format!("Hero_{}", hero_rec.player_id));

    let fallback_uid = if h.dedup_key != 0 {
        h.dedup_key
    } else {
        h.hand_uid
    };
    let ps_hand_id = ps_export_hand_id(
        extract_room_hand_id_from_raw(&stored.raw_text).as_deref(),
        fallback_uid,
    );
    let dt = DateTime::<Utc>::from_timestamp(h.timestamp_utc.max(1_577_836_800), 0)
        .unwrap_or_else(Utc::now);
    let ts_utc = dt.format("%Y/%m/%d %H:%M:%S UTC");
    let cash_cur = Currency::from_u8(h.currency);
    let (cash_sym_owned, cash_iso_owned) = crate::handlers_hands::export_currency_label_from_raw(
        cash_cur,
        (!stored.raw_text.is_empty()).then_some(stored.raw_text.as_str()),
        None,
        false,
    );
    let cash_sym = cash_sym_owned.as_str();
    let cash_iso = cash_iso_owned.as_str();
    let fmt_amt = |units: i64| -> String {
        if is_cash {
            fmt_cash_ps(units, cash_sym)
        } else {
            fmt_chips_ps(units)
        }
    };

    let btn_seat_no = players_sorted
        .iter()
        .find(|p| p.seat_no == h.button_seat || p.position == Position::Btn as u8)
        .map(|p| p.seat_no.max(1))
        .unwrap_or_else(|| {
            players_sorted
                .first()
                .map_or(h.button_seat.max(1), |p| p.seat_no.max(1))
        });

    let mut out = String::with_capacity(1800);
    use std::fmt::Write as _;
    if is_cash {
        let table_max = if disc == BulochkaDiscipline::CashHu {
            2
        } else {
            h.table_max.max(players_sorted.len() as u8).clamp(3, 6)
        };
        let sb_safe = if h.sb_units > 0 {
            h.sb_units
        } else {
            (h.bb_units / 2).max(1)
        };
        let cash_iso_tail = if cash_iso.is_empty() {
            String::new()
        } else {
            format!(" {cash_iso}")
        };
        let _ = writeln!(
            &mut out,
            "PokerStars Hand #{ps_hand_id}: Hold'em No Limit ({}/{}{cash_iso_tail}) - {ts_utc}",
            fmt_cash_ps(sb_safe, cash_sym),
            fmt_cash_ps(h.bb_units.max(1), cash_sym),
        );
        let _ = writeln!(
            &mut out,
            "Table 'Cash' {table_max}-max Seat #{btn_seat_no} is the button"
        );
        for p in &players_sorted {
            let nm = seat_name
                .get(&p.seat_idx)
                .map(String::as_str)
                .unwrap_or("Player");
            let stack_s = fmt_cash_ps(p.starting_stack.max(1), cash_sym);
            let _ = writeln!(&mut out, "Seat {}: {nm} ({stack_s} in chips)", p.seat_no.max(1));
        }
    } else {
        let tour_hash = tournament_hash_override.unwrap_or_else(|| {
            let room = Room::from_u8(h.room_id);
            pd_storage::extract_tournament_id_from_raw(room, &stored.raw_text)
                .map(|tid| pd_model::compute_tournament_hash(room, &tid))
                .unwrap_or(0)
        });
        let tour_id = if tour_hash != 0 {
            100_000_000u64 + (tour_hash % 899_999_999)
        } else {
            900_000_000u64 + ((h.upload_id as u64) * 1000) + ((h.buyin_cents.max(0) as u64) % 997)
        };
        let lvl = roman_level(h.tournament_level.max(1));
        let is_pko = matches!(
            GameFormat::from_u8(h.format),
            GameFormat::Pko | GameFormat::MysteryBounty | GameFormat::BattleRoyale
        ) || (h.flags & hand_flags::HAS_PKO) != 0
            || h.bounty_pool_cents > 0;
        let bi_cur = Currency::from_u8(h.buyin_currency);
        let raw_buyin_opt = (!stored.raw_text.is_empty()).then(|| {
            pd_parsers::tournament_meta::extract_tournament_buyin_raw_from_raw(
                Room::from_u8(h.room_id),
                &stored.raw_text,
            )
        }).flatten();
        let (bi_sym_owned, bi_iso_owned) = crate::handlers_hands::export_currency_label_from_raw(
            bi_cur,
            (!stored.raw_text.is_empty()).then_some(stored.raw_text.as_str()),
            raw_buyin_opt.as_deref(),
            true,
        );
        let bi_sym = bi_sym_owned.as_str();
        let bi_iso = bi_iso_owned.as_str();
        let buyin_clause = if let Some(ref bi_raw) = raw_buyin_opt {
            if bi_iso.is_empty()
                || bi_raw
                    .to_ascii_uppercase()
                    .contains(&bi_iso.to_ascii_uppercase())
            {
                format!("{bi_raw} ")
            } else {
                format!("{bi_raw} {bi_iso} ")
            }
        } else if h.buyin_cents > 0 {
            let total = h.buyin_cents as i64;
            let rake = total / 10;
            let rest = total - rake;
            let cs = |c: i64| format!("{bi_sym}{}.{:02}", c / 100, c % 100);
            let iso_tail = if bi_iso.is_empty() {
                String::new()
            } else {
                format!(" {bi_iso}")
            };
            if is_pko {
                let bounty = if h.bounty_pool_cents > 0 && (h.bounty_pool_cents as i64) < total {
                    (h.bounty_pool_cents as i64).min(rest)
                } else {
                    rest / 2
                };
                let prize = rest - bounty;
                format!("{}+{}+{}{iso_tail} ", cs(prize), cs(bounty), cs(rake))
            } else {
                format!("{}+{}{iso_tail} ", cs(rest), cs(rake))
            }
        } else if h.buyin_is_known() {
            "Freeroll ".to_string()
        } else {
            String::new()
        };
        let clean_title = pd_parsers::tournament_meta::extract_tournament_title_from_raw(
            Room::from_u8(h.room_id),
            &stored.raw_text,
        )
        .map(|t| clean_ps_table_label(&t))
        .unwrap_or_default();
        let table_label = if clean_title.is_empty() {
            format!("{tour_id} 1")
        } else {
            format!("{tour_id} {clean_title}")
        };
        let table_max = h.table_max.max(h.n_players).clamp(2, 10);
        let sb_safe = if h.sb_units > 0 {
            h.sb_units
        } else {
            (h.bb_units / 2).max(100)
        };
        let _ = writeln!(
            &mut out,
            "PokerStars Hand #{ps_hand_id}: Tournament #{tour_id}, {buyin_clause}Hold'em No Limit - Level {lvl} ({}/{}) - {ts_utc}",
            fmt_chips_ps(sb_safe),
            fmt_chips_ps(h.bb_units.max(1)),
        );
        let _ = writeln!(
            &mut out,
            "Table '{table_label}' {table_max}-max Seat #{btn_seat_no} is the button"
        );
        for p in &players_sorted {
            let nm = seat_name
                .get(&p.seat_idx)
                .map(String::as_str)
                .unwrap_or("Player");
            let stack_s = fmt_chips_ps(p.starting_stack.max(1));
            if p.bounty_units > 0 {
                let b = units_to_f64(p.bounty_units);
                let _ = writeln!(
                    &mut out,
                    "Seat {}: {nm} ({stack_s} in chips, {bi_sym}{b:.2} bounty)",
                    p.seat_no.max(1)
                );
            } else {
                let _ = writeln!(
                    &mut out,
                    "Seat {}: {nm} ({stack_s} in chips)",
                    p.seat_no.max(1)
                );
            }
        }
    }

    // Track per-street bet state to emit exact PokerStars `raises X to Y` syntax.
    let mut cur_street_u8: u8 = 0;
    let mut hole_cards_emitted = false;
    let mut flop_emitted = false;
    let mut turn_emitted = false;
    let mut river_emitted = false;
    let mut sd_emitted = false;
    let mut cur_bet: i64 = 0;
    let mut total_collected: i64 = 0;
    let mut winners_by_seat: HashMap<u8, i64> = HashMap::new();
    let mut folded_seats: HashSet<u8> = HashSet::new();
    let mut showed_seats: HashSet<u8> = HashSet::new();

    let hero_cards_str = fmt_cards_vec(&hero_rec.hole_cards, 2);
    let board_len = h.board_lens[0] as usize;
    let emit_hole_cards = |out: &mut String, emitted: &mut bool| {
        if !*emitted {
            *emitted = true;
            let _ = writeln!(out, "*** HOLE CARDS ***");
            let _ = writeln!(out, "Dealt to {hero_name} [{hero_cards_str}]");
        }
    };
    let emit_board_streets_up_to = |max_st: u8,
                                    out: &mut String,
                                    hole_emitted: &mut bool,
                                    flop_emitted: &mut bool,
                                    turn_emitted: &mut bool,
                                    river_emitted: &mut bool,
                                    cur_street_u8: &mut u8,
                                    cur_bet: &mut i64| {
        if max_st >= 1 && !*flop_emitted && board_len >= 3 {
            emit_hole_cards(out, hole_emitted);
            *flop_emitted = true;
            *cur_street_u8 = 1;
            *cur_bet = 0;
            let _ = writeln!(
                out,
                "*** FLOP *** [{}]",
                fmt_cards_vec(&h.boards[0..3], 3)
            );
        }
        if max_st >= 2 && !*turn_emitted && board_len >= 4 {
            emit_hole_cards(out, hole_emitted);
            *turn_emitted = true;
            *cur_street_u8 = 2;
            *cur_bet = 0;
            let _ = writeln!(
                out,
                "*** TURN *** [{}] [{}]",
                fmt_cards_vec(&h.boards[0..3], 3),
                fmt_cards_vec(&h.boards[3..4], 1)
            );
        }
        if max_st >= 3 && !*river_emitted && board_len >= 5 {
            emit_hole_cards(out, hole_emitted);
            *river_emitted = true;
            *cur_street_u8 = 3;
            *cur_bet = 0;
            let _ = writeln!(
                out,
                "*** RIVER *** [{}] [{}]",
                fmt_cards_vec(&h.boards[0..4], 4),
                fmt_cards_vec(&h.boards[4..5], 1)
            );
        }
    };

    for ev in &stored.events {
        let act = ActionKind::from_u8(ev.action);
        let st = ev.street;
        if st == Street::Meta as u8
            && !matches!(
                act,
                ActionKind::UncalledReturn
                    | ActionKind::Collect
                    | ActionKind::CashOut
                    | ActionKind::Show
                    | ActionKind::Muck
            )
        {
            continue;
        }
        let nm = seat_name
            .get(&ev.actor_seat)
            .map(String::as_str)
            .unwrap_or("Player");
        let is_ai = (ev.flags & ev_flags::STRICT_ALLIN) != 0
            || (ev.own_stack_before > 0 && ev.amount >= ev.own_stack_before && act.is_decision());
        let ai_suffix = if is_ai { " and is all-in" } else { "" };

        if !act.is_post() && act != ActionKind::SplashDrop && st < 4 && !hole_cards_emitted {
            emit_hole_cards(&mut out, &mut hole_cards_emitted);
        }
        if st < 4 {
            emit_board_streets_up_to(
                st,
                &mut out,
                &mut hole_cards_emitted,
                &mut flop_emitted,
                &mut turn_emitted,
                &mut river_emitted,
                &mut cur_street_u8,
                &mut cur_bet,
            );
        } else if matches!(
            act,
            ActionKind::Show | ActionKind::Muck | ActionKind::Collect | ActionKind::CashOut
        ) {
            emit_hole_cards(&mut out, &mut hole_cards_emitted);
            emit_board_streets_up_to(
                3,
                &mut out,
                &mut hole_cards_emitted,
                &mut flop_emitted,
                &mut turn_emitted,
                &mut river_emitted,
                &mut cur_street_u8,
                &mut cur_bet,
            );
        }
        if st == 4 && !sd_emitted && matches!(act, ActionKind::Show | ActionKind::Muck) {
            sd_emitted = true;
            let _ = writeln!(&mut out, "*** SHOW DOWN ***");
        }

        match act {
            ActionKind::PostAnte => {
                let _ = writeln!(&mut out, "{nm}: posts the ante {}", fmt_amt(ev.amount));
            }
            ActionKind::PostSb => {
                let _ = writeln!(&mut out, "{nm}: posts small blind {}{ai_suffix}", fmt_amt(ev.amount));
                if ev.total_street_bet > cur_bet {
                    cur_bet = ev.total_street_bet;
                }
            }
            ActionKind::PostBb => {
                let _ = writeln!(&mut out, "{nm}: posts big blind {}{ai_suffix}", fmt_amt(ev.amount));
                if ev.total_street_bet > cur_bet {
                    cur_bet = ev.total_street_bet;
                }
            }
            ActionKind::PostDead | ActionKind::PostStraddle | ActionKind::PostAutoAllin => {
                let _ = writeln!(&mut out, "{nm}: posts small & big blinds {}{ai_suffix}", fmt_amt(ev.amount));
                if ev.total_street_bet > cur_bet {
                    cur_bet = ev.total_street_bet;
                }
            }
            ActionKind::Fold => {
                folded_seats.insert(ev.actor_seat);
                let _ = writeln!(&mut out, "{nm}: folds");
            }
            ActionKind::Check => {
                let _ = writeln!(&mut out, "{nm}: checks");
            }
            ActionKind::Call => {
                let _ = writeln!(&mut out, "{nm}: calls {}{ai_suffix}", fmt_amt(ev.amount));
            }
            ActionKind::Bet => {
                cur_bet = ev.total_street_bet.max(ev.amount);
                let _ = writeln!(&mut out, "{nm}: bets {}{ai_suffix}", fmt_amt(ev.amount));
            }
            ActionKind::Raise | ActionKind::AllIn => {
                let to_amt = ev.total_street_bet.max(ev.amount);
                if cur_bet == 0 && cur_street_u8 > 0 {
                    cur_bet = to_amt;
                    let _ = writeln!(&mut out, "{nm}: bets {}{ai_suffix}", fmt_amt(ev.amount));
                } else {
                    // PokerStars `raises X to Y`: X is the raise size over the bet faced, not the
                    // chips committed by this action (those include blinds / earlier bets).
                    let inc = if to_amt > cur_bet { to_amt - cur_bet } else { ev.amount.min(to_amt) };
                    cur_bet = cur_bet.max(to_amt);
                    let _ = writeln!(
                        &mut out,
                        "{nm}: raises {} to {}{ai_suffix}",
                        fmt_amt(inc),
                        fmt_amt(to_amt)
                    );
                }
            }
            ActionKind::UncalledReturn => {
                let _ = writeln!(
                    &mut out,
                    "Uncalled bet ({}) returned to {nm}",
                    fmt_amt(ev.amount)
                );
            }
            ActionKind::Show => {
                if let Some(p) = stored.players.iter().find(|p| p.seat_idx == ev.actor_seat) {
                    if p.hole_len >= 2 {
                        showed_seats.insert(ev.actor_seat);
                        let _ = writeln!(
                            &mut out,
                            "{nm}: shows [{}]",
                            fmt_cards_vec(&p.hole_cards, 2)
                        );
                    }
                }
            }
            ActionKind::Muck => {
                let _ = writeln!(&mut out, "{nm}: mucks hand");
            }
            ActionKind::Collect | ActionKind::CashOut => {
                total_collected += ev.amount.max(0);
                *winners_by_seat.entry(ev.actor_seat).or_insert(0) += ev.amount.max(0);
                let _ = writeln!(
                    &mut out,
                    "{nm} collected {} from pot",
                    fmt_amt(ev.amount)
                );
            }
            _ => {}
        }
    }

    emit_hole_cards(&mut out, &mut hole_cards_emitted);
    emit_board_streets_up_to(
        3,
        &mut out,
        &mut hole_cards_emitted,
        &mut flop_emitted,
        &mut turn_emitted,
        &mut river_emitted,
        &mut cur_street_u8,
        &mut cur_bet,
    );
    let _ = writeln!(&mut out, "*** SUMMARY ***");
    let splash_fee_units = (-h.splash_units).max(0);
    let total_pot_units = (total_collected + h.rake_units.max(0) + splash_fee_units).max(h.bb_units);
    let _ = writeln!(
        &mut out,
        "Total pot {} | Rake {}",
        fmt_amt(total_pot_units),
        fmt_amt(h.rake_units.max(0))
    );
    if board_len >= 3 {
        let _ = writeln!(&mut out, "Board [{}]", fmt_cards_vec(&h.boards[0..board_len], board_len));
    }
    for p in &players_sorted {
        let nm = seat_name
            .get(&p.seat_idx)
            .map(String::as_str)
            .unwrap_or("Player");
        let role = match Position::from_u8(p.position) {
            Position::Btn if players_sorted.len() == 2 => " (button) (small blind)",
            Position::Btn => " (button)",
            Position::Sb => " (small blind)",
            Position::Bb => " (big blind)",
            _ => "",
        };
        if let Some(&won) = winners_by_seat.get(&p.seat_idx) {
            if showed_seats.contains(&p.seat_idx) && p.hole_len >= 2 {
                let _ = writeln!(
                    &mut out,
                    "Seat {}: {nm}{role} showed [{}] and won ({})",
                    p.seat_no.max(1),
                    fmt_cards_vec(&p.hole_cards, 2),
                    fmt_amt(won)
                );
            } else {
                let _ = writeln!(
                    &mut out,
                    "Seat {}: {nm}{role} collected ({})",
                    p.seat_no.max(1),
                    fmt_amt(won)
                );
            }
        } else if folded_seats.contains(&p.seat_idx) {
            // Omit redundant `Seat N: ... folded ...` summary lines to keep batch uploads compact;
            // every fold is already present in the action lines above.
        } else if showed_seats.contains(&p.seat_idx) && p.hole_len >= 2 {
            let _ = writeln!(
                &mut out,
                "Seat {}: {nm}{role} showed [{}] and lost",
                p.seat_no.max(1),
                fmt_cards_vec(&p.hole_cards, 2)
            );
        } else {
            let _ = writeln!(&mut out, "Seat {}: {nm}{role} mucked", p.seat_no.max(1));
        }
    }

    Some((ps_hand_id, hero_name, out))
}

fn clean_ps_table_label(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    for ch in raw.chars() {
        if ch.is_control() || matches!(ch, '\'' | '\r' | '\n') {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        out.push(ch);
        prev_space = false;
        if out.chars().count() >= 64 {
            break;
        }
    }
    out.trim().to_string()
}

fn unescape_xml_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn extract_xml_tag_text<'a>(src: &'a str, tag: &str) -> Option<&'a str> {
    extract_xml_tag_text_raw(src, tag).map(str::trim)
}

fn extract_xml_tag_text_raw<'a>(src: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = src.find(&open)? + open.len();
    let e = src[s..].find(&close)?;
    Some(&src[s..s + e])
}

fn xml_strict_worker_syntax_ok(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut pos = 0usize;
    while let Some(rel) = raw[pos..].find('<') {
        let lt = pos + rel;
        let Some(gt_rel) = raw[lt + 1..].find('>') else {
            return false;
        };
        let gt = lt + 1 + gt_rel;
        let inner = &raw[lt + 1..gt];
        if inner.starts_with('?') && inner.ends_with('?') && lt == 0 {
            pos = gt + 1;
            continue;
        }
        if inner.contains('<') {
            return false;
        }
        if let Some(close_name) = inner.strip_prefix('/') {
            if close_name.is_empty() || !close_name.bytes().all(|b| b.is_ascii_lowercase()) {
                return false;
            }
            pos = gt + 1;
            continue;
        }
        let body = inner.strip_suffix('/').unwrap_or(inner);
        let tag_end = body
            .bytes()
            .position(|b| !b.is_ascii_alphabetic())
            .unwrap_or(body.len());
        let tag = &body[..tag_end];
        if tag.is_empty() || !tag.bytes().all(|b| b.is_ascii_lowercase()) {
            return false;
        }
        let after = &body[tag_end..];
        if !after.is_empty() {
            if after.trim().is_empty() || !after.as_bytes()[0].is_ascii_whitespace() {
                return false;
            }
            let mut rem = after;
            loop {
                rem = rem.trim_start();
                if rem.is_empty() {
                    break;
                }
                let eq_pos = match rem.find('=') {
                    Some(p) if p > 0 => p,
                    _ => return false,
                };
                let key = &rem[..eq_pos];
                if !key
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                {
                    return false;
                }
                let after_eq = &rem[eq_pos + 1..];
                let Some(after_q) = after_eq.strip_prefix('"') else {
                    return false;
                };
                let Some(val_end) = after_q.find('"') else {
                    return false;
                };
                rem = &after_q[val_end + 1..];
                if !rem.is_empty() && !rem.as_bytes()[0].is_ascii_whitespace() {
                    return false;
                }
            }
        }
        pos = gt + 1;
    }
    !bytes[pos..].contains(&b'<')
}

fn ipoker_xml_gametype_rejected_by_worker(gametype: &str) -> bool {
    let lo = gametype.to_ascii_lowercase();
    let trimmed = lo.trim();
    if trimmed.is_empty() {
        return false;
    }
    let holdem_nl = trimmed.char_indices().any(|(i, _)| {
        trimmed[i..].starts_with("holdem")
            && trimmed
                .get(i + 6..)
                .is_some_and(|r| {
                    let r2 = r.trim_start();
                    r2.len() < r.len() && r2.starts_with("nl")
                })
    });
    if holdem_nl {
        return false;
    }
    if trimmed.contains("omaha")
        || trimmed.contains("plo")
        || trimmed.contains("shortdeck")
        || trimmed.contains("short deck")
        || trimmed.contains("6+")
        || trimmed.contains("fixed")
    {
        return true;
    }
    let mut scan = 0usize;
    while let Some(rel) = trimmed[scan..].find("limit") {
        let abs = scan + rel + 5;
        if !trimmed[abs..].trim().is_empty() {
            return true;
        }
        scan = abs;
    }
    false
}

fn strip_leading_xml_prolog(raw: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let mut skipping_prolog = true;
    for l in raw.lines() {
        let t = l.trim_start_matches('\u{feff}').trim();
        if skipping_prolog && (t.is_empty() || (t.starts_with("<?xml") && t.ends_with("?>"))) {
            continue;
        }
        skipping_prolog = false;
        lines.push(l.trim_end_matches('\r'));
    }
    lines.join("\n").trim().to_string()
}

fn looks_like_two_cards(inside: &str) -> bool {
    let parts: Vec<&str> = inside
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .collect();
    parts.len() == 2
        && !parts.iter().any(|t| t.eq_ignore_ascii_case("X") || *t == "??")
}

fn raw_text_matches_vychitka_hero_text(raw: &str, hero_nick: &str) -> bool {
    let want = hero_nick.trim();
    if want.is_empty() {
        return false;
    }
    let mut dealt_matches = 0usize;
    let mut dealt_other = false;
    for line in raw.lines() {
        let t = line.trim_start_matches('\u{feff}').trim();
        if let Some(rest) = t.strip_prefix("Dealt to ") {
            let Some(lb) = rest.rfind('[') else {
                continue;
            };
            let Some(rb_rel) = rest[lb + 1..].find(']') else {
                continue;
            };
            let inside = rest[lb + 1..lb + 1 + rb_rel].trim();
            if !looks_like_two_cards(inside) {
                continue;
            }
            let who = rest[..lb].trim();
            if who.eq_ignore_ascii_case(want) {
                dealt_matches += 1;
            } else {
                dealt_other = true;
            }
        }
    }
    dealt_matches == 1 && !dealt_other
}

fn parse_plain_ipoker_xml_num(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() || t.starts_with('.') || t.ends_with('.') {
        return None;
    }
    let mut dots = 0u8;
    for b in t.bytes() {
        if b == b'.' {
            dots += 1;
            if dots > 1 {
                return None;
            }
        } else if !b.is_ascii_digit() {
            return None;
        }
    }
    t.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn is_plain_ipoker_xml_num(s: &str, positive_required: bool) -> bool {
    parse_plain_ipoker_xml_num(s).is_some_and(|v| !positive_required || v > 0.0)
}

fn is_plain_ipoker_xml_num_max2dec(s: &str, positive_required: bool) -> bool {
    if !is_plain_ipoker_xml_num(s, positive_required) {
        return false;
    }
    let t = s.trim();
    if let Some((_, frac)) = t.split_once('.') {
        frac.trim_end_matches('0').len() <= 2
    } else {
        true
    }
}

fn is_valid_ipoker_xml_card_token(tok: &str) -> bool {
    let b = tok.as_bytes();
    if b.len() < 2 || b.len() > 3 {
        return false;
    }
    if !matches!(b[0].to_ascii_uppercase(), b'S' | b'H' | b'D' | b'C') {
        return false;
    }
    let rank = &b[1..];
    if rank == b"10" {
        return true;
    }
    rank.len() == 1
        && matches!(
            rank[0].to_ascii_uppercase(),
            b'2'..=b'9' | b'J' | b'Q' | b'K' | b'A'
        )
}

fn find_next_xml_element(haystack: &str, from: usize, tag_name: &str) -> Option<usize> {
    let needle = format!("<{tag_name}");
    let mut pos = from;
    while let Some(rel) = haystack[pos..].find(&needle) {
        let abs = pos + rel;
        let after = haystack.as_bytes().get(abs + needle.len()).copied();
        if after.is_some_and(|b| b.is_ascii_whitespace() || b == b'>' || b == b'/') {
            return Some(abs);
        }
        pos = abs + needle.len();
    }
    None
}

fn has_nonzero_rakeamount_attr(haystack: &str) -> bool {
    let lo = haystack.to_ascii_lowercase();
    let needle = "rakeamount=\"";
    let mut pos = 0usize;
    while let Some(rel) = lo[pos..].find(needle) {
        let abs = pos + rel;
        let prev_ok = abs == 0 || lo.as_bytes()[abs - 1].is_ascii_whitespace();
        if prev_ok {
            let val_s = abs + needle.len();
            let Some(end_rel) = haystack[val_s..].find('"') else {
                return true;
            };
            let raw_val = haystack[val_s..val_s + end_rel].trim();
            if !raw_val.is_empty()
                && !parse_plain_ipoker_xml_num(raw_val).is_some_and(|v| v == 0.0)
            {
                return true;
            }
        }
        pos = abs + needle.len();
    }
    false
}

fn xml_double_quoted_attr<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
    let mut pos = 0usize;
    let needle = format!("{key}=\"");
    while let Some(rel) = attrs[pos..].find(&needle) {
        let abs = pos + rel;
        let prev_ok = abs == 0
            || attrs.as_bytes()[abs - 1].is_ascii_whitespace();
        if prev_ok {
            let val_start = abs + needle.len();
            let end_rel = attrs[val_start..].find('"')?;
            return Some(&attrs[val_start..val_start + end_rel]);
        }
        pos = abs + 1;
    }
    None
}

fn count_xml_elements(haystack: &str, tag_name: &str) -> usize {
    let mut cnt = 0usize;
    let mut pos = 0usize;
    while let Some(at) = find_next_xml_element(haystack, pos, tag_name) {
        cnt += 1;
        pos = at + 1 + tag_name.len();
    }
    cnt
}

fn ipoker_xml_compatible_with_vychitka(
    stored: &StoredHand,
    raw: &str,
    hero_nick: &str,
    is_cash: bool,
) -> bool {
    // Reject native XML whenever canonical hand carries inferred/non-zero rake/fees or cashouts (`R17-P1-24`).
    if stored.hand.rake_units != 0
        || stored.hand.splash_units != 0
        || stored.events.iter().any(|e| ActionKind::from_u8(e.action) == ActionKind::CashOut)
    {
        return false;
    }
    if !xml_strict_worker_syntax_ok(raw) {
        return false;
    }
    let want = hero_nick.trim();
    if want.is_empty() || want != hero_nick {
        return false;
    }
    let Some(xml_hero_raw) = extract_xml_tag_text_raw(raw, "nickname").map(unescape_xml_entities) else {
        return false;
    };
    if xml_hero_raw != want {
        return false;
    }
    if let Some(root_gen) = extract_xml_tag_text(raw, "general") {
        if is_cash {
            let xml_cur_str = extract_xml_tag_text(root_gen, "currency")
                .map(str::trim)
                .unwrap_or("");
            let worker_cur = match xml_cur_str.to_ascii_uppercase().as_str() {
                "" | "EUR" => Currency::Eur,
                "USD" => Currency::Usd,
                "GBP" => Currency::Gbp,
                "CNY" => Currency::Cny,
                "RUB" => Currency::Rub,
                _ => return false,
            };
            if worker_cur != Currency::from_u8(stored.hand.currency) {
                return false;
            }
            if let Some(gt) = extract_xml_tag_text(root_gen, "gametype").map(unescape_xml_entities) {
                if ipoker_xml_gametype_rejected_by_worker(&gt) {
                    return false;
                }
            }
        }
        if let Some(ts_raw) = extract_xml_tag_text(root_gen, "tablesize") {
            if !ts_raw.trim().is_empty() && !is_plain_ipoker_xml_num_max2dec(ts_raw, true) {
                return false;
            }
        }
        if let Some(root_rake) = extract_xml_tag_text(root_gen, "rake") {
            if !root_rake.trim().is_empty()
                && !parse_plain_ipoker_xml_num(root_rake).is_some_and(|v| v == 0.0)
            {
                return false;
            }
        }
    }
    if has_nonzero_rakeamount_attr(raw) {
        return false;
    }
    if is_cash && (raw.contains("Flop2") || raw.to_ascii_lowercase().contains("runit")) {
        return false;
    }

    // Worker matches `<game gamecode="([^"]+)">([\s\S]*?)<\/game>` literally with exact single ASCII space and no extra attrs.
    let mut gpos = 0usize;
    let mut game_count = 0usize;
    while let Some(start) = find_next_xml_element(raw, gpos, "game") {
        let Some(rest_gc) = raw[start..].strip_prefix("<game gamecode=\"") else {
            return false;
        };
        let Some(code_end) = rest_gc.find('"') else {
            return false;
        };
        if code_end == 0
            || rest_gc[..code_end].contains('<')
            || !rest_gc[code_end + 1..].starts_with('>')
        {
            return false;
        }
        let gbody_start = start + "<game gamecode=\"".len() + code_end + 2;
        let Some(gend_rel) = raw[gbody_start..].find("</game>") else {
            return false;
        };
        let gbody = &raw[gbody_start..gbody_start + gend_rel];
        if find_next_xml_element(gbody, 0, "game").is_some() {
            return false;
        }
        let Some(ggen) = extract_xml_tag_text(gbody, "general") else {
            return false;
        };
        let Some(gbb_raw) = extract_xml_tag_text(ggen, "bigblind") else {
            return false;
        };
        if !is_plain_ipoker_xml_num_max2dec(gbb_raw, true) {
            return false;
        }
        let Some(bb_val) = parse_plain_ipoker_xml_num(gbb_raw).filter(|&v| v > 0.0) else {
            return false;
        };
        let Some(gsb_raw) = extract_xml_tag_text(ggen, "smallblind") else {
            return false;
        };
        if !is_plain_ipoker_xml_num_max2dec(gsb_raw, true) {
            return false;
        }
        let Some(sb_val) = parse_plain_ipoker_xml_num(gsb_raw).filter(|&v| v > 0.0) else {
            return false;
        };
        if sb_val > bb_val {
            return false;
        }
        if let Some(rake_raw) = extract_xml_tag_text(ggen, "rake")
            .or_else(|| extract_xml_tag_text(gbody, "rake"))
        {
            if !rake_raw.trim().is_empty()
                && !parse_plain_ipoker_xml_num(rake_raw).is_some_and(|v| v == 0.0)
            {
                return false;
            }
        }
        if let Some(rake_amt_raw) = extract_xml_tag_text(gbody, "rakeamount") {
            if !rake_amt_raw.trim().is_empty()
                && !parse_plain_ipoker_xml_num(rake_amt_raw).is_some_and(|v| v == 0.0)
            {
                return false;
            }
        }

        // Validate every `<player ...>` element inside `<game>` (`/<player ([^>]*?)\/?>/`).
        let mut player_left: HashMap<String, f64> = HashMap::new();
        let mut player_win_units: HashMap<u8, i64> = HashMap::new();
        let mut raw_win_sum_i: i128 = 0;
        let mut player_count = 0usize;
        let mut ppos = 0usize;
        while let Some(pstart) = find_next_xml_element(gbody, ppos, "player") {
            if gbody.as_bytes().get(pstart + 7) != Some(&b' ')
                || gbody
                    .as_bytes()
                    .get(pstart + 8)
                    .is_some_and(u8::is_ascii_whitespace)
            {
                return false;
            }
            let Some(gt_rel) = gbody[pstart..].find('>') else {
                return false;
            };
            let tag_inner = gbody[pstart + 7..pstart + gt_rel].trim_end_matches('/');
            ppos = pstart + gt_rel + 1;
            let Some(seat_s) = xml_double_quoted_attr(tag_inner, "seat") else {
                return false;
            };
            let Ok(seat_no) = seat_s.trim().parse::<u8>() else {
                return false;
            };
            if seat_no < 1 {
                return false;
            }
            let Some(name_s) = xml_double_quoted_attr(tag_inner, "name") else {
                return false;
            };
            let pname = unescape_xml_entities(name_s);
            if pname.is_empty() || pname != pname.trim() || player_left.contains_key(&pname) {
                return false;
            }
            let Some(chips_s) = xml_double_quoted_attr(tag_inner, "chips") else {
                return false;
            };
            if !is_plain_ipoker_xml_num_max2dec(chips_s, false) {
                return false;
            }
            let Some(chips_f64) = parse_plain_ipoker_xml_num(chips_s) else {
                return false;
            };
            let mut win_u: i64 = 0;
            if let Some(win_s) = xml_double_quoted_attr(tag_inner, "win") {
                if !win_s.trim().is_empty() {
                    if !is_plain_ipoker_xml_num_max2dec(win_s, false) {
                        return false;
                    }
                    let Some(wu) = parse_units(win_s.trim()) else {
                        return false;
                    };
                    win_u = wu;
                    raw_win_sum_i += wu as i128;
                }
            }
            if let Some(ra_s) = xml_double_quoted_attr(tag_inner, "rakeamount") {
                if !ra_s.trim().is_empty()
                    && !parse_plain_ipoker_xml_num(ra_s).is_some_and(|v| v == 0.0)
                {
                    return false;
                }
            }
            player_left.insert(pname, chips_f64);
            player_win_units.insert(seat_no, win_u);
            player_count += 1;
        }
        if player_count < 2 || (is_cash && player_count > 6) {
            return false;
        }
        // Reject gross win attributes containing uncalled returns so worker never double-counts (`R17-P1-25`).
        let mut canon_collect_sum_i: i128 = 0;
        let mut canon_collect_by_seat: HashMap<u8, i64> = HashMap::new();
        for ev in &stored.events {
            if ActionKind::from_u8(ev.action) == ActionKind::Collect && ev.amount > 0 {
                canon_collect_sum_i += ev.amount as i128;
                if let Some(p) = stored.players.iter().find(|p| p.seat_idx == ev.actor_seat) {
                    *canon_collect_by_seat.entry(p.seat_no).or_insert(0) += ev.amount;
                }
            }
        }
        if raw_win_sum_i != canon_collect_sum_i {
            return false;
        }
        for (sno, wu) in &player_win_units {
            if canon_collect_by_seat.get(sno).copied().unwrap_or(0) != *wu {
                return false;
            }
        }

        // Validate every `<round no="(\d+)">([\s\S]*?)<\/round>` and nested `<cards ...>` / `<action .../>`.
        let mut found_hero_pocket_in_round1 = false;
        let mut cards_in_rounds = 0usize;
        let mut actions_in_rounds = 0usize;
        let mut parsed_rounds: Vec<(u32, bool, Vec<(u32, String, u16, f64)>)> = Vec::new();
        let mut rpos = 0usize;
        while let Some(rstart) = find_next_xml_element(gbody, rpos, "round") {
            let Some(rno_rest) = gbody[rstart..].strip_prefix("<round no=\"") else {
                return false;
            };
            let Some(rno_end) = rno_rest.find('"') else {
                return false;
            };
            let rno_val = &rno_rest[..rno_end];
            let Ok(rno_num) = rno_val.parse::<u32>() else {
                return false;
            };
            if rno_val.is_empty()
                || !rno_val.bytes().all(|b| b.is_ascii_digit())
                || !rno_rest[rno_end + 1..].starts_with('>')
            {
                return false;
            }
            let body_start = rstart + "<round no=\"".len() + rno_end + 2;
            let Some(end_rel) = gbody[body_start..].find("</round>") else {
                return false;
            };
            let rbody = &gbody[body_start..body_start + end_rel];
            if find_next_xml_element(rbody, 0, "round").is_some() {
                return false;
            }
            rpos = body_start + end_rel + "</round>".len();

            let mut round_has_board = false;
            let mut cpos = 0usize;
            while let Some(cstart) = find_next_xml_element(rbody, cpos, "cards") {
                cards_in_rounds += 1;
                if rbody.as_bytes().get(cstart + 6) != Some(&b' ')
                    || rbody
                        .as_bytes()
                        .get(cstart + 7)
                        .is_some_and(u8::is_ascii_whitespace)
                {
                    return false;
                }
                let Some(cgt) = rbody[cstart..].find('>') else {
                    return false;
                };
                let cattrs = &rbody[cstart + 6..cstart + cgt];
                let cbody_start = cstart + cgt + 1;
                let Some(cend) = rbody[cbody_start..].find("</cards>") else {
                    return false;
                };
                let cbody = rbody[cbody_start..cbody_start + cend].trim();
                if cbody.contains('<') {
                    return false;
                }
                cpos = cbody_start + cend + "</cards>".len();
                let Some(ctype) = xml_double_quoted_attr(cattrs, "type") else {
                    return false;
                };
                let ctoks: Vec<&str> = cbody.split_whitespace().collect();
                match ctype {
                    "Pocket" => {
                        let Some(cplayer) = xml_double_quoted_attr(cattrs, "player") else {
                            return false;
                        };
                        let cp_unesc = unescape_xml_entities(cplayer);
                        if cp_unesc.is_empty() || cp_unesc != cp_unesc.trim() {
                            return false;
                        }
                        let all_x = !ctoks.is_empty() && ctoks.iter().all(|&t| t == "X");
                        if rno_val != "1" {
                            // Revealed pockets outside round 1 are dropped by `ipoker-xml.mjs` (`R17-P1-23`).
                            if !ctoks.is_empty() && !all_x {
                                return false;
                            }
                        } else if cp_unesc == want {
                            if ctoks.len() != 2
                                || cbody.contains('X')
                                || !ctoks.iter().all(|t| is_valid_ipoker_xml_card_token(t))
                            {
                                return false;
                            }
                            found_hero_pocket_in_round1 = true;
                        } else if !ctoks.is_empty()
                            && !all_x
                            && !ctoks.iter().all(|t| is_valid_ipoker_xml_card_token(t))
                        {
                            return false;
                        }
                    }
                    "Flop" => {
                        if ctoks.len() != 3
                            || !ctoks.iter().all(|t| is_valid_ipoker_xml_card_token(t))
                        {
                            return false;
                        }
                        round_has_board = true;
                    }
                    "Turn" | "River" => {
                        if ctoks.len() != 1 || !is_valid_ipoker_xml_card_token(ctoks[0]) {
                            return false;
                        }
                        round_has_board = true;
                    }
                    _ => return false,
                }
            }

            let mut round_actions = Vec::new();
            let mut apos = 0usize;
            while let Some(astart) = find_next_xml_element(rbody, apos, "action") {
                actions_in_rounds += 1;
                if rbody.as_bytes().get(astart + 7) != Some(&b' ')
                    || rbody
                        .as_bytes()
                        .get(astart + 8)
                        .is_some_and(u8::is_ascii_whitespace)
                {
                    return false;
                }
                let Some(agt) = rbody[astart..].find('>') else {
                    return false;
                };
                let ainner = &rbody[astart + 7..astart + agt];
                if !ainner.ends_with('/') {
                    return false;
                }
                let aattrs = &ainner[..ainner.len() - 1];
                apos = astart + agt + 1;
                let Some(no_s) = xml_double_quoted_attr(aattrs, "no") else {
                    return false;
                };
                let Ok(no_val) = no_s.parse::<u32>() else {
                    return false;
                };
                if no_s.is_empty() || !no_s.bytes().all(|b| b.is_ascii_digit()) {
                    return false;
                }
                let Some(aplayer_raw) = xml_double_quoted_attr(aattrs, "player") else {
                    return false;
                };
                let aplayer = unescape_xml_entities(aplayer_raw);
                if aplayer.is_empty() || aplayer != aplayer.trim() || !player_left.contains_key(&aplayer) {
                    return false;
                }
                let Some(tp_s) = xml_double_quoted_attr(aattrs, "type") else {
                    return false;
                };
                let Ok(tp_val) = tp_s.trim().parse::<u16>() else {
                    return false;
                };
                if is_cash && matches!(tp_val, 6 | 15) {
                    return false;
                }
                if !matches!(tp_val, 0 | 1 | 2 | 3 | 4 | 5 | 7 | 15 | 23) {
                    return false;
                }
                let Some(sum_s) = xml_double_quoted_attr(aattrs, "sum") else {
                    return false;
                };
                if !is_plain_ipoker_xml_num_max2dec(sum_s, false) {
                    return false;
                }
                let Some(sum_v) = parse_plain_ipoker_xml_num(sum_s) else {
                    return false;
                };
                round_actions.push((no_val, aplayer, tp_val, sum_v));
            }
            parsed_rounds.push((rno_num, round_has_board, round_actions));
        }
        if cards_in_rounds != count_xml_elements(gbody, "cards")
            || actions_in_rounds != count_xml_elements(gbody, "action")
            || !found_hero_pocket_in_round1
        {
            return false;
        }
        // Replicate `ipoker-xml.mjs` `type=23` and `type=7` state machine (`R17-P1-26`).
        parsed_rounds.sort_by_key(|r| r.0);
        let mut street: HashMap<String, f64> = HashMap::new();
        let mut max_bet: f64 = 0.0;
        for (_, has_board, mut acts) in parsed_rounds {
            if has_board {
                street.clear();
                max_bet = 0.0;
            }
            acts.sort_by_key(|a| a.0);
            for (_, who, tp, v) in acts {
                match tp {
                    15 => {
                        if let Some(l) = player_left.get_mut(&who) {
                            *l -= v;
                        }
                    }
                    1 | 2 | 3 => {
                        if let Some(l) = player_left.get_mut(&who) {
                            *l -= v;
                        }
                        let st = street.entry(who).or_insert(0.0);
                        *st += v;
                        if *st > max_bet {
                            max_bet = *st;
                        }
                    }
                    5 | 23 | 7 => {
                        let before = *street.get(&who).unwrap_or(&0.0);
                        let cur_left = *player_left.get(&who).unwrap_or(&0.0);
                        let add = if tp == 23 {
                            (v - before).max(0.0)
                        } else if tp == 7 {
                            cur_left.max(0.0)
                        } else {
                            v
                        };
                        let to = before + add;
                        if tp == 23
                            && (to <= max_bet + 1e-9 || (max_bet <= 1e-9 && before > 1e-9))
                        {
                            return false;
                        }
                        if tp == 7 && (v <= 0.0 || (v - cur_left).abs() > 1e-6) {
                            return false;
                        }
                        if let Some(l) = player_left.get_mut(&who) {
                            *l -= add;
                        }
                        street.insert(who, to);
                        if to > max_bet + 1e-9 {
                            max_bet = to;
                        }
                    }
                    _ => {}
                }
            }
        }
        game_count += 1;
        gpos = gbody_start + gend_rel + "</game>".len();
    }
    game_count == 1
}

fn header_starts_with_ps_datetime(s: &str) -> bool {
    let b = s.as_bytes();
    let is_d = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
    if b.len() < 18
        || !(is_d(0) && is_d(1) && is_d(2) && is_d(3))
        || b[4] != b'/'
        || !(is_d(5) && is_d(6))
        || b[7] != b'/'
        || !(is_d(8) && is_d(9))
        || !b[10].is_ascii_whitespace()
    {
        return false;
    }
    let mut idx = 11;
    while idx < b.len() && b[idx].is_ascii_whitespace() {
        idx += 1;
    }
    let mut h_digits = 0usize;
    while idx < b.len() && b[idx].is_ascii_digit() {
        h_digits += 1;
        idx += 1;
    }
    if !(1..=2).contains(&h_digits) || b.get(idx) != Some(&b':') {
        return false;
    }
    idx += 1;
    is_d(idx) && is_d(idx + 1) && b.get(idx + 2) == Some(&b':') && is_d(idx + 3) && is_d(idx + 4)
}

fn header_has_ascii_word_ci(haystack: &str, word: &[u8]) -> bool {
    let hb = haystack.as_bytes();
    if word.is_empty() || hb.len() < word.len() {
        return false;
    }
    let is_w = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    for i in 0..=(hb.len() - word.len()) {
        if hb[i..i + word.len()].eq_ignore_ascii_case(word)
            && (i == 0 || !is_w(hb[i - 1]))
            && (i + word.len() == hb.len() || !is_w(hb[i + word.len()]))
        {
            return true;
        }
    }
    false
}

fn cash_header_has_non_nlh(l0: &str) -> bool {
    let lo = l0.to_ascii_lowercase();
    if [
        b"omaha".as_slice(),
        b"plo",
        b"plo4",
        b"plo5",
        b"plo6",
        b"shortdeck",
        b"stud",
        b"razz",
        b"badugi",
        b"courchevel",
        b"aof",
    ]
    .iter()
    .any(|kw| header_has_ascii_word_ci(&lo, kw))
    {
        return true;
    }
    if lo.contains("6+") || lo.contains("short deck") || lo.contains("fixed limit") || lo.contains("all-in or fold") {
        return true;
    }
    false
}

fn parse_valid_cash_blinds_no_ante(blinds: &str) -> bool {
    let lo = blinds.to_ascii_lowercase();
    if lo.contains("ante") || blinds.contains(',') {
        return false;
    }
    let parts: Vec<&str> = blinds.split('/').map(str::trim).filter(|p| !p.is_empty()).collect();
    if parts.len() != 2 {
        return false;
    }
    let parse_clean_num = |s: &str| -> Option<f64> {
        let cleaned: String = s.chars().filter(|c| c.is_ascii_digit() || *c == '.').collect();
        parse_plain_ipoker_xml_num(&cleaned).filter(|&v| v > 0.0)
    };
    let (Some(sb), Some(bb)) = (parse_clean_num(parts[0]), parse_clean_num(parts[1])) else {
        return false;
    };
    bb >= sb
}

fn parse_ps_cash_head_id_for_prefix<'a>(l0: &'a str, prefix: &str) -> Option<&'a str> {
    if header_has_ascii_word_ci(l0, b"ante")
        || l0.to_ascii_lowercase().contains("tournament #")
        || cash_header_has_non_nlh(l0)
    {
        return None;
    }
    let after_pfx = l0
        .get(..prefix.len())
        .filter(|h| h.eq_ignore_ascii_case(prefix))
        .map(|_| &l0[prefix.len()..])?;
    let (id_part, after_colon) = after_pfx.split_once(':')?;
    if id_part.is_empty()
        || !id_part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    if !after_colon.as_bytes().first().is_some_and(u8::is_ascii_whitespace) {
        return None;
    }
    let after_colon_ws = after_colon.trim_start();
    const GAME_NAME: &str = "Hold'em No Limit";
    let after_game = after_colon_ws
        .get(..GAME_NAME.len())
        .filter(|h| h.eq_ignore_ascii_case(GAME_NAME))
        .map(|_| &after_colon_ws[GAME_NAME.len()..])?;
    if !after_game.as_bytes().first().is_some_and(u8::is_ascii_whitespace) {
        return None;
    }
    let after_game_ws = after_game.trim_start();
    let inside = after_game_ws.strip_prefix('(')?;
    let close = inside.find(')')?;
    if !parse_valid_cash_blinds_no_ante(&inside[..close]) {
        return None;
    }
    let after_parens = inside[close + 1..].trim_start();
    let after_dash = after_parens.strip_prefix('-')?;
    if !header_starts_with_ps_datetime(after_dash.trim_start()) {
        return None;
    }
    Some(id_part)
}

fn parse_vychitka_cash_table_name(l1: &str) -> Option<&str> {
    const TABLE_OPEN: &str = "table '";
    let after_open = l1
        .get(..TABLE_OPEN.len())
        .filter(|h| h.eq_ignore_ascii_case(TABLE_OPEN))
        .map(|_| &l1[TABLE_OPEN.len()..])?;
    let close_quote = after_open.find('\'')?;
    let tname = &after_open[..close_quote];
    let rest = &after_open[close_quote + 1..];
    let rest_lo = rest.to_ascii_lowercase();
    let mut spos = 0usize;
    let mut found_seat = false;
    while let Some(rel) = rest_lo[spos..].find("seat #") {
        let abs = spos + rel + "seat #".len();
        let after_hash = &rest_lo[abs..];
        let digits = after_hash.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 && after_hash[digits..].starts_with(" is the button") {
            found_seat = true;
            break;
        }
        spos = abs;
    }
    found_seat.then_some(tname)
}

fn is_winamax_dash_hand_id(id_raw: &str) -> bool {
    let b = id_raw.as_bytes();
    let stripped = if b.len() >= 3 && b[0].is_ascii_uppercase() && b[1].is_ascii_uppercase() && b[2].is_ascii_digit() {
        &id_raw[2..]
    } else {
        id_raw
    };
    let mut parts = stripped.split('-');
    let (Some(p0), Some(p1), Some(p2), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    p0.len() >= 10
        && p0.bytes().all(|c| c.is_ascii_digit())
        && !p1.is_empty()
        && p1.bytes().all(|c| c.is_ascii_digit())
        && !p2.is_empty()
        && p2.bytes().all(|c| c.is_ascii_digit())
}

fn line_has_claw_seat_prefix(line: &str) -> bool {
    let Some(after_s) = line.strip_prefix("Seat ") else {
        return false;
    };
    let dlen = after_s.bytes().take_while(|b| b.is_ascii_digit()).count();
    dlen > 0 && after_s[dlen..].starts_with(": CLAW_")
}

fn vychitka_worker_detected_ps_cash_room(
    id_part: &str,
    table_name: &str,
    clean_raw: &str,
) -> Option<Room> {
    let mut detected = if is_winamax_dash_hand_id(id_part) {
        Some(Room::Winamax)
    } else if table_name.starts_with("CHC_") || table_name.starts_with("BON ") {
        Some(Room::Chico)
    } else if table_name.starts_with("IP_") {
        Some(Room::IPoker)
    } else if table_name.starts_with("WPN_") {
        Some(Room::Wpn)
    } else if table_name.starts_with("CGG_") {
        Some(Room::ClubGG)
    } else if table_name.starts_with("CPR_") {
        Some(Room::CoinPoker)
    } else if table_name.starts_with("PBRS_") {
        None
    } else {
        Some(Room::PokerStars)
    };
    if clean_raw.lines().any(line_has_claw_seat_prefix) {
        detected = Some(Room::ClawPoker);
    }
    detected
}

fn coinpoker_nlh_head_ok(l0: &str) -> bool {
    if header_has_ascii_word_ci(l0, b"ante")
        || l0.to_ascii_lowercase().contains("tournament #")
        || cash_header_has_non_nlh(l0)
    {
        return false;
    }
    let Some(after_hash) = l0.strip_prefix("CoinPoker Hand #") else {
        return false;
    };
    let Some((id_part, after_colon)) = after_hash.split_once(':') else {
        return false;
    };
    if id_part.is_empty() || !id_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if !after_colon.as_bytes().first().is_some_and(u8::is_ascii_whitespace) {
        return false;
    }
    let after_nlh = after_colon.trim_start();
    let Some(rest) = after_nlh
        .strip_prefix("NLH")
        .or_else(|| after_nlh.strip_prefix("nlh"))
    else {
        return false;
    };
    if !rest.as_bytes().first().is_some_and(u8::is_ascii_whitespace) {
        return false;
    }
    let rest = rest.trim_start();
    let Some(inside) = rest.strip_prefix('(') else {
        return false;
    };
    let Some(close) = inside.find(')') else {
        return false;
    };
    if !parse_valid_cash_blinds_no_ante(&inside[..close]) {
        return false;
    }
    let after_parens = &inside[close + 1..];
    if !after_parens.as_bytes().first().is_some_and(u8::is_ascii_whitespace) {
        return false;
    }
    header_starts_with_ps_datetime(after_parens.trim_start())
}

fn first_two_nonempty_lines_preserve_indent(raw: &str) -> (&str, &str) {
    let mut it = raw
        .lines()
        .enumerate()
        .map(|(idx, l)| {
            let s = if idx == 0 {
                l.trim_start_matches('\u{feff}')
            } else {
                l
            };
            s.trim_end()
        })
        .filter(|l| !l.is_empty());
    let l0 = it.next().unwrap_or("");
    let l1 = it.next().unwrap_or("");
    (l0, l1)
}

fn token_has_european_decimal_comma(tok: &str) -> bool {
    let stripped: String = tok
        .chars()
        .skip_while(|c| !c.is_ascii_digit() && *c != ',' && *c != '.')
        .collect();
    let trimmed = stripped.trim_end_matches(|c: char| !c.is_ascii_digit() && c != ',' && c != '.');
    if trimmed.contains('.') || !trimmed.contains(',') {
        return false;
    }
    if let Some((pre, frac)) = trimmed.rsplit_once(',') {
        !pre.is_empty()
            && pre.bytes().all(|b| b.is_ascii_digit() || b == b',')
            && !frac.is_empty()
            && frac.len() <= 2
            && frac.bytes().all(|b| b.is_ascii_digit())
    } else {
        false
    }
}

fn monetary_slice_has_comma_or_spaced_thousands(s: &str) -> bool {
    let toks: Vec<&str> = s.split_whitespace().collect();
    for (idx, &tok) in toks.iter().enumerate() {
        if token_has_european_decimal_comma(tok) {
            return true;
        }
        if idx + 1 < toks.len() {
            let t0 = tok.trim_end_matches(|c: char| matches!(c, ',' | ';'));
            let t1 = toks[idx + 1];
            let ends_digit = t0.bytes().next_back().is_some_and(|b| b.is_ascii_digit());
            let starts_digit = t1.bytes().next().is_some_and(|b| b.is_ascii_digit());
            if ends_digit && starts_digit {
                return true;
            }
        }
    }
    false
}

fn is_strict_ps_card_pair(inside: &str) -> bool {
    let b = inside.as_bytes();
    let is_rank = |c: u8| matches!(c, b'2'..=b'9' | b'T' | b'J' | b'Q' | b'K' | b'A');
    let is_suit = |c: u8| matches!(c, b'c' | b'd' | b'h' | b's');
    b.len() == 5
        && is_rank(b[0])
        && is_suit(b[1])
        && b[2] == b' '
        && is_rank(b[3])
        && is_suit(b[4])
}

fn raw_ps_cash_body_compatible_with_vychitka(
    clean_raw: &str,
    room: Room,
    hero_nick: &str,
) -> bool {
    let want = hero_nick.trim();
    if want.is_empty() {
        return false;
    }
    let mut dealt_matches = 0usize;
    let mut saw_other_dealt = false;
    for (idx, line) in clean_raw.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            return false;
        }
        if idx >= 2 && room != Room::ClawPoker && line_has_claw_seat_prefix(line) {
            return false;
        }
        if let Some(rest) = line.strip_prefix("Dealt to ") {
            let Some(lb) = rest.rfind(" [") else {
                continue;
            };
            let Some(rb_rel) = rest[lb + 2..].find(']') else {
                continue;
            };
            let inside = &rest[lb + 2..lb + 2 + rb_rel];
            if !is_strict_ps_card_pair(inside) || !rest[lb + 2 + rb_rel + 1..].trim().is_empty() {
                if looks_like_two_cards(inside.trim()) {
                    return false;
                }
                continue;
            }
            if &rest[..lb] == want {
                dealt_matches += 1;
            } else {
                saw_other_dealt = true;
            }
            continue;
        }
        if idx >= 2 && line.starts_with("Seat ") {
            if let Some(in_chips) = line.rfind(" in chips") {
                if let Some(lp) = line[..in_chips].rfind(" (") {
                    let raw_stack = line[lp + 2..in_chips].trim();
                    if raw_stack.is_empty()
                        || raw_stack.chars().any(char::is_whitespace)
                        || token_has_european_decimal_comma(raw_stack)
                    {
                        return false;
                    }
                    let tail = &line[in_chips..];
                    if tail.contains("bounty") && monetary_slice_has_comma_or_spaced_thousands(tail) {
                        return false;
                    }
                }
            }
            continue;
        }
        if let Some(after_unc) = line.strip_prefix("Uncalled bet (") {
            let amt_s = after_unc.split(')').next().unwrap_or("");
            if amt_s.chars().any(char::is_whitespace) || token_has_european_decimal_comma(amt_s) {
                return false;
            }
            continue;
        }
        if line.starts_with("Total pot") || line.starts_with("Main pot") {
            if monetary_slice_has_comma_or_spaced_thousands(line) {
                return false;
            }
            continue;
        }
        if let Some((_, post_col)) = line.split_once(" collected ") {
            let amt_part = post_col.split(" from").next().unwrap_or(post_col);
            if monetary_slice_has_comma_or_spaced_thousands(amt_part) {
                return false;
            }
            continue;
        }
        for (col_pos, _) in line.match_indices(": ") {
            let act_tail = &line[col_pos + 2..];
            let is_money_act = [
                "posts small blind ",
                "posts big blind ",
                "posts the small blind ",
                "posts the big blind ",
                "calls ",
                "bets ",
                "raises ",
                "RETURN ",
                "ALLIN ",
            ]
            .iter()
            .any(|kw| act_tail.starts_with(kw));
            if is_money_act && monetary_slice_has_comma_or_spaced_thousands(act_tail) {
                return false;
            }
        }
    }
    dealt_matches == 1 && !saw_other_dealt
}

fn has_two_slash_parts_no_ante(blinds: &str) -> bool {
    let lower = blinds.to_ascii_lowercase();
    if lower.contains("ante") {
        return false;
    }
    let mut parts = blinds.split('/').map(str::trim).filter(|p| !p.is_empty());
    parts.next().is_some() && parts.next().is_some() && parts.next().is_none()
}

fn parens_inner(s: &str) -> Option<&str> {
    let l = s.find('(')?;
    let r = s[l + 1..].find(')')?;
    Some(&s[l + 1..l + 1 + r])
}

fn starts_with_h2n_head_line(l0: &str) -> bool {
    const H2N_PREFIXES: &[&str] = &[
        "Chico Hand #",
        "IPoker Hand #",
        "Winning Poker Network Hand #",
        "ClubGG Hand #",
        "GG Network Hand #",
    ];
    let Some(pref) = H2N_PREFIXES.iter().find(|p| l0.starts_with(*p)) else {
        return false;
    };
    let after_num = &l0[pref.len()..];
    let Some((id_tok, rest)) = after_num.split_once(':') else {
        return false;
    };
    !id_tok.is_empty()
        && id_tok.bytes().all(|b| b.is_ascii_digit())
        && rest.trim_start().starts_with("Tournament #")
        && rest.contains(" - Level")
}

fn normalize_888_banner_if_needed(raw: &str) -> String {
    let mut out = Vec::new();
    let mut patched = false;
    for line in raw.lines() {
        let clean = line.trim_start_matches('\u{feff}').trim_end_matches('\r');
        if !patched {
            if let Some(rest) = clean.strip_prefix("***** Hand History for Game ") {
                patched = true;
                out.push(format!("***** 888poker Hand History for Game {rest}"));
                continue;
            }
        }
        out.push(clean.to_string());
    }
    out.join("\n").trim().to_string()
}

fn normalize_wpn_tabs_for_vychitka(raw: &str) -> String {
    raw.lines()
        .map(|l| l.trim_end_matches('\r').replace('\t', " "))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn try_format_native_raw_for_vychitka(
    stored: &StoredHand,
    hero_nick: &str,
    disc: BulochkaDiscipline,
) -> Option<(VychitkaUploadBucket, String)> {
    let raw_trimmed = stored.raw_text.trim_start_matches('\u{feff}').trim();
    if raw_trimmed.is_empty() {
        return None;
    }
    let is_cash = disc.is_cash();
    let room = Room::from_u8(stored.hand.room_id);

    // 1. iPoker XML (`<root>` or `<session ...>`)
    if raw_trimmed.starts_with('<') {
        if room != Room::IPoker {
            return None;
        }
        let xml_clean = strip_leading_xml_prolog(raw_trimmed);
        let is_root = xml_clean.starts_with("<root>");
        let is_sess = xml_clean.starts_with("<session ") || xml_clean.starts_with("<session>");
        if (!is_root && !is_sess) || !xml_clean.contains("<general>") {
            return None;
        }
        let raw_tour = extract_xml_tag_text(&xml_clean, "tournamentcode").unwrap_or("");
        let raw_name = extract_xml_tag_text(&xml_clean, "tournamentname").unwrap_or("");
        let raw_buy = extract_xml_tag_text(&xml_clean, "buyin").unwrap_or("");
        let xml_looks_cash = (raw_tour.is_empty() || raw_tour == "0")
            && raw_name.is_empty()
            && raw_buy.is_empty();
        if is_cash != xml_looks_cash {
            return None;
        }
        if !ipoker_xml_compatible_with_vychitka(stored, &xml_clean, hero_nick, is_cash) {
            return None;
        }
        let bucket = if is_root {
            VychitkaUploadBucket::RawIpokerXmlRoot
        } else {
            VychitkaUploadBucket::RawIpokerXmlSession
        };
        return Some((bucket, xml_clean));
    }

    if !raw_text_matches_vychitka_hero_text(raw_trimmed, hero_nick) {
        return None;
    }
    let clean_raw = stored
        .raw_text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .collect::<Vec<_>>()
        .join("\n")
        .trim_matches('\n')
        .to_string();
    let (l0, l1) = first_two_nonempty_lines_preserve_indent(&clean_raw);

    // 2. H2N3 export header (`GG Network Hand #`, `IPoker Hand #`, `Winning Poker Network Hand #`, `Chico Hand #`, `ClubGG Hand #`)
    if !is_cash && starts_with_h2n_head_line(l0) && clean_raw.contains("*** SUMMARY ***") {
        return Some((VychitkaUploadBucket::RawH2n, clean_raw));
    }

    // 3. ClawPoker (`ClawPoker Hand #...`)
    if l0.starts_with("ClawPoker Hand #") && clean_raw.contains("*** SUMMARY ***") {
        let ok = if is_cash {
            parse_ps_cash_head_id_for_prefix(l0, "ClawPoker Hand #").is_some()
                && parse_vychitka_cash_table_name(l1).is_some()
                && raw_ps_cash_body_compatible_with_vychitka(&clean_raw, room, hero_nick)
        } else {
            l0.contains("Tournament #") && l0.contains("Hold'em No Limit")
        };
        if ok {
            return Some((VychitkaUploadBucket::RawClawPoker, clean_raw));
        }
    }

    // 4. PokerStars syntax & tracker exports (`PokerStars [Zoom ]Hand #...`, `TABLE_ROOM` prefixes)
    let ps_pfx_opt = if l0.starts_with("PokerStars Hand #") {
        Some("PokerStars Hand #")
    } else if l0.starts_with("PokerStars Zoom Hand #") {
        Some("PokerStars Zoom Hand #")
    } else {
        None
    };
    if let Some(ps_pfx) = ps_pfx_opt.filter(|_| clean_raw.contains("*** SUMMARY ***")) {
        if is_cash {
            if let Some(id_part) = parse_ps_cash_head_id_for_prefix(l0, ps_pfx) {
                if let Some(tname) = parse_vychitka_cash_table_name(l1) {
                    if vychitka_worker_detected_ps_cash_room(id_part, tname, &clean_raw) == Some(room)
                        && raw_ps_cash_body_compatible_with_vychitka(&clean_raw, room, hero_nick)
                    {
                        return Some((VychitkaUploadBucket::RawPokerStars, clean_raw));
                    }
                }
            }
        } else if l0.contains("Tournament #")
            && l0.contains("Hold'em No Limit")
            && !matches!(room, Room::GGPoker | Room::Winamax | Room::Poker888 | Room::PartyPoker)
        {
            return Some((VychitkaUploadBucket::RawPokerStars, clean_raw));
        }
    }

    match room {
        Room::Winamax if clean_raw.contains("*** SUMMARY ***") => {
            if is_cash {
                if l0.starts_with("Winamax Poker - CashGame - HandId: #")
                    && l0.contains("Holdem no limit (")
                    && parens_inner(l0).is_some_and(has_two_slash_parts_no_ante)
                    && (l1.starts_with("Table '") || l1.starts_with("Table: '"))
                    && l1.contains(" is the button")
                {
                    return Some((VychitkaUploadBucket::RawWinamax, clean_raw));
                }
            } else if l0.starts_with("Winamax Poker - Tournament")
                && l0.contains(" buyIn: ")
                && l0.contains(" level: ")
                && l0.contains("HandId: #")
                && l0.contains("Holdem no limit (")
                && (l1.starts_with("Table '") || l1.starts_with("Table: '"))
                && l1.contains(" is the button")
            {
                return Some((VychitkaUploadBucket::RawWinamax, clean_raw));
            }
            None
        }
        Room::GGPoker if clean_raw.contains("*** SUMMARY ***") => {
            if is_cash {
                if parse_ps_cash_head_id_for_prefix(l0, "Poker Hand #").is_some()
                    && parse_vychitka_cash_table_name(l1).is_some()
                    && raw_ps_cash_body_compatible_with_vychitka(&clean_raw, room, hero_nick)
                {
                    return Some((VychitkaUploadBucket::RawGgPoker, clean_raw));
                }
            } else if let Some(after_hash) = l0.strip_prefix("Poker Hand #") {
                let mut b = after_hash.bytes();
                let two_alpha_digit = b.next().is_some_and(|c| c.is_ascii_uppercase())
                    && b.next().is_some_and(|c| c.is_ascii_uppercase())
                    && b.next().is_some_and(|c| c.is_ascii_digit());
                if two_alpha_digit && l0.contains("Tournament #") && l0.contains("Hold'em No Limit")
                {
                    return Some((VychitkaUploadBucket::RawGgPoker, clean_raw));
                }
            }
            None
        }
        Room::Wpn if clean_raw.contains("*** SUMMARY ***") => {
            let norm = normalize_wpn_tabs_for_vychitka(&clean_raw);
            let (wl0, wl1) = first_two_nonempty_lines_preserve_indent(&norm);
            if !wl0.starts_with("Game Hand #") {
                return None;
            }
            if is_cash {
                if (wl0.contains(" - Holdem(No Limit) - ") || wl0.contains(" - Holdem (No Limit) - "))
                    && !wl0.contains("Tournament #")
                    && wl1.starts_with("Table '")
                    && wl1.contains(" is the button")
                {
                    return Some((VychitkaUploadBucket::RawWpn, norm));
                }
            } else if wl0.contains(" - Tournament #")
                && (wl0.contains("Holdem(No Limit) - Level ")
                    || wl0.contains("Holdem (No Limit) - Level "))
            {
                return Some((VychitkaUploadBucket::RawWpn, norm));
            }
            None
        }
        Room::Poker888
            if (l0.starts_with("#Game No")
                || l0.starts_with("***** 888poker Hand History for Game ")
                || l0.starts_with("***** Hand History for Game "))
                && clean_raw.contains("Blinds No Limit Holdem - ***")
                && clean_raw.contains("** Dealing down cards **")
                && clean_raw.contains("** Summary **") =>
        {
            if is_cash {
                if !clean_raw.contains("Tournament #")
                    && clean_raw.lines().any(|l| {
                        let t = l.trim();
                        t.starts_with("Table ") && t.to_ascii_lowercase().contains(" max")
                    })
                {
                    return Some((VychitkaUploadBucket::Raw888, clean_raw));
                }
            } else {
                // `convert-888.mjs` expects numeric stacks without currency symbols in `Seat N: nick ( stack )`
                // and `***** 888poker Hand History for Game` (or `#Game No`).
                let has_tour = clean_raw.lines().any(|l| {
                    let t = l.trim();
                    t.starts_with("Tournament #") && t.contains(" - Table #") && t.contains(" Max")
                });
                let seats_numeric = clean_raw
                    .lines()
                    .filter(|l| l.trim_start().starts_with("Seat ") && l.contains('('))
                    .all(|l| {
                        let Some(in_p) = parens_inner(l) else {
                            return false;
                        };
                        let t = in_p.trim();
                        !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit() || b == b',' || b == b'.')
                    });
                if has_tour && seats_numeric {
                    return Some((
                        VychitkaUploadBucket::Raw888,
                        normalize_888_banner_if_needed(&clean_raw),
                    ));
                }
            }
            None
        }
        Room::CoinPoker if clean_raw.contains("*** SUMMARY ***") => {
            if is_cash {
                let ps_like_ok =
                    parse_ps_cash_head_id_for_prefix(l0, "CoinPoker Hand #").is_some()
                        && parse_vychitka_cash_table_name(l1).is_some();
                let cp_nlh_ok =
                    coinpoker_nlh_head_ok(l0) && parse_vychitka_cash_table_name(l1).is_some();
                if (ps_like_ok || cp_nlh_ok)
                    && raw_ps_cash_body_compatible_with_vychitka(&clean_raw, room, hero_nick)
                {
                    return Some((VychitkaUploadBucket::RawCoinPoker, clean_raw));
                }
            } else if l0.starts_with("CoinPoker Hand #")
                && l0.contains(": Tournament #")
                && l0.contains("Hold'em No Limit")
            {
                return Some((VychitkaUploadBucket::RawCoinPoker, clean_raw));
            }
            None
        }
        _ => None,
    }
}

fn vychitka_h2n_mtt_room_prefix(room: Room) -> Option<&'static str> {
    match room {
        Room::GGPoker => Some("GG Network"),
        Room::Winamax => Some("Winamax"),
        Room::Poker888 => Some("888poker"),
        Room::IPoker => Some("IPoker"),
        Room::Wpn => Some("Winning Poker Network"),
        Room::CoinPoker => Some("CoinPoker"),
        Room::Chico => Some("Chico"),
        Room::ClubGG => Some("ClubGG"),
        Room::ClawPoker => Some("ClawPoker"),
        Room::PartyPoker => Some("PartyPoker"),
        Room::WptGlobal => Some("WPT Global"),
        Room::Suprema => Some("Suprema"),
        Room::PPPoker => Some("PPPoker"),
        Room::Pokerdom => Some("Pokerdom"),
        Room::XPoker => Some("XPoker"),
        Room::VBet => Some("VBet"),
        Room::AutopilotPoker => Some("AutopilotPoker"),
        Room::PokerStars | Room::Unknown => None,
    }
}

fn vychitka_cash_room_header_prefix(room: Room) -> Option<&'static str> {
    match room {
        Room::GGPoker => Some("Poker "),
        Room::Winamax => Some("Winamax "),
        Room::Poker888 => Some("888poker "),
        Room::IPoker => Some("IPoker "),
        Room::Wpn => Some("Winning Poker Network "),
        Room::CoinPoker => Some("CoinPoker "),
        Room::Chico => Some("Chico "),
        Room::ClubGG => Some("ClubGG "),
        Room::ClawPoker => Some("ClawPoker "),
        Room::PartyPoker => Some("PartyPoker "),
        Room::WptGlobal => Some("WPT Global "),
        Room::Suprema => Some("Suprema "),
        Room::PPPoker => Some("PPPoker "),
        Room::Pokerdom => Some("Pokerdom "),
        Room::XPoker => Some("XPoker "),
        Room::VBet => Some("VBet "),
        Room::AutopilotPoker => Some("AutopilotPoker "),
        Room::PokerStars | Room::Unknown => None,
    }
}

fn vychitka_table_room_prefix(room: Room) -> Option<&'static str> {
    match room {
        Room::CoinPoker => Some("CPR_"),
        Room::Chico => Some("CHC_"),
        Room::IPoker => Some("IP_"),
        Room::Wpn => Some("WPN_"),
        Room::ClubGG => Some("CGG_"),
        _ => None,
    }
}

fn apply_table_room_prefix(ps: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(ps.len() + prefix.len());
    let mut replaced = false;
    for (idx, line) in ps.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if !replaced && line.starts_with("Table '") && !line.starts_with(&format!("Table '{prefix}"))
        {
            replaced = true;
            out.push_str("Table '");
            out.push_str(prefix);
            out.push_str(&line["Table '".len()..]);
        } else {
            out.push_str(line);
        }
    }
    if ps.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn format_hand_for_vychitka_upload(
    db: &Database,
    stored: &StoredHand,
    hero_player_id: u64,
) -> Option<(VychitkaUploadBucket, u8, u64, String, String)> {
    let disc = classify_bulochka_stored(stored)?;
    let (ps_id, hero_nick, fallback_ps) =
        format_hand_as_ps_tournament_utc(db, stored, hero_player_id)?;
    let h = &stored.hand;
    let room_id = h.room_id;
    let room = Room::from_u8(room_id);
    let sort_key = db
        .segment_by_id(stored.segment_id)
        .map(|seg| seg.tournament_hash(stored.local_idx))
        .filter(|&th| th != 0)
        .unwrap_or_else(|| {
            pd_storage::extract_tournament_id_from_raw(room, &stored.raw_text)
                .map(|tid| pd_model::compute_tournament_hash(room, &tid))
                .unwrap_or(0)
        });

    if let Some((bucket, native_raw)) = try_format_native_raw_for_vychitka(stored, &hero_nick, disc)
    {
        return Some((bucket, room_id, sort_key, ps_id, native_raw));
    }

    if disc.is_cash() {
        if let Some(hdr_pref) = vychitka_cash_room_header_prefix(room) {
            if let Some(rest) = fallback_ps.strip_prefix("PokerStars ") {
                let mut hh = format!("{hdr_pref}{rest}");
                if let Some(tpref) = vychitka_table_room_prefix(room) {
                    hh = apply_table_room_prefix(&hh, tpref);
                }
                return Some((VychitkaUploadBucket::FallbackCash, room_id, sort_key, ps_id, hh));
            }
        }
        let mut hh = fallback_ps;
        if let Some(tpref) = vychitka_table_room_prefix(room) {
            hh = apply_table_room_prefix(&hh, tpref);
        }
        return Some((VychitkaUploadBucket::FallbackCash, room_id, sort_key, ps_id, hh));
    }

    if room == Room::ClawPoker {
        if let Some(rest) = fallback_ps.strip_prefix("PokerStars Hand #") {
            return Some((
                VychitkaUploadBucket::RawClawPoker,
                room_id,
                sort_key,
                ps_id,
                format!("ClawPoker Hand #{rest}"),
            ));
        }
    }

    if !ps_id.is_empty() && ps_id.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        if let Some(h2n_pref) = vychitka_h2n_mtt_room_prefix(room) {
            if let Some(rest) = fallback_ps.strip_prefix("PokerStars ") {
                return Some((
                    VychitkaUploadBucket::FallbackH2nMtt,
                    room_id,
                    sort_key,
                    ps_id,
                    format!("{h2n_pref} {rest}"),
                ));
            }
        }
    }

    let hh = if let Some(tpref) = vychitka_table_room_prefix(room) {
        apply_table_room_prefix(&fallback_ps, tpref)
    } else {
        fallback_ps
    };
    Some((VychitkaUploadBucket::FallbackPs, room_id, sort_key, ps_id, hh))
}

fn build_vychitka_upload_chunks(
    base_name: &str,
    items: Vec<(VychitkaUploadBucket, u8, u64, (u64, u64, String), String)>,
) -> ApiResult<Vec<PreparedUploadChunk>> {
    let total_chunks = (items.len() + MAX_UPLOAD_CHUNK_HANDS - 1) / MAX_UPLOAD_CHUNK_HANDS;
    let mut out_chunks = Vec::with_capacity(total_chunks);
    for (ci, chunk_items) in items.chunks(MAX_UPLOAD_CHUNK_HANDS).enumerate() {
        let mut grouped: BTreeMap<(VychitkaUploadBucket, u8), Vec<(u64, String, (u64, u64, String))>> =
            BTreeMap::new();
        for (bucket, room_id, tkey, entry, hh) in chunk_items {
            grouped
                .entry((*bucket, *room_id))
                .or_default()
                .push((*tkey, hh.clone(), entry.clone()));
        }
        let mut sent_entries: Vec<(u64, u64, String)> = Vec::with_capacity(chunk_items.len());
        let mut inner_files: Vec<PreparedUploadFile> = Vec::with_capacity(grouped.len());
        for ((bucket, room_id), mut b_items) in grouped {
            // Group same-tournament hands together so Deflate's 32 KB window compresses better.
            b_items.sort_by_key(|item| item.0);
            let sep = bucket.entry_separator();
            let mut text_buf = String::with_capacity(b_items.len() * 1150);
            for (i, (_, hh, entry)) in b_items.into_iter().enumerate() {
                if i > 0 {
                    text_buf.push_str(sep);
                }
                text_buf.push_str(hh.trim_end());
                sent_entries.push(entry);
            }
            text_buf.push('\n');
            inner_files.push(PreparedUploadFile {
                inner_name: bucket.inner_filename(ci + 1, room_id),
                txt_bytes: text_buf.into_bytes(),
                plain_txt_eligible: bucket.is_plain_txt_eligible(),
            });
        }
        let single_txt_bytes =
            if inner_files.len() == 1 && inner_files[0].plain_txt_eligible {
                inner_files[0].txt_bytes.clone()
            } else {
                Vec::new()
            };
        let mut zip_cur = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut zip_cur);
            let opts = SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .compression_level(Some(9));
            for f in &inner_files {
                zw.start_file(&f.inner_name, opts)
                    .map_err(|e| ApiError::internal(format!("zip start failed: {e}")))?;
                zw.write_all(&f.txt_bytes)
                    .map_err(|e| ApiError::internal(format!("zip write failed: {e}")))?;
            }
            zw.finish()
                .map_err(|e| ApiError::internal(format!("zip finish failed: {e}")))?;
        }
        let cname = if total_chunks > 1 {
            format!("{base_name} ({}/{})", ci + 1, total_chunks)
        } else {
            base_name.to_string()
        };
        out_chunks.push(PreparedUploadChunk {
            single_txt_bytes,
            zip_bytes: zip_cur.into_inner(),
            sent_entries,
            upload_name: cname,
        });
    }
    Ok(out_chunks)
}

// ============================================================================
// Single Hand State, Interactive `/hands/evaluate`, and "Ask Bulochka"
// ============================================================================

#[derive(Deserialize, Default)]
pub struct HandBulochkaQuery {
    pub target_player_id: Option<u64>,
    pub alias_id: Option<i64>,
    #[serde(default)]
    pub expected_db_uuid: Option<String>,
}

#[derive(Serialize)]
pub struct HandEligibilityDto {
    pub is_mtt_nlh: bool,
    #[serde(default)]
    pub is_supported_nlh: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_format: Option<String>,
    pub has_hero_cards: bool,
    pub has_hero_decisions: bool,
    pub hero_player_id: Option<u64>,
    pub hero_nick: Option<String>,
    pub age_minutes: i64,
    pub min_age_minutes: u64,
    pub too_fresh_rta: bool,
    pub can_evaluate: bool,
    pub can_ask: bool,
    pub reason: Option<String>,
}

#[derive(Serialize)]
pub struct BulochkaHandStateResponse {
    pub hand_uid: u64,
    pub db_uuid: String,
    pub eligibility: HandEligibilityDto,
    pub eval: Option<BulochkaEvalPayload>,
    pub eval_meta: Option<BulochkaHandEvalRecord>,
    pub asks: Vec<BulochkaHandAskRecord>,
}

fn unsupported_bulochka_hand_reason(stored: &StoredHand) -> String {
    let h = &stored.hand;
    if GameType::from_u8(h.game_type) != GameType::Nlh {
        return "Модели Bulochka.gg поддерживают только NL Hold'em (MTT или без-анте кеш 2–6max).".to_string();
    }
    if (h.flags & (hand_flags::HAS_RIT | hand_flags::HAS_TWO_BOARDS)) != 0 {
        return "Раздачи с Run It Twice / несколькими бордами не поддерживаются Bulochka.gg.".to_string();
    }
    if (h.flags & (hand_flags::HAS_STRADDLE | hand_flags::HAS_BOMB_POT | hand_flags::HAS_SPLASH)) != 0
        || h.straddle_units > 0
    {
        return "Раздачи со страддлом, бомб-потом или splash-потом не поддерживаются Bulochka.gg.".to_string();
    }
    let fmt = GameFormat::from_u8(h.format);
    if matches!(fmt, GameFormat::Cash | GameFormat::SnapZoom) {
        if h.ante_units > 0
            || stored
                .events
                .iter()
                .any(|e| ActionKind::from_u8(e.action) == ActionKind::PostAnte)
        {
            return "Кеш-раздачи с анте пока не поддерживаются (доступен без-анте кеш 2–6max)."
                .to_string();
        }
        if stored.events.iter().any(|e| {
            matches!(
                ActionKind::from_u8(e.action),
                ActionKind::PostStraddle | ActionKind::PostDead | ActionKind::PostAutoAllin
            )
        }) {
            return "Кеш-раздачи со страддлом, мёртвыми блайндами или авто олл-ин блайндом не поддерживаются.".to_string();
        }
        let lo = stored.raw_text.to_ascii_lowercase();
        if lo.contains("bomb pot")
            || lo.contains("cash drop")
            || contains_ascii_word_ci(&lo, b"straddle")
        {
            return "Кеш-раздачи со страддлом, бомб-потом или Cash Drop не поддерживаются."
                .to_string();
        }
        if lo.contains("run it twice") || lo.contains("first flop") || lo.contains("second flop") {
            return "Кеш-раздачи с Run It Twice / несколькими бордами не поддерживаются."
                .to_string();
        }
        let active_cnt = active_cash_players_sorted(stored).len();
        if h.n_players >= 7 || active_cnt >= 7 {
            return "Для кеша поддерживаются только столы 2–6max (Full Ring 7–9max не поддерживается)."
                .to_string();
        }
        if active_cnt < 2 {
            return "В кеш-раздаче меньше 2 активных игроков.".to_string();
        }
        return "Эта кеш-раздача не подходит для оценки моделями Bulochka.gg (доступен без-анте NLH кеш 2–6max).".to_string();
    }
    "Модели и Вычитка Bulochka.gg поддерживают турнирный NLH (MTT / PKO / Mystery / SNG) и без-анте кеш NLH 2–6max (без 7–9max/PLO/RIT/страддлов).".to_string()
}

fn compute_hand_eligibility(
    db: &Database,
    stored: &StoredHand,
    target_player_id: Option<u64>,
    min_age_minutes: u64,
) -> HandEligibilityDto {
    let h = &stored.hand;
    let disc = classify_bulochka_stored(stored);
    let is_supported_nlh = disc.is_some();
    let is_mtt_nlh = is_supported_nlh;
    let game_format = disc.map(|d| d.as_str().to_string());
    let hero_rec = select_bulochka_hero_rec(
        &stored.players,
        target_player_id.filter(|&p| p > 0),
        None,
        None,
        |_| None,
        false,
    );
    let has_hero_cards = hero_rec.is_some_and(|p| p.hole_len >= 2);
    let has_hero_decisions = hero_rec.is_some_and(|p| {
        stored
            .events
            .iter()
            .any(|e| e.actor_seat == p.seat_idx && ActionKind::from_u8(e.action).is_decision())
    });
    let hero_player_id = hero_rec.map(|p| p.player_id);
    let hero_nick = hero_player_id.and_then(|pid| db.player_name_owned(pid).map(|(_, n)| n.to_string()));
    let age_minutes = ((now_unix_secs() - h.timestamp_utc) / 60).max(0);
    let too_fresh_rta = (age_minutes as u64) < min_age_minutes;

    let reason = if !is_supported_nlh {
        Some(unsupported_bulochka_hand_reason(stored))
    } else if !has_hero_cards {
        Some("У выбранного игрока в этой раздаче скрыты карманные карты — модели не могут оценить решения.".to_string())
    } else if !has_hero_decisions {
        Some("У героя нет игровых решений в этой раздаче.".to_string())
    } else if too_fresh_rta {
        Some(format!(
            "Анти-RTA защита: быстрый разбор 1 раздачи доступен для завершённых рук старше {min_age_minutes} мин (сейчас {age_minutes} мин)."
        ))
    } else {
        None
    };

    let can_evaluate = is_supported_nlh && has_hero_cards && has_hero_decisions && !too_fresh_rta;
    let can_ask = is_supported_nlh && has_hero_cards;

    HandEligibilityDto {
        is_mtt_nlh,
        is_supported_nlh,
        game_format,
        has_hero_cards,
        has_hero_decisions,
        hero_player_id,
        hero_nick,
        age_minutes,
        min_age_minutes,
        too_fresh_rta,
        can_evaluate,
        can_ask,
        reason,
    }
}

pub(crate) fn resolve_target_player_for_hand_with_alias_pids(
    stored: &StoredHand,
    target_player_id: Option<u64>,
    alias_pids: Option<&HashSet<u64>>,
) -> Option<u64> {
    if let Some(pid) = target_player_id.filter(|&p| p > 0) {
        if stored.players.iter().any(|p| p.player_id == pid) {
            return Some(pid);
        }
    }
    if let Some(pids) = alias_pids.filter(|s| !s.is_empty()) {
        // Prefer IS_HERO alias member with hole cards, then hole cards, then IS_HERO, then any seated member.
        if let Some(p) = stored
            .players
            .iter()
            .find(|p| pids.contains(&p.player_id) && (p.preflop_flags & pf_flags::IS_HERO) != 0 && p.hole_len >= 2)
            .or_else(|| stored.players.iter().find(|p| pids.contains(&p.player_id) && p.hole_len >= 2))
            .or_else(|| stored.players.iter().find(|p| pids.contains(&p.player_id) && (p.preflop_flags & pf_flags::IS_HERO) != 0))
            .or_else(|| stored.players.iter().find(|p| pids.contains(&p.player_id)))
        {
            return Some(p.player_id);
        }
    }
    None
}

pub(crate) fn resolve_target_player_for_hand(
    state: &AppState,
    db: &Database,
    stored: &StoredHand,
    target_player_id: Option<u64>,
    alias_id: Option<i64>,
) -> Option<u64> {
    let resolved_alias = if target_player_id
        .filter(|&p| p > 0)
        .is_some_and(|pid| stored.players.iter().any(|p| p.player_id == pid))
    {
        None
    } else if let Some(aid) = alias_id.filter(|&a| a > 0) {
        resolve_hero_pids(state, db, &SubjectSpec::Alias { alias_id: aid })
            .ok()
            .map(|(pids, _, _)| pids.into_iter().collect::<HashSet<u64>>())
    } else {
        None
    };
    resolve_target_player_for_hand_with_alias_pids(stored, target_player_id, resolved_alias.as_ref())
}

pub async fn get_hand_bulochka_state(
    State(state): State<Arc<AppState>>,
    AxumPath(hand_uid): AxumPath<u64>,
    Query(q): Query<HandBulochkaQuery>,
) -> ApiResult<Json<BulochkaHandStateResponse>> {
    let (db_path, db_arc) = state.active_db()?;
    let min_age = state
        .bulochka_account_cache
        .lock()
        .ok()
        .and_then(|c| c.as_ref().map(|a| a.limits.evaluate_min_age_minutes))
        .unwrap_or(DEFAULT_EVAL_MIN_AGE_MINUTES);
    let state_cl = state.clone();
    let expected_db_uuid = q
        .expected_db_uuid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<BulochkaHandStateResponse> {
        ensure_all_known_db_asks_migrated(&state_cl);
        let db_key = normalize_study_db_path_key(&db_path);
        let current_db_uuid;
        let (
            eligibility,
            mut eval_meta,
            eval_meta_hero_nick,
            dedup_key,
            room_id,
            raw_room_hand_id,
            allow_hero_alias,
            other_seat_nicks,
            eval_key,
            candidate_dedups,
            local_asks,
        ) = {
            let db = db_arc
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            current_db_uuid = db.db_uuid().to_string();
            if let Some(ref exp_uuid) = expected_db_uuid {
                if exp_uuid != &current_db_uuid {
                    return Err(ApiError::conflict(
                        "Активная база данных сменилась — окно вопроса привязано к другой базе.",
                    ));
                }
            }
            let stored = db
                .get_hand_by_uid(hand_uid)?
                .ok_or_else(|| ApiError::not_found(format!("hand {hand_uid} not found")))?;
            let effective_pid =
                resolve_target_player_for_hand(&state_cl, &db, &stored, q.target_player_id, q.alias_id);
            let eligibility = compute_hand_eligibility(&db, &stored, effective_pid, min_age);
            let raw_eval_meta = db.get_bulochka_hand_eval(hand_uid, eligibility.hero_player_id)?;
            let raw_room_hand_id = extract_room_hand_id_from_raw(&stored.raw_text);
            let allow_hero_alias = eligibility.hero_player_id.is_some_and(|pid| {
                stored
                    .players
                    .iter()
                    .any(|p| p.player_id == pid && (p.preflop_flags & pf_flags::IS_HERO) != 0)
            }) || eligibility
                .hero_nick
                .as_deref()
                .is_some_and(|n| n.trim().eq_ignore_ascii_case("Hero"));
            let hero_pid = eligibility.hero_player_id.unwrap_or(0);
            let other_seat_nicks = collect_other_seat_nicks(
                &stored.players,
                hero_pid,
                eligibility.hero_nick.as_deref(),
                |pid| db.player_name_owned(pid).map(|(_, n)| n.to_string()),
            );
            let eval_meta = raw_eval_meta.filter(|m| {
                (m.hero_player_id > 0 || allow_hero_alias)
                    && local_eval_payload_matches_hero_for_row(
                        &m.payload_json,
                        m.hero_player_id,
                        eligibility.hero_nick.as_deref(),
                        allow_hero_alias,
                        &other_seat_nicks,
                    )
            });
            let eval_meta_hero_nick = eval_meta
                .as_ref()
                .and_then(|m| (m.hero_player_id > 0).then(|| db.player_name_owned(m.hero_player_id).map(|(_, n)| n.to_string())).flatten());
            let eval_key = compute_global_eval_key(
                stored.hand.dedup_key,
                raw_room_hand_id.as_deref().unwrap_or(""),
                eligibility.hero_nick.as_deref().unwrap_or(""),
                &db_key,
                hand_uid,
                hero_pid,
            );
            let room_str = Room::from_u8(stored.hand.room_id).as_str();
            let candidate_dedups = collect_candidate_dedups(
                stored.hand.dedup_key,
                Some(room_str),
                raw_room_hand_id.as_deref(),
            );
            let raw_local_asks = db.list_bulochka_hand_asks(hand_uid)?;
            let local_asks: Vec<BulochkaHandAskRecord> = raw_local_asks
                .into_iter()
                .filter(|a| match eligibility.hero_player_id {
                    Some(pid) if pid > 0 => {
                        a.hero_player_id == pid || (a.hero_player_id == 0 && allow_hero_alias)
                    }
                    _ => allow_hero_alias || a.hero_player_id > 0,
                })
                .collect();
            (
                eligibility,
                eval_meta,
                eval_meta_hero_nick,
                stored.hand.dedup_key,
                stored.hand.room_id,
                raw_room_hand_id,
                allow_hero_alias,
                other_seat_nicks,
                eval_key,
                candidate_dedups,
                local_asks,
            )
        };
        let mut matched_eval_hero_nick: Option<String> = eval_meta_hero_nick;
        let local_only_eval = eval_meta.clone();
        let mut best_global_hit: Option<BulochkaGlobalEvalRecord> = None;
        if dedup_key != 0 {
            if let Ok(store) = state_cl.bulochka_cabinet.lock() {
                let best_global = select_best_global_hand_eval_for_hero(
                    &store,
                    dedup_key,
                    eligibility.hero_nick.as_deref(),
                    allow_hero_alias,
                    &other_seat_nicks,
                    false,
                );
                if let Some(g) = best_global {
                    best_global_hit = Some(g.clone());
                    let g_ver = extract_payload_model_ver(&g.payload_json);
                    let replace = match eval_meta.as_ref() {
                        None => true,
                        Some(cur) => eval_candidate_beats_current(
                            &g.source,
                            g_ver,
                            g.updated_at,
                            &cur.source,
                            extract_payload_model_ver(&cur.payload_json),
                            cur.updated_at,
                        ),
                    };
                    if replace {
                        matched_eval_hero_nick = clean_opt_nonempty_str(Some(&g.hero_nick));
                        eval_meta = Some(global_eval_to_local_record(
                            &g,
                            hand_uid,
                            eligibility.hero_player_id.unwrap_or(0),
                        ));
                    }
                }
            }
        }
        let mut matched_cabinet_remote_id: Option<(String, String)> = None;
        let mut synced_cab_state_opt: Option<BulochkaCabinetState> = None;
        if let Some(scope_key) = cabinet_scope_key_from_state(&state_cl, None).ok().flatten() {
            let mut room_hand_ids: Vec<String> = Vec::new();
            if let Some(ref rid) = raw_room_hand_id {
                room_hand_ids.push(rid.clone());
                let stripped = rid.trim_start_matches(|c: char| !c.is_ascii_digit());
                if !stripped.is_empty() && stripped != rid.as_str() {
                    room_hand_ids.push(stripped.to_string());
                }
            }
            if let Ok(store) = state_cl.bulochka_cabinet.lock() {
                synced_cab_state_opt = store
                    .get_cabinet_state_json(&scope_key)
                    .ok()
                    .flatten()
                    .and_then(|j| serde_json::from_str::<BulochkaCabinetState>(&j).ok());
                if !candidate_dedups.is_empty() || !room_hand_ids.is_empty() {
                    if let Ok(Some(cab)) = store.find_cabinet_mistake_for_local_hand(
                        &scope_key,
                        &candidate_dedups,
                        &room_hand_ids,
                        eligibility.hero_nick.as_deref(),
                        allow_hero_alias,
                        &other_seat_nicks,
                    ) {
                        let cab_payload_ok = local_eval_payload_matches_hero(
                            &cab.payload_json,
                            eligibility.hero_nick.as_deref(),
                            allow_hero_alias,
                            &other_seat_nicks,
                        );
                        if cab_payload_ok {
                            matched_cabinet_remote_id =
                                Some((scope_key.clone(), cab.remote_hand_id.clone()));
                            let cab_ver = extract_payload_model_ver(&cab.payload_json);
                            let replace = match eval_meta.as_ref() {
                                None => true,
                                Some(cur) => eval_candidate_beats_current(
                                    "vychitka",
                                    cab_ver,
                                    cab.updated_at,
                                    &cur.source,
                                    extract_payload_model_ver(&cur.payload_json),
                                    cur.updated_at,
                                ),
                            };
                            if replace {
                                matched_eval_hero_nick = clean_opt_nonempty_str(Some(&cab.hero_nick));
                                eval_meta = Some(cabinet_mistake_to_local_record(
                                    &cab,
                                    hand_uid,
                                    eligibility.hero_player_id.unwrap_or(0),
                                ));
                            }
                        }
                    }
                }
            }
        }
        // If local DB still holds an old V7 `vychitka` flag that was cleared by a newer synced cabinet
        // (e.g. V9.1 removed a borderline flag), hide the orphaned stale flag from the replayer.
        if matched_cabinet_remote_id.is_none()
            && best_global_hit.is_none()
            && local_only_eval.as_ref().is_some_and(|e| e.source != "evaluate")
            && eval_meta.as_ref().is_some_and(|e| e.source != "evaluate")
        {
            if let (Some(cab_st), Some(local_rec)) = (synced_cab_state_opt.as_ref(), local_only_eval.as_ref()) {
                let hero_pid = local_rec.hero_player_id;
                let hnick_lc = eligibility
                    .hero_nick
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                let owner_match = (hero_pid > 0 && cab_st.matched_hero_pids.contains(&hero_pid))
                    || (!hnick_lc.is_empty()
                        && cab_st
                            .matched_hero_nicks
                            .iter()
                            .any(|n| n.trim().eq_ignore_ascii_case(&hnick_lc)));
                if cab_st.supports_cabinet_api
                    && cab_st.last_synced_at > local_rec.updated_at
                    && owner_match
                {
                    eval_meta = None;
                }
            }
        }
        let eval = eval_meta
            .as_ref()
            .and_then(|m| serde_json::from_str::<BulochkaEvalPayload>(&m.payload_json).ok())
            .map(|mut payload| {
                if payload.hero.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_none() {
                    payload.hero = matched_eval_hero_nick
                        .clone()
                        .or_else(|| allow_hero_alias.then(|| eligibility.hero_nick.clone()).flatten());
                }
                normalize_and_sort_eval_decisions(&mut payload.decisions);
                payload
            });
        let cab_asks_local: Vec<BulochkaHandAskRecord> =
            if let Ok(store) = state_cl.bulochka_cabinet.lock() {
                let hero_pid = eligibility.hero_player_id.unwrap_or(0);
                let _ = room_id;
                store
                    .list_asks_for_hand_strict(
                        matched_cabinet_remote_id.as_ref().map(|(s, _)| s.as_str()),
                        matched_cabinet_remote_id.as_ref().map(|(_, r)| r.as_str()),
                        Some(&eval_key),
                        &candidate_dedups,
                        raw_room_hand_id.as_deref(),
                        eligibility.hero_nick.as_deref(),
                        allow_hero_alias,
                        &other_seat_nicks,
                    )
                    .unwrap_or_default()
                    .into_iter()
                    .map(|a| cabinet_ask_to_local_record(&a, hand_uid, hero_pid))
                    .collect()
            } else {
                Vec::new()
            };
        let asks = merge_asks_dedup(local_asks, cab_asks_local);
        Ok(BulochkaHandStateResponse {
            hand_uid,
            db_uuid: current_db_uuid,
            eligibility,
            eval,
            eval_meta,
            asks,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Deserialize, Default)]
pub struct EvaluateHandRequest {
    #[serde(default)]
    pub target_player_id: Option<u64>,
    #[serde(default)]
    pub alias_id: Option<i64>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Serialize)]
pub struct EvaluateHandResponse {
    pub hand_uid: u64,
    pub cached_locally: bool,
    pub charged: u64,
    pub hands_left: Option<u64>,
    pub eval: BulochkaEvalPayload,
}

pub(crate) struct EvalHandFailure {
    pub api: ApiError,
    pub retry_after_s: Option<u64>,
    pub quota_exhausted: bool,
}

impl From<ApiError> for EvalHandFailure {
    fn from(api: ApiError) -> Self {
        Self {
            api,
            retry_after_s: None,
            quota_exhausted: false,
        }
    }
}

fn units_to_positive_chips(u: Units) -> Option<u64> {
    if u <= 0 {
        return None;
    }
    let chips = ((u as u64).saturating_add(5_000)) / 10_000;
    if chips > 0 && chips <= 1_000_000_000 {
        Some(chips)
    } else {
        None
    }
}

fn consensus_round_stack_chips(players: &[PlayerHandRec]) -> Option<u64> {
    let mut counts: HashMap<u64, usize> = HashMap::with_capacity(players.len());
    for p in players {
        if let Some(c) = units_to_positive_chips(p.starting_stack) {
            if c >= 500 && c % 100 == 0 {
                *counts.entry(c).or_insert(0) += 1;
            }
        }
    }
    counts
        .into_iter()
        .filter(|&(_, cnt)| cnt >= 2)
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|(stack, _)| stack)
}

/// Fast CSR-only lookup of a tournament's starting stack (in whole chips) for `koStructBB = s0 / bb`
/// in V9.1 `/api/v1/hands/evaluate`. Returns `None` unless confident (never sends junk guesses).
fn infer_tournament_starting_stack_chips(
    db: &Database,
    stored: &StoredHand,
    hero_pid: u64,
) -> Option<u64> {
    if !GameFormat::from_u8(stored.hand.format).is_tournament() {
        return None;
    }
    let room = Room::from_u8(stored.hand.room_id);
    let room_id = stored.hand.room_id;
    let tour_hash = db
        .segment_by_id(stored.segment_id)
        .map(|seg| seg.tournament_hash(stored.local_idx))
        .filter(|&th| th != 0)
        .or_else(|| {
            pd_parsers::tournament_meta::extract_tournament_id_from_raw(room, &stored.raw_text)
                .map(|tid| pd_model::compute_tournament_hash(room, &tid))
        })
        .unwrap_or(0);

    if tour_hash != 0 && hero_pid > 0 {
        let tombstoned = db.tombstoned_uploads();
        let has_tombstones = !tombstoned.is_empty();
        let room_bit = if room_id < 32 { 1u32 << room_id } else { 0 };
        let stored_ts = stored.hand.timestamp_utc;
        let members = [(hero_pid, None, (stored_ts > 0).then_some(stored_ts))];
        let mut earliest: Option<(i64, u64, Units)> = None;

        for seg in db.segments() {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                continue;
            }
            if hdr.n_hands == 0 || !seg.has_tournament_hashes() {
                continue;
            }
            if room_bit != 0 && hdr.room_mask != 0 && (hdr.room_mask & room_bit) == 0 {
                continue;
            }
            if stored_ts > 0 && hdr.min_timestamp_utc > stored_ts {
                continue;
            }
            if seg.player_csr_entry(hero_pid).is_none() {
                continue;
            }
            let hands = seg.hands();
            let Ok(recs) = seg.read_multi_player_hands_ephemeral_cancellable(
                &members,
                0,
                false,
                None,
                |raw_rec, _, _| {
                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                        return false;
                    }
                    let Some(h) = hands.get(raw_rec.hand_local_idx as usize) else {
                        return false;
                    };
                    if has_tombstones && tombstoned.contains(&h.upload_id) {
                        return false;
                    }
                    h.room_id == room_id
                        && seg.tournament_hash(raw_rec.hand_local_idx) == tour_hash
                        && (stored_ts <= 0 || h.timestamp_utc <= stored_ts)
                },
            ) else {
                continue;
            };
            for r in recs {
                if let Some(h) = hands.get(r.hand_local_idx as usize) {
                    let replace = match earliest {
                        None => true,
                        Some((best_ts, best_uid, _)) => (h.timestamp_utc, h.hand_uid) < (best_ts, best_uid),
                    };
                    if replace {
                        earliest = Some((h.timestamp_utc, h.hand_uid, r.starting_stack));
                    }
                }
            }
        }

        if let Some((_, early_uid, early_hero_stack)) = earliest {
            if early_uid == stored.hand.hand_uid {
                if let Some(s) = consensus_round_stack_chips(&stored.players) {
                    return Some(s);
                }
                if stored.hand.tournament_level <= 2 {
                    if let Some(c) = units_to_positive_chips(early_hero_stack) {
                        if c >= 1_000 && c % 500 == 0 {
                            return Some(c);
                        }
                    }
                }
            } else if let Ok(Some((early_hand, early_players))) =
                db.get_hand_summary_by_uid(early_uid)
            {
                if let Some(s) = consensus_round_stack_chips(&early_players) {
                    return Some(s);
                }
                let early_blinds = early_hand.tournament_level <= 2
                    || (stored.hand.bb_units > 0 && early_hand.bb_units <= stored.hand.bb_units / 2);
                if early_blinds {
                    if let Some(c) = units_to_positive_chips(early_hero_stack) {
                        if c >= 1_000 && c % 500 == 0 {
                            return Some(c);
                        }
                    }
                }
            }
        }
    }

    if stored.hand.tournament_level <= 1 {
        if let Some(s) = consensus_round_stack_chips(&stored.players) {
            return Some(s);
        }
        if hero_pid > 0 {
            if let Some(hp) = stored.players.iter().find(|p| p.player_id == hero_pid) {
                if let Some(c) = units_to_positive_chips(hp.starting_stack) {
                    if c >= 1_000 && c % 500 == 0 {
                        return Some(c);
                    }
                }
            }
        }
    }
    None
}

pub(crate) async fn evaluate_hand_remote_and_save(
    state: &Arc<AppState>,
    db_arc: &Arc<std::sync::RwLock<Database>>,
    base_url: &str,
    api_key: &str,
    hand_uid: u64,
    target_player_id: Option<u64>,
    alias_id: Option<i64>,
    force: bool,
) -> std::result::Result<EvaluateHandResponse, EvalHandFailure> {
    let min_age = state
        .bulochka_account_cache
        .lock()
        .ok()
        .and_then(|c| c.as_ref().map(|a| a.limits.evaluate_min_age_minutes))
        .unwrap_or(DEFAULT_EVAL_MIN_AGE_MINUTES);

    let db_cl = db_arc.clone();
    let state_cl = state.clone();
    struct ExistingEvalCarry {
        flag_key: Option<String>,
        flag_keys: Vec<String>,
        month: Option<String>,
        reviewed: bool,
        starred: bool,
    }
    let db_key_cur = active_db_opt(state)
        .map(|(p, _)| normalize_study_db_path_key(&p))
        .unwrap_or_default();
    let db_key_cl = db_key_cur.clone();
    let prep = tokio::task::spawn_blocking(
        move || -> ApiResult<(
            Option<BulochkaEvalPayload>,
            Option<BulochkaHandEvalRecord>,
            Option<ExistingEvalCarry>,
            Option<BulochkaEvalPayload>,
            Option<u64>,
            u64,
            String,
            String,
            String,
            HandSnapshot,
            bool,
            Vec<String>,
        )> {
            let db = db_cl
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            let stored = db
                .get_hand_by_uid(hand_uid)?
                .ok_or_else(|| ApiError::not_found(format!("hand {hand_uid} not found")))?;
            let effective_pid = resolve_target_player_for_hand(
                &state_cl,
                &db,
                &stored,
                target_player_id,
                alias_id,
            );
            let elig = compute_hand_eligibility(&db, &stored, effective_pid, min_age);
            let hero_pid = elig.hero_player_id.unwrap_or(0);
            let starting_stack_chips = if elig.game_format.as_deref() == Some("mtt") {
                infer_tournament_starting_stack_chips(&db, &stored, hero_pid)
            } else {
                None
            };
            let mut snap = build_hand_snapshot_from_stored(
                &stored,
                hero_pid,
                elig.hero_nick.as_deref(),
                None,
                &db_key_cl,
                true,
                |pid| db.player_name_owned(pid).map(|(_, n)| n.to_string()),
            );
            let allow_hero_alias = (hero_pid > 0
                && stored
                    .players
                    .iter()
                    .any(|p| p.player_id == hero_pid && (p.preflop_flags & pf_flags::IS_HERO) != 0))
                || elig
                    .hero_nick
                    .as_deref()
                    .is_some_and(|n| n.trim().eq_ignore_ascii_case("Hero"));
            let other_seat_nicks = collect_other_seat_nicks(
                &stored.players,
                hero_pid,
                Some(snap.hero_nick.as_str()),
                |pid| db.player_name_owned(pid).map(|(_, n)| n.to_string()),
            );
            let mut carry: Option<ExistingEvalCarry> = None;
            let mut stale_fallback: Option<BulochkaEvalPayload> = None;
            if let Some(existing) = db
                .get_bulochka_hand_eval(hand_uid, Some(hero_pid))?
                .filter(|e| e.hero_player_id > 0 || allow_hero_alias)
            {
                if let Ok(mut parsed) =
                    serde_json::from_str::<BulochkaEvalPayload>(&existing.payload_json)
                {
                    if eval_payload_matches_hero_nick_for_row(
                        &parsed,
                        existing.hero_player_id,
                        elig.hero_nick.as_deref(),
                        allow_hero_alias,
                        &other_seat_nicks,
                    ) {
                        if parsed.hero.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_none()
                            && allow_hero_alias
                        {
                            parsed.hero = elig.hero_nick.clone();
                        }
                        if snap.room_hand_id.is_empty() && !parsed.hand_id.trim().is_empty() {
                            snap.room_hand_id = parsed.hand_id.trim().to_string();
                            snap.eval_key = compute_global_eval_key(
                                snap.dedup_key,
                                &snap.room_hand_id,
                                &snap.hero_nick,
                                &db_key_cl,
                                hand_uid,
                                hero_pid,
                            );
                        }
                        if !force && existing.source == "evaluate" {
                            if parsed.model_ver >= TARGET_BULOCHKA_MODEL_VER {
                                return Ok((
                                    Some(parsed),
                                    Some(existing),
                                    None,
                                    None,
                                    starting_stack_chips,
                                    hero_pid,
                                    String::new(),
                                    String::new(),
                                    String::new(),
                                    snap,
                                    allow_hero_alias,
                                    other_seat_nicks,
                                ));
                            }
                            stale_fallback = Some(parsed.clone());
                        }
                        carry = Some(ExistingEvalCarry {
                            flag_key: parsed.flag_key,
                            flag_keys: parsed.flag_keys,
                            month: parsed.month,
                            reviewed: existing.reviewed,
                            starred: existing.starred,
                        });
                    }
                }
            }
            if !elig.can_evaluate {
                if let Some(fb) = stale_fallback.take() {
                    return Ok((
                        Some(fb),
                        None,
                        None,
                        None,
                        starting_stack_chips,
                        hero_pid,
                        String::new(),
                        String::new(),
                        String::new(),
                        snap,
                        allow_hero_alias,
                        other_seat_nicks,
                    ));
                }
                return Err(ApiError::bad_request(
                    elig.reason
                        .unwrap_or_else(|| "Раздача не подходит для оценки моделями".to_string()),
                ));
            }
            let (ps_id, hero_nick, hh) = format_hand_as_ps_tournament_utc(&db, &stored, hero_pid)
                .ok_or_else(|| {
                    ApiError::bad_request(
                        "Не удалось подготовить текст раздачи PokerStars HH (MTT или без-анте кеш 2–6max)",
                    )
                })?;
            if snap.raw_text.trim().is_empty() {
                snap.raw_text = hh.clone();
            }
            if snap.hero_nick.is_empty() || snap.hero_nick == "Hero" {
                snap.hero_nick = hero_nick.clone();
            }
            if snap.room_hand_id.is_empty() {
                snap.room_hand_id = ps_id.clone();
            }
            snap.eval_key = compute_global_eval_key(
                snap.dedup_key,
                &snap.room_hand_id,
                &snap.hero_nick,
                &db_key_cl,
                hand_uid,
                hero_pid,
            );
            Ok((
                None,
                None,
                carry,
                stale_fallback,
                starting_stack_chips,
                hero_pid,
                ps_id,
                hero_nick,
                hh,
                snap,
                allow_hero_alias,
                other_seat_nicks,
            ))
        },
    )
    .await
    .map_err(|e| EvalHandFailure::from(ApiError::internal(format!("join error: {e}"))))?
    .map_err(EvalHandFailure::from)?;

    let (
        cached_eval,
        cached_local_rec,
        mut carry,
        mut stale_fallback,
        starting_stack_chips,
        hero_pid,
        ps_id,
        hero_nick,
        hh,
        mut snap,
        allow_hero_alias,
        other_seat_nicks,
    ) = prep;
    if let Some(mut ev) = cached_eval {
        if let Some(local_rec) = cached_local_rec {
            if let Ok(store) = state.bulochka_cabinet.lock() {
                if store
                    .get_global_hand_eval(&snap.eval_key)
                    .ok()
                    .flatten()
                    .is_none()
                {
                    let grecs = build_global_eval_record(&local_rec, &snap, &db_key_cur);
                    let _ = store.upsert_global_hand_eval(&grecs);
                }
            }
        }
        normalize_and_sort_eval_decisions(&mut ev.decisions);
        let hl = state
            .bulochka_account_cache
            .lock()
            .ok()
            .and_then(|c| c.as_ref().and_then(|a| a.hands_left));
        return Ok(EvaluateHandResponse {
            hand_uid,
            cached_locally: true,
            charged: 0,
            hands_left: hl,
            eval: ev,
        });
    }

    // Cross-DB global cache hit check (never double-charge across DBs!)
    if !force && snap.dedup_key != 0 {
        let allow_global_alias =
            allow_hero_alias || snap.hero_nick.trim().eq_ignore_ascii_case("Hero");
        let want_hero_nick = clean_opt_nonempty_str(Some(&snap.hero_nick));
        let global_hit = state
            .bulochka_cabinet
            .lock()
            .ok()
            .and_then(|store| {
                select_best_global_hand_eval_for_hero(
                    &store,
                    snap.dedup_key,
                    want_hero_nick.as_deref(),
                    allow_global_alias,
                    &other_seat_nicks,
                    true,
                )
            });
        if let Some(g_rec) = global_hit {
            if let Ok(mut ev) = serde_json::from_str::<BulochkaEvalPayload>(&g_rec.payload_json) {
                if ev
                    .hero
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none()
                {
                    ev.hero = clean_opt_nonempty_str(Some(&g_rec.hero_nick))
                        .or_else(|| clean_opt_nonempty_str(Some(&snap.hero_nick)));
                }
                normalize_and_sort_eval_decisions(&mut ev.decisions);
                if ev.model_ver >= TARGET_BULOCHKA_MODEL_VER {
                    let mirror_local = global_eval_to_local_record(&g_rec, hand_uid, hero_pid);
                    let db_m = db_arc.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Ok(db) = db_m.read() {
                            if !db.is_read_only() {
                                let _ = db.upsert_bulochka_hand_eval(&mirror_local);
                            }
                        }
                    })
                    .await;
                    let hl = state
                        .bulochka_account_cache
                        .lock()
                        .ok()
                        .and_then(|c| c.as_ref().and_then(|a| a.hands_left));
                    return Ok(EvaluateHandResponse {
                        hand_uid,
                        cached_locally: true,
                        charged: 0,
                        hands_left: hl,
                        eval: ev,
                    });
                }
                if carry.is_none() {
                    carry = Some(ExistingEvalCarry {
                        flag_key: ev.flag_key.clone(),
                        flag_keys: ev.flag_keys.clone(),
                        month: ev.month.clone(),
                        reviewed: g_rec.reviewed,
                        starred: g_rec.starred,
                    });
                }
                if stale_fallback.is_none() {
                    stale_fallback = Some(ev);
                }
            }
        }
    }

    let url = format!("{base_url}/api/v1/hands/evaluate");
    let mut eval_req_body = serde_json::json!({
        "hand_history": hh,
        "nick": hero_nick,
        "client": "h2n5",
    });
    let clean_room = snap.room.trim();
    if !clean_room.is_empty() && !clean_room.eq_ignore_ascii_case("Unknown") {
        let room_trunc: String = clean_room.chars().take(32).collect();
        eval_req_body["room"] = serde_json::Value::String(room_trunc);
    }
    if let Some(s0) = starting_stack_chips {
        eval_req_body["starting_stack"] = serde_json::json!(s0);
    }
    let resp = match state
        .bulochka_http
        .post(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .json(&eval_req_body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            if let Some(mut fb) = stale_fallback.take() {
                normalize_and_sort_eval_decisions(&mut fb.decisions);
                let hl = state
                    .bulochka_account_cache
                    .lock()
                    .ok()
                    .and_then(|c| c.as_ref().and_then(|a| a.hands_left));
                return Ok(EvaluateHandResponse {
                    hand_uid,
                    cached_locally: true,
                    charged: 0,
                    hands_left: hl,
                    eval: fb,
                });
            }
            return Err(EvalHandFailure::from(ApiError::internal(format!(
                "bulochka.gg недоступен: {e}"
            ))));
        }
    };

    let status = resp.status().as_u16();
    if status == 404 {
        return Err(EvalHandFailure::from(ApiError::bad_request(
            "Быстрый разбор 1 раздачи (/api/v1/hands/evaluate) ещё выкатывается на bulochka.gg (Пакет B). Сейчас можно прогнать выборку в «Ресерчи → Вычитка» или сразу нажать «Спросить Булочку».",
        )));
    }
    if status == 429 {
        let hdr_retry = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        let body = resp.text().await.unwrap_or_default();
        let body_json = serde_json::from_str::<serde_json::Value>(&body).ok();
        let body_retry = body_json.as_ref().and_then(|j| {
            j.get("retry_after_s")
                .or_else(|| j.get("retry_after"))
                .and_then(|x| x.as_u64())
        });
        let retry_after = hdr_retry.or(body_retry).unwrap_or(5).max(1);
        let friendly = extract_api_error_message(&body)
            .unwrap_or_else(|| format!("Слишком много запросов (429), пауза {retry_after}с"));
        return Err(EvalHandFailure {
            api: ApiError::bad_request(friendly),
            retry_after_s: Some(retry_after),
            quota_exhausted: false,
        });
    }
    if status >= 500 {
        if let Some(mut fb) = stale_fallback.take() {
            normalize_and_sort_eval_decisions(&mut fb.decisions);
            let hl = state
                .bulochka_account_cache
                .lock()
                .ok()
                .and_then(|c| c.as_ref().and_then(|a| a.hands_left));
            return Ok(EvaluateHandResponse {
                hand_uid,
                cached_locally: true,
                charged: 0,
                hands_left: hl,
                eval: fb,
            });
        }
    }
    if status >= 400 {
        if !force && status == 402 {
            if let Some(mut fb) = stale_fallback.take() {
                normalize_and_sort_eval_decisions(&mut fb.decisions);
                let hl = state
                    .bulochka_account_cache
                    .lock()
                    .ok()
                    .and_then(|c| c.as_ref().and_then(|a| a.hands_left));
                return Ok(EvaluateHandResponse {
                    hand_uid,
                    cached_locally: true,
                    charged: 0,
                    hands_left: hl,
                    eval: fb,
                });
            }
        }
        let body = resp.text().await.unwrap_or_default();
        let friendly = extract_api_error_message(&body)
            .unwrap_or_else(|| format!("Ошибка bulochka.gg ({status}): {body}"));
        let lower = format!("{friendly} {body}").to_ascii_lowercase();
        let quota_exhausted = status == 402
            || lower.contains("insufficient")
            || lower.contains("quota")
            || lower.contains("недостаточно")
            || lower.contains("закончил");
        return Err(EvalHandFailure {
            api: ApiError::bad_request(friendly),
            retry_after_s: None,
            quota_exhausted,
        });
    }

    let v: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| EvalHandFailure::from(ApiError::internal(format!("некорректный JSON /hands/evaluate: {e}"))))?;

    let charged = v.get("charged").and_then(|x| x.as_u64()).unwrap_or(0);
    let pay_key_opt = v
        .get("pay_key")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let hands_left = v.get("hands_left").and_then(|x| x.as_u64());
    let eval_left = v
        .get("eval_left")
        .or_else(|| v.get("trial").and_then(|t| t.get("eval_left")))
        .and_then(|x| x.as_u64());
    let size_lo: Vec<f64> = v
        .get("size_lo")
        .and_then(|x| serde_json::from_value(x.clone()).ok())
        .unwrap_or_default();
    let size_hi: Vec<f64> = v
        .get("size_hi")
        .and_then(|x| serde_json::from_value(x.clone()).ok())
        .unwrap_or_default();
    let mut decisions: Vec<BulochkaDecisionDto> = v
        .get("decisions")
        .and_then(|x| serde_json::from_value(x.clone()).ok())
        .unwrap_or_default();
    normalize_and_sort_eval_decisions(&mut decisions);

    let (prev_flag_key, prev_flag_keys, prev_month, prev_reviewed, prev_starred) = match carry {
        Some(c) => (c.flag_key, c.flag_keys, c.month, c.reviewed, c.starred),
        None => (None, Vec::new(), None, false, false),
    };

    let game_format = normalize_bulochka_game_format(v.get("game_format").and_then(|x| x.as_str()))
        .or_else(|| {
            decisions
                .iter()
                .find_map(|d| normalize_bulochka_game_format(d.tournament_type.as_deref()))
        })
        .map(String::from);
    let mut stakes = clean_opt_nonempty_str(v.get("stakes").and_then(|x| x.as_str()));
    if stakes.is_none() && matches!(game_format.as_deref(), Some("cash" | "cash_hu")) {
        stakes = extract_cash_stakes_from_raw(&hh);
    }
    let mut models_order: Vec<String> = v
        .get("models_order")
        .and_then(|x| serde_json::from_value(x.clone()).ok())
        .unwrap_or_default();
    if models_order.is_empty() {
        if let Some(first_d) = decisions.first() {
            models_order = first_d.models.iter().map(|m| m.model.clone()).collect();
        }
    }

    let payload = BulochkaEvalPayload {
        hand_id: v
            .get("hand_id")
            .and_then(|x| x.as_str())
            .map(String::from)
            .unwrap_or(ps_id),
        hero: clean_opt_nonempty_str(v.get("hero").and_then(|x| x.as_str()))
            .or_else(|| clean_opt_nonempty_str(Some(&hero_nick))),
        source: "evaluate".to_string(),
        model_ver: v
            .get("model_ver")
            .and_then(|x| x.as_u64())
            .map(|n| n as u32)
            .unwrap_or(TARGET_BULOCHKA_MODEL_VER),
        game_format,
        stakes,
        models_order,
        flag_key: prev_flag_key,
        flag_keys: prev_flag_keys,
        month: prev_month,
        size_lo,
        size_hi,
        remote_room: None,
        tournament_id: None,
        tournament_name: None,
        tournament_buyin: None,
        decisions,
    };

    let mut eval_rec = build_eval_record(hand_uid, hero_pid, &payload).map_err(EvalHandFailure::from)?;
    eval_rec.reviewed = prev_reviewed;
    eval_rec.starred = prev_starred;
    if snap.room_hand_id.is_empty() && !payload.hand_id.trim().is_empty() {
        snap.room_hand_id = payload.hand_id.trim().to_string();
        snap.eval_key = compute_global_eval_key(
            snap.dedup_key,
            &snap.room_hand_id,
            &snap.hero_nick,
            &db_key_cur,
            hand_uid,
            hero_pid,
        );
    }
    let global_rec = build_global_eval_record(&eval_rec, &snap, &db_key_cur);
    {
        let store = state
            .bulochka_cabinet
            .lock()
            .map_err(|_| EvalHandFailure::from(ApiError::internal("cabinet store lock poisoned")))?;
        store
            .upsert_global_hand_eval(&global_rec)
            .map_err(|e| EvalHandFailure::from(ApiError::from(e)))?;
        if let Some(ref pk) = pay_key_opt {
            let _ = store.set_global_eval_pay_key(
                &global_rec.eval_key,
                pk,
                now_unix_secs() * 1000,
            );
        }
    }
    let db_save = db_arc.clone();
    tokio::task::spawn_blocking(move || -> ApiResult<()> {
        let db = db_save
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        if !db.is_read_only() {
            db.upsert_bulochka_hand_eval(&eval_rec)?;
        }
        Ok(())
    })
    .await
    .map_err(|e| EvalHandFailure::from(ApiError::internal(format!("join error: {e}"))))?
    .map_err(EvalHandFailure::from)?;

    if hands_left.is_some() || eval_left.is_some() {
        if let Ok(mut cache) = state.bulochka_account_cache.lock() {
            if let Some(ref mut acc) = *cache {
                if let Some(hl) = hands_left {
                    acc.hands_left = Some(hl);
                }
                if let Some(el) = eval_left {
                    acc.eval_left = Some(el);
                    if let Some(ref mut tr) = acc.trial {
                        tr.eval_left = Some(el);
                    }
                }
            }
        }
    }

    Ok(EvaluateHandResponse {
        hand_uid,
        cached_locally: false,
        charged,
        hands_left,
        eval: payload,
    })
}

pub async fn evaluate_single_hand(
    State(state): State<Arc<AppState>>,
    AxumPath(hand_uid): AxumPath<u64>,
    Json(req): Json<EvaluateHandRequest>,
) -> ApiResult<Json<EvaluateHandResponse>> {
    let local = read_local_config(&state)?;
    let api_key = local
        .api_key
        .ok_or_else(|| ApiError::bad_request("Сначала подключите API-ключ bulochka.gg в Настройках"))?;
    let (_p, db_arc) = state.active_db()?;
    let res = evaluate_hand_remote_and_save(
        &state,
        &db_arc,
        &local.base_url,
        &api_key,
        hand_uid,
        req.target_player_id,
        req.alias_id,
        req.force,
    )
    .await
    .map_err(|f| f.api)?;
    Ok(Json(res))
}

fn build_eval_record(
    hand_uid: u64,
    hero_player_id: u64,
    payload: &BulochkaEvalPayload,
) -> ApiResult<BulochkaHandEvalRecord> {
    let zone_rank = |z: &str| match z {
        "<10%" => 0u8,
        "10-20%" => 1u8,
        _ => 2u8,
    };
    let mut best_dec: Option<&BulochkaDecisionDto> = None;
    let mut min_prob = 1.0f64;
    for d in &payload.decisions {
        let p = d
            .hero_action_prob_avg
            .unwrap_or_else(|| compute_hero_action_prob_avg(d));
        let replace = match best_dec {
            None => true,
            Some(cur) => {
                let zr_new = zone_rank(&d.zone);
                let zr_cur = zone_rank(&cur.zone);
                zr_new < zr_cur || (zr_new == zr_cur && p < min_prob)
            }
        };
        if replace {
            best_dec = Some(d);
            min_prob = p;
        }
    }
    let (worst_zone, primary_topic, primary_street, hero_dec_index) = match best_dec {
        Some(d) => (
            d.zone.clone(),
            d.topic.clone().unwrap_or_default(),
            d.street.clone(),
            d.hero_dec_index.unwrap_or(0),
        ),
        None => ("ok".to_string(), String::new(), "preflop".to_string(), 0),
    };
    Ok(BulochkaHandEvalRecord {
        hand_uid,
        hero_player_id,
        source: payload.source.clone(),
        worst_zone,
        primary_topic,
        primary_street,
        hero_dec_index,
        min_hero_prob: min_prob,
        reviewed: false,
        starred: false,
        payload_json: serde_json::to_string(payload)?,
        updated_at: now_unix_secs(),
    })
}

fn compute_hero_action_prob_avg(d: &BulochkaDecisionDto) -> f64 {
    if d.models.is_empty() {
        return 1.0;
    }
    let sum: f64 = d
        .models
        .iter()
        .map(|m| match d.hero_action.as_str() {
            "fold" => m.fold,
            "check" => m.check,
            "call" => m.call,
            "raise" | "bet" => m.raise,
            "allin" => m.allin,
            _ => 0.0,
        })
        .sum();
    ((sum / d.models.len() as f64) * 1000.0).round() / 1000.0
}

fn extract_api_error_message(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let code = v
        .get("error")
        .and_then(|e| e.get("code"))
        .or_else(|| v.get("code"))
        .and_then(|x| x.as_str())
        .map(str::trim);
    let mapped = match code {
        Some("cash_ante_unsupported") => Some(
            "Кеш-раздачи с анте пока не поддерживаются — модели обучены на без-анте кеше 2–6max.",
        ),
        Some("cash_straddle_unsupported") => Some(
            "Кеш-раздачи со страддлом, бомб-потом или Cash Drop не поддерживаются.",
        ),
        Some("cash_rit_unsupported") => Some(
            "Кеш-раздачи с Run It Twice / несколькими бордами не поддерживаются.",
        ),
        Some("cash_fullring_unsupported") => Some(
            "Поддерживается только без-анте кеш на 2–6 активных игроков (7–9max не поддерживается).",
        ),
        Some("cash_unavailable") => Some(
            "Сервис разбора кеша временно недоступен — попробуйте позже.",
        ),
        _ => None,
    };
    if let Some(msg) = mapped {
        return Some(msg.to_string());
    }
    v.get("error")
        .and_then(|e| e.get("message").or_else(|| e.as_str().map(|_| e)))
        .and_then(|x| x.as_str())
        .or_else(|| v.get("message").and_then(|x| x.as_str()))
        .map(String::from)
}

#[derive(Deserialize)]
pub struct AskHandRequest {
    #[serde(default)]
    pub target_player_id: Option<u64>,
    #[serde(default)]
    pub alias_id: Option<i64>,
    #[serde(default)]
    pub expected_db_uuid: Option<String>,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub focus_dec_index: Option<u32>,
    #[serde(default)]
    pub player: Option<String>,
}

fn build_ask_prompt(
    user_q: &str,
    lang: &str,
    cached_eval: Option<&BulochkaEvalPayload>,
    focus_dec_index: Option<u32>,
    hh_text: &str,
    is_followup: bool,
) -> ApiResult<String> {
    if is_followup {
        if user_q.is_empty() {
            return Err(ApiError::bad_request("Введите уточняющий вопрос для Булочки"));
        }
        return Ok(user_q.to_string());
    }
    let mut prompt = String::new();
    if let Some(ev) = cached_eval {
        let focus = focus_dec_index
            .and_then(|fi| ev.decisions.iter().find(|d| d.hero_dec_index == Some(fi)))
            .or_else(|| ev.decisions.iter().find(|d| d.zone == "<10%"))
            .or_else(|| ev.decisions.iter().find(|d| d.zone == "10-20%"))
            .or_else(|| ev.decisions.last());
        if let Some(d) = focus {
            let (is_split, cons_act, per_model_tops) = compute_decision_consensus_rust(d);
            let model_names: Vec<&str> = d.models.iter().map(|m| m.model.as_str()).collect();
            let norm_hero = normalize_eval_action_key(&d.hero_action);
            let action_word_ru = |a: &str| -> &'static str {
                match a {
                    "fold" => "пас",
                    "check" => "чек",
                    "call" => "колл",
                    "raise" | "bet" => {
                        if d.to_call_bb > 1e-6 {
                            "рейз"
                        } else {
                            "ставка"
                        }
                    }
                    "allin" => "олл-ин",
                    _ => "ход",
                }
            };
            let action_word_en = |a: &str| -> &'static str {
                match a {
                    "fold" => "fold",
                    "check" => "check",
                    "call" => "call",
                    "raise" | "bet" => {
                        if d.to_call_bb > 1e-6 {
                            "raise"
                        } else {
                            "bet"
                        }
                    }
                    "allin" => "all-in",
                    _ => "action",
                }
            };
            let models_against = d.zone != "ok"
                || per_model_tops.iter().all(|(_, top, _)| top != norm_hero);
            let n_models = d.models.len();
            if n_models == 1 {
                let m0 = &d.models[0];
                let (top_act, top_p) = per_model_tops
                    .first()
                    .map(|(_, t, p)| (t.as_str(), *p))
                    .unwrap_or((cons_act.as_str(), 0.0));
                if lang == "en" {
                    prompt.push_str(&format!(
                        "Vychitka: {}, my action — {}. Model {} prefers {} ({:.0}%).\n",
                        d.street,
                        action_word_en(&d.hero_action),
                        m0.model,
                        action_word_en(top_act),
                        top_p * 100.0,
                    ));
                } else {
                    prompt.push_str(&format!(
                        "Вычитка: {}, мой ход — {}. Модель {} за {} ({:.0}%).\n",
                        d.street,
                        action_word_ru(&d.hero_action),
                        m0.model,
                        action_word_ru(top_act),
                        top_p * 100.0,
                    ));
                }
            } else if is_split && !per_model_tops.is_empty() {
                let details: Vec<String> = per_model_tops
                    .iter()
                    .map(|(nm, top, p)| {
                        let w = if lang == "en" {
                            action_word_en(top)
                        } else {
                            action_word_ru(top)
                        };
                        format!("{nm}: {w} {:.0} %", p * 100.0)
                    })
                    .collect();
                if lang == "en" {
                    let prefix = if models_against {
                        if n_models == 3 {
                            "All three models are against this move".to_string()
                        } else {
                            format!("All {n_models} models are against this move")
                        }
                    } else {
                        "Models split across actions".to_string()
                    };
                    prompt.push_str(&format!(
                        "Vychitka: {}, my action — {}. {prefix} ({}).\n",
                        d.street,
                        action_word_en(&d.hero_action),
                        details.join(", "),
                    ));
                } else {
                    let prefix = if models_against {
                        if n_models == 3 {
                            "Все три модели против этого хода".to_string()
                        } else {
                            format!("Все {n_models} модели против этого хода")
                        }
                    } else {
                        "Модели разделились".to_string()
                    };
                    prompt.push_str(&format!(
                        "Вычитка: {}, мой ход — {}. {prefix} ({}).\n",
                        d.street,
                        action_word_ru(&d.hero_action),
                        details.join(", "),
                    ));
                }
            } else {
                let cons_probs: Vec<f64> = d
                    .models
                    .iter()
                    .map(|m| match cons_act.as_str() {
                        "fold" => m.fold,
                        "check" => m.check,
                        "call" => m.call,
                        "raise" | "bet" => m.raise,
                        "allin" => m.allin,
                        _ => 0.0,
                    })
                    .collect();
                let min_p = cons_probs.iter().copied().fold(f64::INFINITY, f64::min);
                let max_p = cons_probs.iter().copied().fold(0.0f64, f64::max);
                if min_p.is_finite() {
                    prompt.push_str(&format!(
                        "Вычитка: {}, мой ход — {}. Модели ({}) за {}, частота {:.0}–{:.0} %.\n",
                        d.street,
                        d.hero_action,
                        model_names.join(", "),
                        cons_act,
                        min_p * 100.0,
                        max_p * 100.0
                    ));
                }
            }
        }
    }
    if !user_q.is_empty() {
        prompt.push_str(user_q);
        prompt.push_str("\n\n");
    } else {
        let is_cash = match cached_eval.and_then(infer_payload_game_format) {
            Some("cash" | "cash_hu") => true,
            Some("mtt" | "spin") => false,
            _ => raw_text_looks_like_cash(hh_text),
        };
        prompt.push_str(match (lang == "en", is_cash) {
            (true, true) => "Analyze this cash hand, explain the key decision and who is right (Hero vs models) and why.\n\n",
            (true, false) => "Analyze this tournament hand, explain the key decision and who is right (Hero vs models) and why.\n\n",
            (false, true) => "Разбери эту кеш-раздачу: где ключевое решение, кто прав и почему?\n\n",
            (false, false) => "Разбери эту турнирную раздачу: где ключевое решение, кто прав и почему?\n\n",
        });
    }
    prompt.push_str(hh_text);
    Ok(prompt)
}

fn cabinet_ask_to_dto(r: BulochkaCabinetAskRecord) -> BulochkaHandAskRecord {
    BulochkaHandAskRecord {
        ask_id: r.ask_id,
        hand_uid: 0,
        hero_player_id: 0,
        thread_id: r.thread_id,
        model: r.model,
        effort: r.effort,
        prompt_text: r.prompt_text,
        status: r.status,
        answer_md: r.answer_md,
        answered_by: r.answered_by,
        price_credits: r.price_credits,
        error_text: r.error_text,
        created_at: r.created_at,
        updated_at: r.updated_at,
    }
}

fn apply_ask_poll_response(state: &AppState, j: &serde_json::Value, rec: &mut BulochkaHandAskRecord) -> bool {
    let st_str = j.get("status").and_then(|x| x.as_str()).unwrap_or("running");
    if st_str == "running" {
        return false;
    }
    rec.status = st_str.to_string();
    rec.updated_at = now_unix_secs();
    if st_str == "done" {
        rec.answer_md = j
            .get("answer")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        rec.answered_by = j
            .get("answered_by")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if let Some(bal) = j.get("balance").and_then(|x| x.as_u64()) {
            if let Ok(mut cache) = state.bulochka_account_cache.lock() {
                if let Some(ref mut acc) = *cache {
                    acc.credits_balance = Some(bal);
                }
            }
        }
    } else {
        rec.error_text = j
            .get("message")
            .and_then(|x| x.as_str())
            .unwrap_or("Не удалось получить ответ Булочки")
            .to_string();
    }
    true
}

pub async fn ask_bulochka_for_hand(
    State(state): State<Arc<AppState>>,
    AxumPath(hand_uid): AxumPath<u64>,
    Json(req): Json<AskHandRequest>,
) -> ApiResult<Json<BulochkaHandAskRecord>> {
    let local = read_local_config(&state)?;
    let api_key = local
        .api_key
        .ok_or_else(|| ApiError::bad_request("Сначала подключите API-ключ bulochka.gg в Настройках"))?;
    let model = req
        .model
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(normalize_ask_model)
        .unwrap_or_else(|| normalize_ask_model(&local.ask_model));
    let effort = req
        .effort
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| local.ask_effort.clone());
    let lang = req
        .lang
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s == "ru" || s == "en")
        .unwrap_or_else(|| state.ui_language());

    let (db_path, db_arc) = state.active_db()?;
    let db_cl = db_arc.clone();
    let user_q = req.question.clone().unwrap_or_default().trim().to_string();
    let is_followup = req
        .thread_id
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty());

    let lang_cl = lang.clone();
    let user_q_cl = user_q.clone();
    let state_cl = state.clone();
    let db_path_cl = db_path.clone();
    let expected_db_uuid = req
        .expected_db_uuid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            ApiError::conflict(
                "Не указан идентификатор активной базы (expected_db_uuid) — обновите окно раздачи.",
            )
        })?;
    let (hero_pid, prompt_text, eval_key, dedup_key, room_hand_id, hero_nick) =
        tokio::task::spawn_blocking(
            move || -> ApiResult<(u64, String, String, u64, String, String)> {
                let (
                    hero_pid,
                    eval_key,
                    dedup_key,
                    room_hand_id,
                    hero_nick,
                    hh_text,
                    elig_hero_nick,
                    allow_hero_alias,
                    other_seat_nicks,
                    candidate_dedups,
                    mut cached_eval,
                    mut best_eval_meta,
                ) = {
                    let db = db_cl
                        .read()
                        .map_err(|_| ApiError::internal("db lock poisoned"))?;
                    if &expected_db_uuid != db.db_uuid() {
                        return Err(ApiError::conflict(
                            "Активная база данных сменилась — окно вопроса привязано к другой базе.",
                        ));
                    }
                    let stored = db
                        .get_hand_by_uid(hand_uid)?
                        .ok_or_else(|| ApiError::not_found(format!("hand {hand_uid} not found")))?;
                    let effective_pid = resolve_target_player_for_hand(
                        &state_cl,
                        &db,
                        &stored,
                        req.target_player_id,
                        req.alias_id,
                    );
                    let hero_rec = select_bulochka_hero_rec(
                        &stored.players,
                        effective_pid.filter(|&p| p > 0),
                        None,
                        None,
                        |_| None,
                        false,
                    );
                    let hero_pid = hero_rec.map_or(0, |p| p.player_id);

                    let eligibility =
                        compute_hand_eligibility(&db, &stored, Some(hero_pid), DEFAULT_EVAL_MIN_AGE_MINUTES);
                    if !eligibility.can_ask {
                        return Err(ApiError::bad_request(eligibility.reason.unwrap_or_else(|| {
                            "Модели и Спросить Булочку поддерживают только NL Hold'em (MTT или без-анте кеш 2–6max).".to_string()
                        })));
                    }
                    let db_key = normalize_study_db_path_key(&db_path_cl);
                    let (eval_key, dedup_key, mut room_hand_id, hero_nick) =
                        compute_local_hand_ask_link(&db, &stored, hero_pid, &db_key);
                    if is_followup {
                        let p = build_ask_prompt(
                            &user_q_cl,
                            &lang_cl,
                            None,
                            req.focus_dec_index,
                            "",
                            true,
                        )?;
                        return Ok((hero_pid, p, eval_key, dedup_key, room_hand_id, hero_nick));
                    }

                    let (_, _, hh_text) = format_hand_as_ps_tournament_utc(&db, &stored, hero_pid)
                        .ok_or_else(|| {
                            ApiError::bad_request(
                                "Не удалось собрать обезличенный/нормализованный текст раздачи (MTT или без-анте кеш 2–6max) для отправки Булочке",
                            )
                        })?;
                    if room_hand_id.trim().is_empty() {
                        if let Some(ext) = extract_room_hand_id_from_raw(&hh_text) {
                            room_hand_id = ext;
                        }
                    }

                    let allow_hero_alias = hero_rec
                        .is_some_and(|p| (p.preflop_flags & pf_flags::IS_HERO) != 0)
                        || eligibility
                            .hero_nick
                            .as_deref()
                            .is_some_and(|n| n.trim().eq_ignore_ascii_case("Hero"));
                    let other_seat_nicks = collect_other_seat_nicks(
                        &stored.players,
                        hero_pid,
                        eligibility.hero_nick.as_deref(),
                        |pid| db.player_name_owned(pid).map(|(_, n)| n.to_string()),
                    );
                    let room_str = Room::from_u8(stored.hand.room_id).as_str();
                    let candidate_dedups = collect_candidate_dedups(
                        stored.hand.dedup_key,
                        Some(room_str),
                        (!room_hand_id.trim().is_empty()).then_some(room_hand_id.as_str()),
                    );
                    let best_eval_meta = db
                        .get_bulochka_hand_eval(hand_uid, Some(hero_pid))?
                        .filter(|e| e.hero_player_id > 0 || allow_hero_alias)
                        .filter(|e| {
                            local_eval_payload_matches_hero_for_row(
                                &e.payload_json,
                                e.hero_player_id,
                                eligibility.hero_nick.as_deref(),
                                allow_hero_alias,
                                &other_seat_nicks,
                            )
                        });
                    let cached_eval = best_eval_meta
                        .as_ref()
                        .and_then(|m| serde_json::from_str::<BulochkaEvalPayload>(&m.payload_json).ok());
                    (
                        hero_pid,
                        eval_key,
                        dedup_key,
                        room_hand_id,
                        hero_nick,
                        hh_text,
                        eligibility.hero_nick,
                        allow_hero_alias,
                        other_seat_nicks,
                        candidate_dedups,
                        cached_eval,
                        best_eval_meta,
                    )
                };

                // Fallback to cross-DB `global_hand_evals` & `cabinet_mistakes` outside `db` lock
                // so model probabilities shown in the UI always reach Bulochka's Ask prompt.
                if dedup_key != 0 {
                    if let Ok(store) = state_cl.bulochka_cabinet.lock() {
                        if let Some(g) = select_best_global_hand_eval_for_hero(
                            &store,
                            dedup_key,
                            elig_hero_nick.as_deref(),
                            allow_hero_alias,
                            &other_seat_nicks,
                            false,
                        ) {
                            let replace = match best_eval_meta.as_ref() {
                                None => true,
                                Some(cur) => eval_candidate_beats_current(
                                    &g.source,
                                    extract_payload_model_ver(&g.payload_json),
                                    g.updated_at,
                                    &cur.source,
                                    extract_payload_model_ver(&cur.payload_json),
                                    cur.updated_at,
                                ),
                            };
                            if replace {
                                if let Ok(p) = serde_json::from_str::<BulochkaEvalPayload>(&g.payload_json) {
                                    cached_eval = Some(p);
                                    best_eval_meta = Some(global_eval_to_local_record(&g, hand_uid, hero_pid));
                                }
                            }
                        }
                        if let Some(scope_key) =
                            cabinet_scope_key_from_state(&state_cl, None).ok().flatten()
                        {
                            let mut room_hand_ids = Vec::new();
                            if !room_hand_id.trim().is_empty() {
                                room_hand_ids.push(room_hand_id.clone());
                            }
                            if let Ok(Some(cab)) = store.find_cabinet_mistake_for_local_hand(
                                &scope_key,
                                &candidate_dedups,
                                &room_hand_ids,
                                elig_hero_nick.as_deref(),
                                allow_hero_alias,
                                &other_seat_nicks,
                            ) {
                                if local_eval_payload_matches_hero(
                                    &cab.payload_json,
                                    elig_hero_nick.as_deref(),
                                    allow_hero_alias,
                                    &other_seat_nicks,
                                ) {
                                    let replace = match best_eval_meta.as_ref() {
                                        None => true,
                                        Some(cur) => eval_candidate_beats_current(
                                            "vychitka",
                                            extract_payload_model_ver(&cab.payload_json),
                                            cab.updated_at,
                                            &cur.source,
                                            extract_payload_model_ver(&cur.payload_json),
                                            cur.updated_at,
                                        ),
                                    };
                                    if replace {
                                        if let Ok(p) =
                                            serde_json::from_str::<BulochkaEvalPayload>(&cab.payload_json)
                                        {
                                            cached_eval = Some(p);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                let prompt = build_ask_prompt(
                    &user_q_cl,
                    &lang_cl,
                    cached_eval.as_ref(),
                    req.focus_dec_index,
                    &hh_text,
                    false,
                )?;
                Ok((
                    hero_pid,
                    prompt,
                    eval_key,
                    dedup_key,
                    room_hand_id,
                    hero_nick,
                ))
            },
        )
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let mut body = serde_json::json!({
        "text": prompt_text,
        "model": model,
        "effort": effort,
        "lang": lang,
    });
    if let Some(ref tid) = req.thread_id {
        if !tid.trim().is_empty() {
            body["thread"] = serde_json::Value::String(tid.trim().to_string());
        }
    }

    let url = format!("{}/api/v1/ask", local.base_url);
    let resp = state
        .bulochka_http
        .post(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .json(&body)
        .send()
        .await
        .map_err(|e| ApiError::internal(format!("bulochka.gg недоступен: {e}")))?;

    let status = resp.status().as_u16();
    if status >= 400 {
        let raw = resp.text().await.unwrap_or_default();
        let friendly = extract_api_error_message(&raw)
            .unwrap_or_else(|| format!("Ошибка bulochka.gg ({status}): {raw}"));
        return Err(ApiError::bad_request(friendly));
    }

    let v: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| ApiError::internal(format!("некорректный ответ /api/v1/ask: {e}")))?;
    let ask_id = v
        .get("id")
        .and_then(|x| x.as_str())
        .ok_or_else(|| ApiError::internal("missing ask id from bulochka.gg"))?
        .to_string();
    let thread_id = v
        .get("thread")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let price_credits = v
        .get("price_credits")
        .and_then(|x| x.as_u64())
        .unwrap_or(1) as u32;
    let now = now_unix_secs();

    let display_prompt = if !req.question.as_deref().unwrap_or("").trim().is_empty() {
        req.question.unwrap_or_default().trim().to_string()
    } else if is_followup {
        prompt_text.clone()
    } else {
        "Разобрать раздачу с Булочкой".to_string()
    };

    let rec = BulochkaHandAskRecord {
        ask_id: ask_id.clone(),
        hand_uid,
        hero_player_id: hero_pid,
        thread_id,
        model,
        effort,
        prompt_text: display_prompt,
        status: "running".to_string(),
        answer_md: String::new(),
        answered_by: String::new(),
        price_credits,
        error_text: String::new(),
        created_at: now,
        updated_at: now,
    };

    let cab_rec = build_global_ask_from_local_ask(
        &rec,
        eval_key,
        dedup_key,
        room_hand_id,
        hero_nick,
    );
    let rec_save = rec.clone();
    let cab_save = cab_rec.clone();
    let db_save = db_arc.clone();
    let state_save = state.clone();
    tokio::task::spawn_blocking(move || -> ApiResult<()> {
        {
            let db = db_save
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            db.upsert_bulochka_hand_ask(&rec_save)?;
        }
        if let Ok(store) = state_save.bulochka_cabinet.lock() {
            let _ = store.upsert_cabinet_ask(&cab_save);
        }
        Ok(())
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    // Background poller so answer finishes & persists in BOTH local & global stores even if user switches hands!
    // Hold `Weak` across sleeps so switching/evicting DBs or server shutdown releases `.write.lock` immediately.
    let st_weak: Weak<AppState> = Arc::downgrade(&state);
    let db_weak: Weak<std::sync::RwLock<Database>> = Arc::downgrade(&db_arc);
    let base_bg = local.base_url.clone();
    let key_bg = api_key.clone();
    let mut bg_rec = rec.clone();
    let mut bg_cab = cab_rec;
    tokio::spawn(async move {
        let poll_url = format!("{base_bg}/api/v1/ask/{ask_id}");
        for _ in 0..360 {
            tokio::time::sleep(Duration::from_secs(4)).await;
            let Some(st_bg) = st_weak.upgrade() else {
                break;
            };
            let Ok(r) = st_bg
                .bulochka_http
                .get(&poll_url)
                .header("Authorization", format!("Bearer {key_bg}"))
                .send()
                .await
            else {
                continue;
            };
            if !r.status().is_success() {
                continue;
            }
            let Ok(j) = r.json::<serde_json::Value>().await else {
                continue;
            };
            if !apply_ask_poll_response(&st_bg, &j, &mut bg_rec) {
                continue;
            }
            bg_cab.status = bg_rec.status.clone();
            bg_cab.answer_md = bg_rec.answer_md.clone();
            bg_cab.answered_by = bg_rec.answered_by.clone();
            bg_cab.error_text = bg_rec.error_text.clone();
            bg_cab.updated_at = bg_rec.updated_at;
            let to_save = bg_rec.clone();
            let cab_to_save = bg_cab.clone();
            let db_w_weak = db_weak.clone();
            let st_w = st_bg;
            let _ = tokio::task::spawn_blocking(move || {
                if let Some(db_w) = db_w_weak.upgrade() {
                    if let Ok(db) = db_w.read() {
                        let _ = db.upsert_bulochka_hand_ask(&to_save);
                    }
                }
                if let Ok(store) = st_w.bulochka_cabinet.lock() {
                    let _ = store.upsert_cabinet_ask(&cab_to_save);
                }
            })
            .await;
            break;
        }
    });

    Ok(Json(rec))
}

#[derive(Deserialize, Default)]
pub struct CabinetHandQuery {
    #[serde(default)]
    pub player: Option<String>,
}

pub async fn get_cabinet_hand(
    State(state): State<Arc<AppState>>,
    AxumPath(remote_hand_id): AxumPath<String>,
    Query(q): Query<CabinetHandQuery>,
) -> ApiResult<Json<HandDetailResponse>> {
    let scope_key = cabinet_scope_key_from_state(&state, q.player.as_deref())?
        .ok_or_else(|| ApiError::bad_request("API-ключ bulochka.gg не подключён"))?;
    let active_db = active_db_opt(&state);
    let state_cl = state.clone();
    let rid = remote_hand_id.trim().to_string();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<HandDetailResponse> {
        let rec = {
            let store = state_cl
                .bulochka_cabinet
                .lock()
                .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
            store
                .get_cabinet_mistake(&scope_key, &rid)?
                .ok_or_else(|| ApiError::not_found(format!("cabinet hand {rid} not found")))?
        };

        let target_nick = (!rec.hero_nick.trim().is_empty()).then_some(rec.hero_nick.as_str());
        if !rec.raw_text.trim().is_empty() {
            let (mut canonical, _) =
                crate::importer::process_hand_chunk(vec![rec.raw_text.clone()], true, 1);
            if let Some(ch) = canonical.pop() {
                let mut detail =
                    crate::handlers_hands::build_hand_detail_from_canonical(&ch, target_nick)?;
                enrich_hand_detail_from_bulochka_payload(
                    &mut detail,
                    &rec.payload_json,
                    &rec.room,
                    &rec.room_hand_id,
                );
                return Ok(detail);
            }
        }

        if let Some((_, db_arc)) = active_db {
            if let Ok(db) = db_arc.read() {
                let mut uid_hit: Option<u64> = None;
                if rec.dedup_key != 0 && db.fast_live_hand_count() <= 2_000_000 {
                    let ks = HashSet::from([rec.dedup_key]);
                    uid_hit = db
                        .lookup_hand_uids_by_dedup_keys(&ks)?
                        .get(&rec.dedup_key)
                        .copied();
                }
                if uid_hit.is_none() && !rec.room_hand_id.is_empty() {
                    if let Ok(Some((uid, _))) =
                        db.lookup_bulochka_sent_hand_by_room_id(None, &rec.room_hand_id)
                    {
                        uid_hit = Some(uid);
                    }
                }
                if let Some(uid) = uid_hit {
                    if let Ok(Some(stored)) = db.get_hand_by_uid(uid) {
                        let target_pid = (!rec.hero_nick.trim().is_empty())
                            .then(|| resolve_hero_pid_in_hand(&db, uid, Some(&rec.hero_nick), 0));
                        let mut detail = crate::handlers_hands::build_hand_detail_from_stored(
                            &db,
                            &stored,
                            target_pid,
                        )?;
                        enrich_hand_detail_from_bulochka_payload(
                            &mut detail,
                            &rec.payload_json,
                            &rec.room,
                            &rec.room_hand_id,
                        );
                        return Ok(detail);
                    }
                }
            }
        }

        Err(ApiError::bad_request(
            "Для этой раздачи кабинета нет текста hand_history — выполните синхронизацию кабинета",
        ))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn get_cabinet_hand_state(
    State(state): State<Arc<AppState>>,
    AxumPath(remote_hand_id): AxumPath<String>,
    Query(q): Query<CabinetHandQuery>,
) -> ApiResult<Json<BulochkaHandStateResponse>> {
    let scope_key = cabinet_scope_key_from_state(&state, q.player.as_deref())?
        .ok_or_else(|| ApiError::bad_request("API-ключ bulochka.gg не подключён"))?;
    let (min_age_minutes, coach_mode) = state
        .bulochka_account_cache
        .lock()
        .ok()
        .and_then(|c| c.as_ref().map(|a| (a.limits.evaluate_min_age_minutes, a.coach_mode)))
        .unwrap_or((DEFAULT_EVAL_MIN_AGE_MINUTES, false));
    let is_custom_player = q.player.as_deref().is_some_and(|s| !s.trim().is_empty());
    let state_cl = state.clone();
    let rid = remote_hand_id.trim().to_string();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<BulochkaHandStateResponse> {
        ensure_all_known_db_asks_migrated(&state_cl);
        let store = state_cl
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        let rec = store
            .get_cabinet_mistake(&scope_key, &rid)?
            .ok_or_else(|| ApiError::not_found(format!("cabinet hand {rid} not found")))?;
        let rid_for_dedup = if !rec.room_hand_id.trim().is_empty() {
            rec.room_hand_id.as_str()
        } else {
            rid.as_str()
        };
        let cab_dedups = collect_candidate_dedups(
            rec.dedup_key,
            (!rec.room.trim().is_empty()).then_some(rec.room.as_str()),
            Some(rid_for_dedup),
        );
        let eval_key = compute_global_eval_key(
            rec.dedup_key,
            &rec.room_hand_id,
            &rec.hero_nick,
            "cabinet",
            0,
            0,
        );
        let cab_allow_alias =
            (!coach_mode && !is_custom_player) || rec.hero_nick.trim().eq_ignore_ascii_case("Hero");
        let cab_asks = store.list_asks_for_hand_strict(
            Some(&scope_key),
            Some(&rid),
            Some(&eval_key),
            &cab_dedups,
            (!rec.room_hand_id.trim().is_empty()).then_some(rec.room_hand_id.as_str()),
            (!rec.hero_nick.trim().is_empty()).then_some(rec.hero_nick.as_str()),
            cab_allow_alias,
            &[],
        )?;

        let mut payload = serde_json::from_str::<BulochkaEvalPayload>(&rec.payload_json).ok();
        if let Some(ref mut p) = payload {
            normalize_and_sort_eval_decisions(&mut p.decisions);
        }
        let age_minutes = if rec.timestamp_utc > 0 {
            ((now_unix_secs() - rec.timestamp_utc) / 60).max(0)
        } else {
            min_age_minutes as i64
        };
        let can_ask = !rec.raw_text.trim().is_empty();
        let reason = if !can_ask {
            Some("Нет текста раздачи (hand_history) — нажмите «Синхр. кабинет»".to_string())
        } else {
            None
        };
        let eligibility = HandEligibilityDto {
            is_mtt_nlh: true,
            is_supported_nlh: true,
            game_format: payload
                .as_ref()
                .and_then(|p| infer_payload_game_format(p).map(String::from)),
            has_hero_cards: !rec.hole_cards.trim().is_empty(),
            has_hero_decisions: true,
            hero_player_id: None,
            hero_nick: (!rec.hero_nick.trim().is_empty()).then_some(rec.hero_nick.clone()),
            age_minutes,
            min_age_minutes,
            too_fresh_rta: false,
            can_evaluate: false,
            can_ask,
            reason,
        };
        let eval_meta = Some(BulochkaHandEvalRecord {
            hand_uid: 0,
            hero_player_id: 0,
            source: payload
                .as_ref()
                .map(|p| p.source.clone())
                .unwrap_or_else(|| "vychitka".to_string()),
            worst_zone: rec.worst_zone,
            primary_topic: rec.primary_topic,
            primary_street: rec.primary_street,
            hero_dec_index: rec.hero_dec_index,
            min_hero_prob: rec.min_hero_prob,
            reviewed: rec.reviewed,
            starred: rec.starred,
            payload_json: rec.payload_json,
            updated_at: rec.updated_at,
        });
        let asks = cab_asks.into_iter().map(cabinet_ask_to_dto).collect();
        Ok(BulochkaHandStateResponse {
            hand_uid: 0,
            db_uuid: String::new(),
            eligibility,
            eval: payload,
            eval_meta,
            asks,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn ask_cabinet_hand(
    State(state): State<Arc<AppState>>,
    AxumPath(remote_hand_id): AxumPath<String>,
    Json(req): Json<AskHandRequest>,
) -> ApiResult<Json<BulochkaHandAskRecord>> {
    let local = read_local_config(&state)?;
    let api_key = local
        .api_key
        .ok_or_else(|| ApiError::bad_request("Сначала подключите API-ключ bulochka.gg в Настройках"))?;
    let model = req
        .model
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(normalize_ask_model)
        .unwrap_or_else(|| normalize_ask_model(&local.ask_model));
    let effort = req
        .effort
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| local.ask_effort.clone());
    let lang = req
        .lang
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s == "ru" || s == "en")
        .unwrap_or_else(|| state.ui_language());
    let scope_key = cabinet_scope_key(&local.base_url, &api_key, req.player.as_deref());
    let user_q = req.question.clone().unwrap_or_default().trim().to_string();
    let is_followup = req
        .thread_id
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty());

    let state_cl = state.clone();
    let sk_cl = scope_key.clone();
    let rid = remote_hand_id.trim().to_string();
    let rid_cl = rid.clone();
    let user_q_cl = user_q.clone();
    let lang_cl = lang.clone();
    let (hero_nick, eval_key, dedup_key, room_hand_id, prompt_text) = tokio::task::spawn_blocking(
        move || -> ApiResult<(String, String, u64, String, String)> {
            let store = state_cl
                .bulochka_cabinet
                .lock()
                .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
            let rec = store
                .get_cabinet_mistake(&sk_cl, &rid_cl)?
                .ok_or_else(|| ApiError::not_found(format!("cabinet hand {rid_cl} not found")))?;
            let eval_key = compute_global_eval_key(
                rec.dedup_key,
                &rec.room_hand_id,
                &rec.hero_nick,
                "cabinet",
                0,
                0,
            );
            let rh_id = rec.room_hand_id.clone();
            if is_followup {
                let p = build_ask_prompt(&user_q_cl, &lang_cl, None, req.focus_dec_index, "", true)?;
                return Ok((rec.hero_nick, eval_key, rec.dedup_key, rh_id, p));
            }
            if rec.raw_text.trim().is_empty() {
                return Err(ApiError::bad_request(
                    "Нет текста раздачи (hand_history) — нажмите «Синхр. кабинет»",
                ));
            }
            let cached_eval = serde_json::from_str::<BulochkaEvalPayload>(&rec.payload_json).ok();
            let prompt = build_ask_prompt(
                &user_q_cl,
                &lang_cl,
                cached_eval.as_ref(),
                req.focus_dec_index,
                &rec.raw_text,
                false,
            )?;
            Ok((rec.hero_nick, eval_key, rec.dedup_key, rh_id, prompt))
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let mut body = serde_json::json!({
        "text": prompt_text,
        "model": model,
        "effort": effort,
        "lang": lang,
    });
    if let Some(ref tid) = req.thread_id {
        if !tid.trim().is_empty() {
            body["thread"] = serde_json::Value::String(tid.trim().to_string());
        }
    }

    let url = format!("{}/api/v1/ask", local.base_url);
    let resp = state
        .bulochka_http
        .post(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .json(&body)
        .send()
        .await
        .map_err(|e| ApiError::internal(format!("bulochka.gg недоступен: {e}")))?;

    let status = resp.status().as_u16();
    if status >= 400 {
        let raw = resp.text().await.unwrap_or_default();
        let friendly = extract_api_error_message(&raw)
            .unwrap_or_else(|| format!("Ошибка bulochka.gg ({status}): {raw}"));
        return Err(ApiError::bad_request(friendly));
    }

    let v: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| ApiError::internal(format!("некорректный ответ /api/v1/ask: {e}")))?;
    let ask_id = v
        .get("id")
        .and_then(|x| x.as_str())
        .ok_or_else(|| ApiError::internal("missing ask id from bulochka.gg"))?
        .to_string();
    let thread_id = v
        .get("thread")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let price_credits = v
        .get("price_credits")
        .and_then(|x| x.as_u64())
        .unwrap_or(1) as u32;
    let now = now_unix_secs();

    let display_prompt = if !req.question.as_deref().unwrap_or("").trim().is_empty() {
        req.question.unwrap_or_default().trim().to_string()
    } else if is_followup {
        prompt_text.clone()
    } else {
        "Разобрать раздачу с Булочкой".to_string()
    };

    let cab_rec = BulochkaCabinetAskRecord {
        ask_id: ask_id.clone(),
        scope_key,
        remote_hand_id: rid,
        eval_key,
        dedup_key,
        room_hand_id,
        hero_nick,
        thread_id,
        model,
        effort,
        prompt_text: display_prompt,
        status: "running".to_string(),
        answer_md: String::new(),
        answered_by: String::new(),
        price_credits,
        error_text: String::new(),
        created_at: now,
        updated_at: now,
    };

    let cab_save = cab_rec.clone();
    let state_save = state.clone();
    tokio::task::spawn_blocking(move || -> ApiResult<()> {
        let store = state_save
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        store.upsert_cabinet_ask(&cab_save)?;
        Ok(())
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let dto = cabinet_ask_to_dto(cab_rec.clone());
    let st_bg = state.clone();
    let base_bg = local.base_url.clone();
    let key_bg = api_key.clone();
    let mut bg_dto = dto.clone();
    let mut bg_cab = cab_rec;
    tokio::spawn(async move {
        let poll_url = format!("{base_bg}/api/v1/ask/{ask_id}");
        for _ in 0..360 {
            tokio::time::sleep(Duration::from_secs(4)).await;
            let Ok(r) = st_bg
                .bulochka_http
                .get(&poll_url)
                .header("Authorization", format!("Bearer {key_bg}"))
                .send()
                .await
            else {
                continue;
            };
            if !r.status().is_success() {
                continue;
            }
            let Ok(j) = r.json::<serde_json::Value>().await else {
                continue;
            };
            if !apply_ask_poll_response(&st_bg, &j, &mut bg_dto) {
                continue;
            }
            bg_cab.status = bg_dto.status.clone();
            bg_cab.answer_md = bg_dto.answer_md.clone();
            bg_cab.answered_by = bg_dto.answered_by.clone();
            bg_cab.error_text = bg_dto.error_text.clone();
            bg_cab.updated_at = bg_dto.updated_at;
            let to_save = bg_cab.clone();
            let st_w = st_bg.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(store) = st_w.bulochka_cabinet.lock() {
                    let _ = store.upsert_cabinet_ask(&to_save);
                }
            })
            .await;
            break;
        }
    });

    Ok(Json(dto))
}

pub async fn get_ask_status(
    State(state): State<Arc<AppState>>,
    AxumPath(ask_id): AxumPath<String>,
) -> ApiResult<Json<BulochkaHandAskRecord>> {
    let active_db = active_db_opt(&state).map(|(_, d)| d);
    let state_cab = state.clone();
    let aid_cab = ask_id.clone();
    let db_lookup = active_db.clone();
    let (cab_hit, local_hit) = tokio::task::spawn_blocking(
        move || -> ApiResult<(Option<BulochkaCabinetAskRecord>, Option<BulochkaHandAskRecord>)> {
            let cab = {
                let store = state_cab
                    .bulochka_cabinet
                    .lock()
                    .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
                store.get_cabinet_ask(&aid_cab)?
            };
            let local = if let Some(ref db_arc) = db_lookup {
                let db = db_arc
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                db.get_bulochka_hand_ask(&aid_cab)?
            } else {
                None
            };
            Ok((cab, local))
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    if let Some(mut cab_rec) = cab_hit {
        let mut dto = cabinet_ask_to_dto(cab_rec.clone());
        if let Some(ref loc) = local_hit {
            dto.hand_uid = loc.hand_uid;
            dto.hero_player_id = loc.hero_player_id;
            if ask_status_rank(&loc.status) > ask_status_rank(&dto.status) {
                dto = loc.clone();
            }
        }
        if dto.status == "running" {
            let local = read_local_config(&state)?;
            if let Some(api_key) = local.api_key {
                let poll_url = format!("{}/api/v1/ask/{}", local.base_url, ask_id);
                if let Ok(r) = state
                    .bulochka_http
                    .get(&poll_url)
                    .header("Authorization", format!("Bearer {api_key}"))
                    .send()
                    .await
                {
                    if r.status().is_success() {
                        if let Ok(j) = r.json::<serde_json::Value>().await {
                            if apply_ask_poll_response(&state, &j, &mut dto) {
                                cab_rec.status = dto.status.clone();
                                cab_rec.answer_md = dto.answer_md.clone();
                                cab_rec.answered_by = dto.answered_by.clone();
                                cab_rec.error_text = dto.error_text.clone();
                                cab_rec.updated_at = dto.updated_at;
                                let save_cab = cab_rec.clone();
                                let save_loc = local_hit.as_ref().map(|_| dto.clone());
                                let st_w = state.clone();
                                let db_w = active_db.clone();
                                let _ = tokio::task::spawn_blocking(move || {
                                    if let Ok(store) = st_w.bulochka_cabinet.lock() {
                                        let _ = store.upsert_cabinet_ask(&save_cab);
                                    }
                                    if let (Some(loc_rec), Some(db_arc)) = (save_loc, db_w) {
                                        if let Ok(db) = db_arc.read() {
                                            let _ = db.upsert_bulochka_hand_ask(&loc_rec);
                                        }
                                    }
                                })
                                .await;
                            }
                        }
                    }
                }
            }
        }
        return Ok(Json(dto));
    }

    let mut rec = local_hit.ok_or_else(|| ApiError::not_found(format!("ask {ask_id} not found")))?;
    if rec.status == "running" {
        let local = read_local_config(&state)?;
        if let Some(api_key) = local.api_key {
            let poll_url = format!("{}/api/v1/ask/{}", local.base_url, ask_id);
            if let Ok(r) = state
                .bulochka_http
                .get(&poll_url)
                .header("Authorization", format!("Bearer {api_key}"))
                .send()
                .await
            {
                if r.status().is_success() {
                    if let Ok(j) = r.json::<serde_json::Value>().await {
                        if apply_ask_poll_response(&state, &j, &mut rec) {
                            let save_rec = rec.clone();
                            let st_w = state.clone();
                            let db_w = active_db.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                if let Some(db_arc) = db_w {
                                    if let Ok(db) = db_arc.read() {
                                        let _ = db.upsert_bulochka_hand_ask(&save_rec);
                                    }
                                }
                                if let Ok(store) = st_w.bulochka_cabinet.lock() {
                                    if let Ok(Some(mut cab)) = store.get_cabinet_ask(&save_rec.ask_id) {
                                        cab.status = save_rec.status.clone();
                                        cab.answer_md = save_rec.answer_md.clone();
                                        cab.answered_by = save_rec.answered_by.clone();
                                        cab.error_text = save_rec.error_text.clone();
                                        cab.updated_at = save_rec.updated_at;
                                        let _ = store.upsert_cabinet_ask(&cab);
                                    }
                                }
                            })
                            .await;
                        }
                    }
                }
            }
        }
    }
    Ok(Json(rec))
}

// ============================================================================
// Batch Vychitka: Preview, Smart Deduplicated Upload, Sync, Mistakes & Marks
// ============================================================================

#[derive(Deserialize)]
pub struct VychitkaSelectionRequest {
    #[serde(default)]
    pub subject: SubjectSpec,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub hand_uids: Vec<u64>,
    #[serde(default)]
    pub include_already_sent: bool,
    #[serde(default)]
    pub max_hands: Option<usize>,
    #[serde(default)]
    pub upload_name: Option<String>,
    #[serde(default)]
    pub coach_player_name: Option<String>,
}

#[derive(Serialize)]
pub struct VychitkaPreviewResponse {
    pub subject_label: String,
    pub hero_player_id: Option<u64>,
    pub hero_player_ids: Vec<u64>,
    pub hero_nick: Option<String>,
    pub total_scanned: u64,
    pub eligible_mtt_nlh: u64,
    #[serde(default)]
    pub eligible_mtt_hands: u64,
    #[serde(default)]
    pub eligible_cash_hands: u64,
    pub already_sent: u64,
    pub already_in_cabinet: u64,
    pub new_to_send: u64,
    pub skipped_non_mtt_or_plo: u64,
    pub skipped_no_cards: u64,
    pub skipped_rit: u64,
    pub skipped_no_decision: u64,
    pub in_progress_hands: u64,
    pub active_uploads_count: u32,
    pub cabinet_covered_until: Option<String>,
    pub cabinet_school_auto_upload: bool,
    pub cabinet_sync_required: bool,
    pub cabinet_total_hands: u64,
    pub cabinet_last_synced_at: i64,
    pub will_send: u64,
    pub chunks_needed: u32,
    pub warning: Option<String>,
    pub is_cabinet_owner: bool,
    pub known_cards_pct: Option<f64>,
}

fn resolve_hero_pids(
    state: &AppState,
    db: &Database,
    spec: &SubjectSpec,
) -> ApiResult<(Vec<u64>, String, Option<String>)> {
    let (subj, label) = resolve_subject_global(state, db, spec)?;
    match subj {
        Subject::SinglePlayer(pid) => {
            let nick = db.player_name_owned(pid).map(|(_, n)| n.to_string());
            Ok((vec![pid], label, nick))
        }
        Subject::Alias { members, .. } => {
            let mut pids: Vec<u64> = members.into_iter().map(|m| m.player_id).collect();
            pids.sort_unstable();
            pids.dedup();
            let nick = pids
                .first()
                .and_then(|pid| db.player_name_owned(*pid).map(|(_, n)| n.to_string()));
            Ok((pids, label, nick))
        }
        Subject::Cohort { mut player_ids, .. } => {
            player_ids.sort_unstable();
            player_ids.dedup();
            let nick = player_ids
                .first()
                .and_then(|pid| db.player_name_owned(*pid).map(|(_, n)| n.to_string()));
            Ok((player_ids, label, nick))
        }
        Subject::AllPlayers | Subject::RoomFilter(_) => Ok((Vec::new(), label, None)),
    }
}

/// Preflop flags guaranteed to be set strictly when Hero performed a voluntary `ActionKind::is_decision()`.
/// Checking `(preflop_flags & VYCHITKA_DEFINITELY_HAD_DECISION_FLAGS) != 0` avoids decompressing `events.zst`
/// on ~99% of known-card hands while falling back to exact event inspection on walks/forced all-ins/calls.
const VYCHITKA_DEFINITELY_HAD_DECISION_FLAGS: u64 = pf_flags::VPIP
    | pf_flags::PFR
    | pf_flags::THREE_BET
    | pf_flags::THREE_BET_OPP
    | pf_flags::FOUR_BET
    | pf_flags::FOUR_BET_OPP
    | pf_flags::LIMP
    | pf_flags::LIMP_OPP
    | pf_flags::RFI
    | pf_flags::RFI_OPP
    | pf_flags::COLD_CALL
    | pf_flags::SQUEEZE
    | pf_flags::CBET_FLOP
    | pf_flags::CBET_FLOP_OPP
    | pf_flags::FOLD_TO_3BET
    | pf_flags::FOLD_TO_3BET_OPP
    | pf_flags::CALL_3BET
    | pf_flags::FOLD_TO_CBET_FLOP
    | pf_flags::FOLD_TO_CBET_FLOP_OPP;

fn scan_vychitka_candidates(
    state: &AppState,
    db: &Database,
    req: &VychitkaSelectionRequest,
    collect_uids: bool,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> ApiResult<(VychitkaPreviewResponse, Vec<(u64, u64)>)> {
    let (hero_pids, subject_label, hero_nick) = resolve_hero_pids(state, db, &req.subject)?;
    let qf = match &req.filter {
        Some(f) => Some(build_query_filter(Some(f))?),
        None => None,
    };
    let primary_pid = hero_pids.first().copied();

    let local_cfg = read_local_config(state).ok();
    let has_api_key = local_cfg
        .as_ref()
        .and_then(|c| c.api_key.as_ref())
        .is_some();
    let cur_key_last4 = local_cfg
        .as_ref()
        .and_then(|c| c.api_key.as_deref().and_then(mask_last4));
    let cur_player_scope = req
        .coach_player_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let cabinet_state = load_cabinet_state_global(state, cur_player_scope)
        .filter(|c| cabinet_matches_scope(c, cur_key_last4.as_deref(), cur_player_scope))
        .or_else(|| load_cabinet_state_for_scope(db, cur_key_last4.as_deref(), cur_player_scope));
    let is_school_plan = state
        .bulochka_account_cache
        .lock()
        .ok()
        .and_then(|c| c.as_ref().and_then(|a| a.plan.as_ref()).and_then(|p| p.kind.clone()))
        .is_some_and(|k| k.eq_ignore_ascii_case("school"));
    let cabinet_synced = cabinet_state.as_ref().is_some_and(|c| c.last_synced_at > 0);
    let cabinet_covered_until_raw = cabinet_state.as_ref().and_then(|c| c.last_day.clone());
    let cabinet_school_auto_upload = cabinet_state
        .as_ref()
        .is_some_and(|c| c.school_auto_upload)
        || is_school_plan;
    let cabinet_total_hands = cabinet_state.as_ref().map_or(0, |c| c.total_hands);
    let cabinet_last_synced_at = cabinet_state.as_ref().map_or(0, |c| c.last_synced_at);

    if hero_pids.is_empty() && req.hand_uids.is_empty() {
        let warning = match &req.subject {
            SubjectSpec::Alias { .. } => "В текущей базе нет ни одной раздачи по никам этого алиаса. Проверьте привязку ников/румов в редакторе алиаса.".to_string(),
            _ => "Выберите конкретного игрока или алиас в верхней панели — Вычитка ищет ошибки одного героя или алиаса, а не всего пула.".to_string(),
        };
        return Ok((
            VychitkaPreviewResponse {
                subject_label,
                hero_player_id: None,
                hero_player_ids: Vec::new(),
                hero_nick: None,
                total_scanned: 0,
                eligible_mtt_nlh: 0,
                eligible_mtt_hands: 0,
                eligible_cash_hands: 0,
                already_sent: 0,
                already_in_cabinet: 0,
                new_to_send: 0,
                skipped_non_mtt_or_plo: 0,
                skipped_no_cards: 0,
                skipped_rit: 0,
                skipped_no_decision: 0,
                in_progress_hands: 0,
                active_uploads_count: 0,
                cabinet_covered_until: cabinet_covered_until_raw,
                cabinet_school_auto_upload,
                cabinet_sync_required: false,
                cabinet_total_hands,
                cabinet_last_synced_at,
                will_send: 0,
                chunks_needed: 0,
                warning: Some(warning),
                is_cabinet_owner: false,
                known_cards_pct: None,
            },
            Vec::new(),
        ));
    }

    let provisional_owner = !hero_pids.is_empty()
        && cabinet_state
            .as_ref()
            .is_none_or(|c| subject_matches_cabinet_owner(db, c, &hero_pids, hero_nick.as_deref()));

    let mut sent_set: HashSet<u64> = HashSet::new();
    for &pid in &hero_pids {
        if let Ok(s) = db.get_bulochka_sent_hand_uids(pid) {
            sent_set.extend(s);
        }
    }

    // Count active (uploading/queued/running/processing) uploads so UI shows "в проверке" separately from "проверено"
    let active_uploads = db
        .list_bulochka_uploads(50)
        .unwrap_or_default()
        .into_iter()
        .filter(|u| is_active_upload_status(&u.status))
        .collect::<Vec<_>>();
    let active_uploads_count = active_uploads.len() as u32;
    let in_progress_hands: u64 = active_uploads.iter().map(|u| u.hands_sent).sum();

    let max_send = req.max_hands.unwrap_or(100_000).clamp(1, 200_000);
    let collect_cap = max_send.saturating_add((max_send / 4).max(500)).min(250_000);
    let mut db_sent_total = 0u64;
    let mut db_sent_per_day: HashMap<String, u64> = HashMap::new();
    let mut need_cabinet_day_check = false;
    if provisional_owner {
        if let Some(cab) = cabinet_state.as_ref().filter(|c| !c.days.is_empty()) {
            let db_sent_uids = db.get_all_bulochka_sent_hand_uids().unwrap_or_default();
            db_sent_total = db_sent_uids.len() as u64;
            let cab_effective_total = cab.total_hands.max(cab.days.values().copied().sum::<u64>());
            need_cabinet_day_check = cab_effective_total == 0 || db_sent_total < cab_effective_total;
            if need_cabinet_day_check {
                for uid in db_sent_uids {
                    if let Some(ts) = db.hand_timestamp_utc_by_uid(uid) {
                        *db_sent_per_day.entry(day_msk_from_utc_secs(ts)).or_insert(0) += 1;
                    }
                }
            }
        }
    }
    let mut unsent_per_day: HashMap<String, u64> = HashMap::new();
    let mut cab_day_unsent_candidates: Vec<(u64, u64, i64, String)> = Vec::new();

    let mut total_scanned = 0u64;
    let mut eligible_mtt_nlh = 0u64;
    let mut eligible_mtt_hands = 0u64;
    let mut eligible_cash_hands = 0u64;
    let mut already_sent = 0u64;
    let mut already_in_cabinet = 0u64;
    let mut new_to_send = 0u64;
    let mut skipped_non_mtt_or_plo = 0u64;
    let mut skipped_no_cards = 0u64;
    let mut skipped_rit = 0u64;
    let mut skipped_no_decision = 0u64;
    let mut chosen: Vec<(u64, u64)> = Vec::new();
    let mut cab_candidate_uids: Vec<(u64, u64)> = Vec::new();
    let mut seen_uid: HashSet<u64> = HashSet::new();

    let compiled_qf = qf
        .as_ref()
        .map(|f| f.compile(&pd_stats::Subject::AllPlayers));

    if hero_pids.len() == 1 && req.hand_uids.is_empty() {
        let pid = hero_pids[0];
        struct SegVychitkaAcc {
            total_scanned: u64,
            eligible_mtt_nlh: u64,
            eligible_mtt_hands: u64,
            eligible_cash_hands: u64,
            already_sent: u64,
            new_to_send: u64,
            skipped_non_mtt_or_plo: u64,
            skipped_no_cards: u64,
            skipped_rit: u64,
            skipped_no_decision: u64,
            chosen: Vec<(u64, u64)>,
            unsent_per_day: HashMap<String, u64>,
            cab_day_unsent_candidates: Vec<(u64, u64, i64, String)>,
        }
        let seg_parts = db
            .fold_player_hands_lazy_events_parallel(
                pid,
                is_cancelled,
                || SegVychitkaAcc {
                    total_scanned: 0,
                    eligible_mtt_nlh: 0,
                    eligible_mtt_hands: 0,
                    eligible_cash_hands: 0,
                    already_sent: 0,
                    new_to_send: 0,
                    skipped_non_mtt_or_plo: 0,
                    skipped_no_cards: 0,
                    skipped_rit: 0,
                    skipped_no_decision: 0,
                    chosen: Vec::new(),
                    unsent_per_day: HashMap::new(),
                    cab_day_unsent_candidates: Vec::new(),
                },
                |acc, h, p, with_events| {
                    if let Some(ref cf) = compiled_qf {
                        if !cf.matches_hand(h, p) {
                            return;
                        }
                        if !cf.decision_stack_filters.is_empty() {
                            let mut stack_ok = true;
                            with_events(&mut |events| {
                                stack_ok = pd_stats::hand_matches_decision_stacks(h, p, events, cf);
                            });
                            if !stack_ok {
                                return;
                            }
                        }
                    }
                    acc.total_scanned += 1;
                    if (h.flags & (hand_flags::HAS_RIT | hand_flags::HAS_TWO_BOARDS)) != 0 {
                        acc.skipped_rit += 1;
                        return;
                    }
                    let Some(disc) = classify_bulochka_format(h) else {
                        acc.skipped_non_mtt_or_plo += 1;
                        return;
                    };
                    if p.hole_len < 2 {
                        acc.skipped_no_cards += 1;
                        return;
                    }
                    // Match `format_hand_as_ps_tournament_utc` 1:1 without decompressing `events.zst`
                    // whenever preflop_flags already prove Hero had a voluntary decision.
                    let has_hero_dec =
                        if (p.preflop_flags & VYCHITKA_DEFINITELY_HAD_DECISION_FLAGS) != 0 {
                            true
                        } else {
                            let mut found = false;
                            with_events(&mut |events| {
                                found = events.iter().any(|e| {
                                    e.actor_seat == p.seat_idx
                                        && ActionKind::from_u8(e.action).is_decision()
                                });
                            });
                            found
                        };
                    if !has_hero_dec {
                        acc.skipped_no_decision += 1;
                        return;
                    }
                    acc.eligible_mtt_nlh += 1;
                    if disc.is_cash() {
                        acc.eligible_cash_hands += 1;
                    } else {
                        acc.eligible_mtt_hands += 1;
                    }
                    if sent_set.contains(&h.hand_uid) {
                        acc.already_sent += 1;
                        if !req.include_already_sent {
                            return;
                        }
                    } else if need_cabinet_day_check {
                        let day = day_msk_from_utc_secs(h.timestamp_utc);
                        if cabinet_state
                            .as_ref()
                            .is_some_and(|c| c.days.get(&day).is_some_and(|&n| n > 0))
                        {
                            *acc.unsent_per_day.entry(day.clone()).or_insert(0) += 1;
                            acc.cab_day_unsent_candidates
                                .push((h.hand_uid, pid, h.timestamp_utc, day));
                            return;
                        } else {
                            acc.new_to_send += 1;
                        }
                    } else {
                        acc.new_to_send += 1;
                    }
                    if collect_uids && acc.chosen.len() < collect_cap {
                        acc.chosen.push((h.hand_uid, pid));
                    }
                },
            )?
            .ok_or_else(|| ApiError::cancelled("vychitka preview cancelled by client"))?;

        for seg_acc in seg_parts {
            total_scanned += seg_acc.total_scanned;
            eligible_mtt_nlh += seg_acc.eligible_mtt_nlh;
            eligible_mtt_hands += seg_acc.eligible_mtt_hands;
            eligible_cash_hands += seg_acc.eligible_cash_hands;
            already_sent += seg_acc.already_sent;
            new_to_send += seg_acc.new_to_send;
            skipped_non_mtt_or_plo += seg_acc.skipped_non_mtt_or_plo;
            skipped_no_cards += seg_acc.skipped_no_cards;
            skipped_rit += seg_acc.skipped_rit;
            skipped_no_decision += seg_acc.skipped_no_decision;
            if collect_uids && chosen.len() < collect_cap {
                let rem = collect_cap - chosen.len();
                chosen.extend(seg_acc.chosen.into_iter().take(rem));
            }
            for (day, cnt) in seg_acc.unsent_per_day {
                *unsent_per_day.entry(day).or_insert(0) += cnt;
            }
            cab_day_unsent_candidates.extend(seg_acc.cab_day_unsent_candidates);
        }
    } else if !req.hand_uids.is_empty() {
        for &uid in &req.hand_uids {
            if is_cancelled() {
                return Err(ApiError::cancelled("vychitka preview cancelled by client"));
            }
            if !seen_uid.insert(uid) {
                continue;
            }
            let Ok(Some(stored)) = db.get_hand_by_uid(uid) else {
                continue;
            };
            total_scanned += 1;
            let h = &stored.hand;
            if (h.flags & (hand_flags::HAS_RIT | hand_flags::HAS_TWO_BOARDS)) != 0 {
                skipped_rit += 1;
                continue;
            }
            let Some(disc) = classify_bulochka_stored(&stored) else {
                skipped_non_mtt_or_plo += 1;
                continue;
            };
            let p_rec = if !hero_pids.is_empty() {
                stored
                    .players
                    .iter()
                    .find(|p| hero_pids.contains(&p.player_id) && (p.preflop_flags & pf_flags::IS_HERO) != 0 && p.hole_len >= 2)
                    .or_else(|| stored.players.iter().find(|p| hero_pids.contains(&p.player_id) && p.hole_len >= 2))
                    .or_else(|| stored.players.iter().find(|p| hero_pids.contains(&p.player_id)))
            } else {
                select_bulochka_hero_rec(&stored.players, None, None, None, |_| None, false)
            };
            let Some(p_rec) = p_rec else {
                skipped_no_cards += 1;
                continue;
            };
            if p_rec.hole_len < 2 {
                skipped_no_cards += 1;
                continue;
            }
            let has_hero_dec = stored
                .events
                .iter()
                .any(|e| e.actor_seat == p_rec.seat_idx && ActionKind::from_u8(e.action).is_decision());
            if !has_hero_dec {
                skipped_no_decision += 1;
                continue;
            }
            eligible_mtt_nlh += 1;
            if disc.is_cash() {
                eligible_cash_hands += 1;
            } else {
                eligible_mtt_hands += 1;
            }
            let was_sent = sent_set.contains(&uid);
            if was_sent {
                already_sent += 1;
                if !req.include_already_sent {
                    continue;
                }
            } else if need_cabinet_day_check {
                let day = day_msk_from_utc_secs(h.timestamp_utc);
                if cabinet_state
                    .as_ref()
                    .is_some_and(|c| c.days.get(&day).is_some_and(|&n| n > 0))
                {
                    cab_day_unsent_candidates.push((uid, p_rec.player_id, h.timestamp_utc, day));
                    continue;
                } else {
                    new_to_send += 1;
                }
            } else {
                new_to_send += 1;
            }
            if collect_uids && chosen.len() < collect_cap {
                chosen.push((uid, p_rec.player_id));
            }
        }
    } else {
        enum AliasHandOutcome {
            SkippedRit,
            SkippedNonMttOrPlo,
            SkippedNoCards,
            SkippedNoDecision,
            Eligible { ts: i64, is_cash: bool },
        }
        for &pid in &hero_pids {
            let seg_parts = db
                .fold_player_hands_lazy_events_parallel(
                    pid,
                    is_cancelled,
                    Vec::new,
                    |acc, h, p, with_events| {
                        if let Some(ref cf) = compiled_qf {
                            if !cf.matches_hand(h, p) {
                                return;
                            }
                            if !cf.decision_stack_filters.is_empty() {
                                let mut stack_ok = true;
                                with_events(&mut |events| {
                                    stack_ok = pd_stats::hand_matches_decision_stacks(h, p, events, cf);
                                });
                                if !stack_ok {
                                    return;
                                }
                            }
                        }
                        let outcome = if (h.flags & (hand_flags::HAS_RIT | hand_flags::HAS_TWO_BOARDS)) != 0 {
                            AliasHandOutcome::SkippedRit
                        } else if let Some(disc) = classify_bulochka_format(h) {
                            if p.hole_len < 2 {
                                AliasHandOutcome::SkippedNoCards
                            } else {
                                let has_hero_dec =
                                    if (p.preflop_flags & VYCHITKA_DEFINITELY_HAD_DECISION_FLAGS) != 0 {
                                        true
                                    } else {
                                        let mut found = false;
                                        with_events(&mut |events| {
                                            found = events.iter().any(|e| {
                                                e.actor_seat == p.seat_idx
                                                    && ActionKind::from_u8(e.action).is_decision()
                                            });
                                        });
                                        found
                                    };
                                if !has_hero_dec {
                                    AliasHandOutcome::SkippedNoDecision
                                } else {
                                    AliasHandOutcome::Eligible {
                                        ts: h.timestamp_utc,
                                        is_cash: disc.is_cash(),
                                    }
                                }
                            }
                        } else {
                            AliasHandOutcome::SkippedNonMttOrPlo
                        };
                        acc.push((h.hand_uid, outcome));
                    },
                )?
                .ok_or_else(|| ApiError::cancelled("vychitka preview cancelled by client"))?;

            for seg_items in seg_parts {
                for (uid, outcome) in seg_items {
                    if !seen_uid.insert(uid) {
                        continue;
                    }
                    total_scanned += 1;
                    match outcome {
                        AliasHandOutcome::SkippedRit => {
                            skipped_rit += 1;
                        }
                        AliasHandOutcome::SkippedNonMttOrPlo => {
                            skipped_non_mtt_or_plo += 1;
                        }
                        AliasHandOutcome::SkippedNoCards => {
                            skipped_no_cards += 1;
                        }
                        AliasHandOutcome::SkippedNoDecision => {
                            skipped_no_decision += 1;
                        }
                        AliasHandOutcome::Eligible { ts, is_cash } => {
                            eligible_mtt_nlh += 1;
                            if is_cash {
                                eligible_cash_hands += 1;
                            } else {
                                eligible_mtt_hands += 1;
                            }
                            if sent_set.contains(&uid) {
                                already_sent += 1;
                                if !req.include_already_sent {
                                    continue;
                                }
                            } else if need_cabinet_day_check {
                                let day = day_msk_from_utc_secs(ts);
                                if cabinet_state
                                    .as_ref()
                                    .is_some_and(|c| c.days.get(&day).is_some_and(|&n| n > 0))
                                {
                                    *unsent_per_day.entry(day.clone()).or_insert(0) += 1;
                                    cab_day_unsent_candidates.push((uid, pid, ts, day));
                                    continue;
                                } else {
                                    new_to_send += 1;
                                }
                            } else {
                                new_to_send += 1;
                            }
                            if collect_uids && chosen.len() < collect_cap {
                                chosen.push((uid, pid));
                            }
                        }
                    }
                }
            }
        }
    }

    if !cab_day_unsent_candidates.is_empty() {
        let cab_ref = cabinet_state.as_ref();
        if !req.hand_uids.is_empty() && cab_ref.is_some_and(|c| !c.school_auto_upload) {
            let mut target_days: HashSet<String> = HashSet::new();
            for (_, _, _, day) in &cab_day_unsent_candidates {
                let day_cab_count = cab_ref
                    .and_then(|c| c.days.get(day).copied())
                    .unwrap_or(0);
                let db_sent_on_day = db_sent_per_day.get(day).copied().unwrap_or(0);
                if day_cab_count > db_sent_on_day {
                    target_days.insert(day.clone());
                }
            }
            if !target_days.is_empty() {
                let mut seen_hdr_uids: HashSet<u64> = HashSet::new();
                for &pid in &hero_pids {
                    db.for_each_player_hand_header(pid, |h, p| {
                        if (h.flags & (hand_flags::HAS_RIT | hand_flags::HAS_TWO_BOARDS)) != 0 {
                            return;
                        }
                        if !is_supported_bulochka_format(h) || p.hole_len < 2 {
                            return;
                        }
                        if sent_set.contains(&h.hand_uid) || !seen_hdr_uids.insert(h.hand_uid) {
                            return;
                        }
                        let d = day_msk_from_utc_secs(h.timestamp_utc);
                        if target_days.contains(&d) {
                            *unsent_per_day.entry(d).or_insert(0) += 1;
                        }
                    });
                }
            }
        }

        for (uid, pid, ts, day) in cab_day_unsent_candidates {
            let db_sent_on_day = db_sent_per_day.get(&day).copied().unwrap_or(0);
            let unsent_local = unsent_per_day.get(&day).copied();
            let in_cabinet = provisional_owner
                && cab_ref.is_some_and(|c| {
                    is_hand_covered_by_cabinet(c, ts, db_sent_total, db_sent_on_day, unsent_local)
                });
            if in_cabinet {
                already_in_cabinet += 1;
                if !req.include_already_sent {
                    if collect_uids && cab_candidate_uids.len() < collect_cap {
                        cab_candidate_uids.push((uid, pid));
                    }
                    continue;
                }
            } else {
                new_to_send += 1;
            }
            if collect_uids && chosen.len() < collect_cap {
                chosen.push((uid, pid));
            }
        }
    }

    let known_cards_pct = if total_scanned > 0 {
        Some(((total_scanned.saturating_sub(skipped_no_cards)) as f64) * 100.0 / (total_scanned as f64))
    } else {
        None
    };
    let is_mining_sample =
        req.hand_uids.is_empty() && total_scanned >= 50 && known_cards_pct.is_some_and(|p| p < 50.0);
    let is_cabinet_owner = provisional_owner && !is_mining_sample;
    let cabinet_covered_until = if is_cabinet_owner {
        cabinet_covered_until_raw
    } else {
        None
    };
    let cabinet_sync_required = has_api_key
        && !cabinet_synced
        && !req.include_already_sent
        && req.hand_uids.is_empty()
        && is_cabinet_owner;

    if !is_cabinet_owner && already_in_cabinet > 0 {
        new_to_send = new_to_send.saturating_add(already_in_cabinet);
        already_in_cabinet = 0;
        if collect_uids && chosen.len() < collect_cap {
            for pair in cab_candidate_uids {
                if chosen.len() >= collect_cap {
                    break;
                }
                if !chosen.iter().any(|x| x.0 == pair.0) {
                    chosen.push(pair);
                }
            }
        }
    }
    if cabinet_sync_required {
        chosen.clear();
    }

    let raw_will = if cabinet_sync_required {
        0
    } else if req.include_already_sent {
        eligible_mtt_nlh
    } else {
        new_to_send
    };
    let will_send = raw_will.min(max_send as u64);
    let chunks_needed = if will_send == 0 {
        0
    } else {
        ((will_send as usize + MAX_UPLOAD_CHUNK_HANDS - 1) / MAX_UPLOAD_CHUNK_HANDS) as u32
    };

    let warning = if cabinet_sync_required {
        Some("Сначала синхронизируйте кабинет bulochka.gg, чтобы скачать уже вычитанные ошибки и не отправить те же раздачи повторно.".to_string())
    } else if eligible_mtt_nlh == 0 && total_scanned > 0 {
        Some("В выбранной выборке нет подходящих NLH-раздач (MTT или без-анте кеш 2–6max) с известными картами и решениями героя (кеш с анте / страддлы / 7–9max / PLO / RIT / волки не разбираются Вычиткой).".to_string())
    } else {
        None
    };

    Ok((
        VychitkaPreviewResponse {
            subject_label,
            hero_player_id: primary_pid,
            hero_player_ids: hero_pids,
            hero_nick,
            total_scanned,
            eligible_mtt_nlh,
            eligible_mtt_hands,
            eligible_cash_hands,
            already_sent,
            already_in_cabinet,
            new_to_send,
            skipped_non_mtt_or_plo,
            skipped_no_cards,
            skipped_rit,
            skipped_no_decision,
            in_progress_hands,
            active_uploads_count,
            cabinet_covered_until,
            cabinet_school_auto_upload,
            cabinet_sync_required,
            cabinet_total_hands,
            cabinet_last_synced_at,
            will_send,
            chunks_needed,
            warning,
            is_cabinet_owner,
            known_cards_pct,
        },
        chosen,
    ))
}

pub async fn preview_vychitka(
    State(state): State<Arc<AppState>>,
    Json(req): Json<VychitkaSelectionRequest>,
) -> ApiResult<Json<VychitkaPreviewResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let client_cancelled = Arc::new(AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<VychitkaPreviewResponse> {
        if client_cancelled.load(Ordering::Relaxed) {
            return Err(ApiError::cancelled("vychitka preview cancelled by client"));
        }
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let is_aborted = || client_cancelled.load(Ordering::Relaxed);
        let (preview, _) = scan_vychitka_candidates(&state_cl, &db, &req, false, &is_aborted)?;
        Ok(preview)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(resp))
}

#[derive(Serialize)]
pub struct StartVychitkaResponse {
    pub uploads: Vec<BulochkaUploadRecord>,
    pub hands_sent_total: u64,
    pub chunks_created: u32,
}

struct ActiveBulochkaUploadGuard {
    state: Arc<AppState>,
    path: std::path::PathBuf,
}

impl Drop for ActiveBulochkaUploadGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.state.active_bulochka_uploads.lock() {
            g.remove(&self.path);
        }
    }
}

async fn execute_vychitka_upload(
    state: &Arc<AppState>,
    db_arc: &Arc<std::sync::RwLock<Database>>,
    db_path: &std::path::Path,
    req: VychitkaSelectionRequest,
) -> ApiResult<(StartVychitkaResponse, Vec<(u64, u64)>, String)> {
    let local = read_local_config(state)?;
    let api_key = local
        .api_key
        .ok_or_else(|| ApiError::bad_request("Сначала подключите API-ключ bulochka.gg в Настройках"))?;

    // (a) Per-DB upload lock preventing double-click double-upload & double quota charge (`409 Conflict`).
    let norm_db = AppState::normalize_db_path(db_path);
    let _upload_guard = {
        let mut g = state
            .active_bulochka_uploads
            .lock()
            .map_err(|_| ApiError::internal("bulochka upload lock poisoned"))?;
        if !g.insert(norm_db.clone()) {
            return Err(ApiError::conflict(
                "Отправка раздач в Вычитку по этой базе уже выполняется — дождитесь завершения.",
            ));
        }
        ActiveBulochkaUploadGuard {
            state: state.clone(),
            path: norm_db,
        }
    };

    let cur_key_last4 = mask_last4(&api_key);
    let cur_player_scope = req
        .coach_player_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let coach_player_q = cur_player_scope
        .as_deref()
        .map(|s| format!("player={}", url_encode_query_param(s)));

    // (b) Lightweight `GET /api/v1/cabinet` refresh BEFORE scanning & chunking so fresh school
    // auto-uploads or web uploads never get double-charged. Preserves `last_synced_at = 0` on
    // un-synced accounts so (c) still requires full initial cabinet sync when `/api/v1/cabinet` exists!
    let cab_url = match &coach_player_q {
        Some(pq) => format!("{}/api/v1/cabinet?{pq}", local.base_url),
        None => format!("{}/api/v1/cabinet", local.base_url),
    };
    if let Ok(cab_resp) = state
        .bulochka_http
        .get(&cab_url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Accept", "application/json")
        .send()
        .await
    {
        let cstatus = cab_resp.status().as_u16();
        if cstatus == 401 || cstatus == 403 {
            return Err(ApiError::bad_request(
                "API-ключ отклонён или отозван на bulochka.gg",
            ));
        }
        if cstatus == 404 {
            // Upstream does not expose `/api/v1/cabinet` (legacy server) — record so uploads proceed cleanly.
            let db_u = db_arc.clone();
            let k4 = cur_key_last4.clone();
            let ps = cur_player_scope.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(db) = db_u.read() {
                    if !db.is_read_only() {
                        let mut st = load_cabinet_state_for_scope(&db, k4.as_deref(), ps.as_deref())
                            .unwrap_or_default();
                        st.supports_cabinet_api = false;
                        if st.last_synced_at == 0 {
                            st.last_synced_at = now_unix_secs();
                        }
                        st.key_last4 = k4;
                        st.player_scope = ps;
                        let _ = save_cabinet_state(&db, &st);
                    }
                }
            })
            .await;
        } else if cstatus == 200 {
            if let Ok(cj) = cab_resp.json::<serde_json::Value>().await {
                let role = cj.get("role").and_then(|x| x.as_str()).unwrap_or("street").to_string();
                let target = cj.get("target").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let label = cj.get("label").and_then(|x| x.as_str()).unwrap_or(&target).to_string();
                let school_auto_upload = cj
                    .get("school_auto_upload")
                    .and_then(|x| x.as_bool())
                    .unwrap_or_else(|| role.eq_ignore_ascii_case("student"));
                let total_hands = cj.get("total_hands").and_then(|x| x.as_u64()).unwrap_or(0);
                let first_day_raw = cj
                    .get("first_day")
                    .and_then(|x| x.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let last_day_raw = cj
                    .get("last_day")
                    .and_then(|x| x.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let last_hand_at_ms = cj
                    .get("last_hand_at")
                    .or_else(|| cj.get("last_hand_at_ms"))
                    .and_then(|x| x.as_i64())
                    .filter(|&v| v > 0);
                let mut days: BTreeMap<String, u64> = BTreeMap::new();
                if let Some(obj) = cj.get("days").and_then(|x| x.as_object()) {
                    for (k, v) in obj {
                        if let Some(n) = v.as_u64() {
                            if n > 0 {
                                days.insert(k.clone(), n);
                            }
                        }
                    }
                }
                let first_day = first_day_raw.or_else(|| days.keys().next().cloned());
                let last_day = last_day_raw.or_else(|| days.keys().next_back().cloned());

                let db_u = db_arc.clone();
                let state_u = state.clone();
                let k4 = cur_key_last4.clone();
                let ps = cur_player_scope.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(db) = db_u.read() {
                        if !db.is_read_only() {
                            // Start from the state the candidate scan reads (global first).
                            let mut st = load_cabinet_state_global(&state_u, ps.as_deref())
                                .filter(|c| cabinet_matches_scope(c, k4.as_deref(), ps.as_deref()))
                                .or_else(|| {
                                    load_cabinet_state_for_scope(&db, k4.as_deref(), ps.as_deref())
                                })
                                .unwrap_or_default();
                            if !st.target.is_empty() && st.target != target {
                                st = BulochkaCabinetState::default();
                            }
                            st.role = role;
                            st.target = target;
                            st.label = label;
                            st.school_auto_upload = school_auto_upload;
                            st.total_hands = total_hands;
                            st.first_day = first_day;
                            st.last_day = last_day;
                            st.last_hand_at_ms = last_hand_at_ms;
                            st.days = days;
                            st.supports_cabinet_api = true;
                            st.key_last4 = k4;
                            st.player_scope = ps;
                            // Intentionally keep `st.last_synced_at` unchanged so un-synced DBs still enforce full sync!
                            // The scan prefers the global state, so refresh it too.
                            let _ = save_cabinet_state_global(&state_u, st.player_scope.as_deref(), &st);
                            let _ = save_cabinet_state(&db, &st);
                        }
                    }
                })
                .await;
            }
        }
    }

    let db_scan = db_arc.clone();
    let state_scan = state.clone();
    let req_cl = req;
    let (preview, prepared_chunks) = tokio::task::spawn_blocking(
        move || -> ApiResult<(VychitkaPreviewResponse, Vec<PreparedUploadChunk>)> {
            let db = db_scan
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            let (preview, chosen) =
                scan_vychitka_candidates(&state_scan, &db, &req_cl, true, &|| false)?;
            if chosen.is_empty() {
                return Err(ApiError::bad_request(
                    preview
                        .warning
                        .unwrap_or_else(|| "Нет новых NLH раздач (MTT или без-анте кеш 2–6max) для отправки".to_string()),
                ));
            }
            let base_name = req_cl
                .upload_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("H2N5 {}", preview.subject_label));
            let target_hands = req_cl.max_hands.unwrap_or(100_000).clamp(1, 200_000);
            let mut valid_formatted: Vec<(VychitkaUploadBucket, u8, u64, (u64, u64, String), String)> =
                Vec::with_capacity(chosen.len().min(target_hands));
            for &(uid, pid) in &chosen {
                if valid_formatted.len() >= target_hands {
                    break;
                }
                if let Ok(Some(stored)) = db.get_hand_by_uid(uid) {
                    if let Some((bucket, room_id, tkey, ps_id, hh)) =
                        format_hand_for_vychitka_upload(&db, &stored, pid)
                    {
                        valid_formatted.push((bucket, room_id, tkey, (uid, pid, ps_id), hh));
                    }
                }
            }
            let out_chunks = build_vychitka_upload_chunks(&base_name, valid_formatted)?;
            Ok((preview, out_chunks))
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    if prepared_chunks.is_empty() {
        return Err(ApiError::bad_request(
            "Не удалось сформировать валидные NLH раздачи (MTT или без-анте кеш 2–6max) для отправки",
        ));
    }

    let hero_pid = preview.hero_player_id.unwrap_or(0);
    let hero_nick = preview.hero_nick.clone().unwrap_or_default();
    let subject_label = preview.subject_label.clone();
    let mut created_uploads = Vec::new();
    let mut total_sent = 0u64;
    let mut sent_pairs_all: Vec<(u64, u64)> = Vec::new();
    let mut remaining_est_budget: Option<u64> = state
        .bulochka_account_cache
        .lock()
        .ok()
        .and_then(|c| {
            c.as_ref()
                .and_then(|a| a.hands_left.map(|l| l.saturating_sub(a.hands_held)))
        });

    let upload_url_endpoint = match &coach_player_q {
        Some(pq) => format!("{}/api/v1/uploads/url?{pq}", local.base_url),
        None => format!("{}/api/v1/uploads/url", local.base_url),
    };

    for (idx, chunk) in prepared_chunks.into_iter().enumerate() {
        let ts_now = now_unix_secs();
        let zip_name = format!("h2n5_vychitka_{ts_now}_{}.zip", idx + 1);
        let txt_name = format!("h2n5_vychitka_{ts_now}_{}.txt", idx + 1);
        let mut use_txt = should_prefer_plain_txt(
            chunk.single_txt_bytes.len(),
            chunk.zip_bytes.len(),
            remaining_est_budget,
        );
        let req_payload = |as_txt: bool| -> serde_json::Value {
            if as_txt {
                serde_json::json!({ "files": [{ "name": &txt_name, "size": chunk.single_txt_bytes.len() }] })
            } else {
                serde_json::json!({ "files": [{ "name": &zip_name, "size": chunk.zip_bytes.len() }] })
            }
        };

        let r_init = state
            .bulochka_http
            .post(&upload_url_endpoint)
            .header("Authorization", format!("Bearer {api_key}"))
            .json(&req_payload(use_txt))
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("bulochka.gg /uploads/url error: {e}")))?;
        let mut s1 = r_init.status().as_u16();
        let mut b1 = String::new();
        let mut ok_resp: Option<reqwest::Response> = if s1 < 400 {
            Some(r_init)
        } else {
            b1 = r_init.text().await.unwrap_or_default();
            None
        };

        // Reactive fallback when upstream pre-check (`estHands` 128 B/hand for zip vs 1205 B/hand
        // for txt) rejects `.zip` while `.txt` estimates strictly fewer hands (only for single `.txt` chunks).
        if !use_txt
            && (s1 == 402 || s1 == 413)
            && !chunk.single_txt_bytes.is_empty()
            && chunk.single_txt_bytes.len() <= MAX_PLAIN_TXT_UPLOAD_BYTES
            && bulochka_est_hands(chunk.single_txt_bytes.len(), false)
                < bulochka_est_hands(chunk.zip_bytes.len(), true)
        {
            if let Ok(r_retry) = state
                .bulochka_http
                .post(&upload_url_endpoint)
                .header("Authorization", format!("Bearer {api_key}"))
                .json(&req_payload(true))
                .send()
                .await
            {
                let sr = r_retry.status().as_u16();
                if sr < 400 {
                    use_txt = true;
                    ok_resp = Some(r_retry);
                    s1 = sr;
                    b1.clear();
                } else {
                    s1 = sr;
                    b1 = r_retry.text().await.unwrap_or_default();
                }
            }
        }

        let Some(r1) = ok_resp else {
            let msg = extract_api_error_message(&b1)
                .unwrap_or_else(|| format!("Ошибка создания загрузки ({s1}): {b1}"));
            let final_msg = if s1 == 402 {
                format_size_estimate_quota_error(&msg, chunk.sent_entries.len()).unwrap_or(msg)
            } else {
                msg
            };
            return Err(ApiError::bad_request(final_msg));
        };
        let j1: serde_json::Value = r1
            .json()
            .await
            .map_err(|e| ApiError::internal(format!("bad /uploads/url json: {e}")))?;
        let remote_id = j1
            .get("id")
            .and_then(|x| x.as_str())
            .ok_or_else(|| ApiError::internal("missing upload id"))?
            .to_string();
        let upload_url = j1
            .get("files")
            .and_then(|f| f.as_array())
            .and_then(|a| a.first())
            .and_then(|f| f.get("upload_url"))
            .and_then(|x| x.as_str())
            .ok_or_else(|| ApiError::internal("missing signed upload_url"))?
            .to_string();

        let (payload_bytes, content_type) = if use_txt {
            (chunk.single_txt_bytes, "text/plain; charset=utf-8")
        } else {
            (chunk.zip_bytes, "application/zip")
        };
        let uploaded_len = payload_bytes.len();
        let sent_entries = chunk.sent_entries;
        let upload_name = chunk.upload_name;

        let r_put = state
            .bulochka_http
            .put(&upload_url)
            .timeout(BULK_UPLOAD_PUT_TIMEOUT)
            .header("Content-Type", content_type)
            .body(payload_bytes)
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("failed PUT upload to storage: {e}")))?;
        if !r_put.status().is_success() {
            return Err(ApiError::internal(format!(
                "Storage PUT returned {}",
                r_put.status()
            )));
        }

        let start_endpoint = match &coach_player_q {
            Some(pq) => format!("{}/api/v1/uploads/{remote_id}/start?{pq}", local.base_url),
            None => format!("{}/api/v1/uploads/{remote_id}/start", local.base_url),
        };
        let r_start = state
            .bulochka_http
            .post(&start_endpoint)
            .header("Authorization", format!("Bearer {api_key}"))
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("failed /uploads/{remote_id}/start: {e}")))?;
        if !r_start.status().is_success() {
            let b = r_start.text().await.unwrap_or_default();
            return Err(ApiError::bad_request(
                extract_api_error_message(&b)
                    .unwrap_or_else(|| format!("Ошибка запуска Вычитки: {b}")),
            ));
        }
        if let Some(ref mut left) = remaining_est_budget {
            let used_est = bulochka_est_hands(uploaded_len, !use_txt) as u64;
            *left = left.saturating_sub(used_est);
        }

        let count_u64 = sent_entries.len() as u64;
        total_sent += count_u64;
        sent_pairs_all.extend(sent_entries.iter().map(|(u, p, _)| (*u, *p)));
        let now = now_unix_secs();
        let rec = BulochkaUploadRecord {
            remote_upload_id: remote_id.clone(),
            name: upload_name,
            subject_label: preview.subject_label.clone(),
            hero_player_id: hero_pid,
            hero_nick: hero_nick.clone(),
            status: "queued".to_string(),
            hands_sent: count_u64,
            hands_parsed: 0,
            mistakes_count: 0,
            charged_hands: 0,
            error_text: String::new(),
            created_at: now,
            updated_at: now,
        };

        let db_w = db_arc.clone();
        let rec_w = rec.clone();
        let rid_w = remote_id.clone();
        let cab_w = state.clone();
        let ps_w = cur_player_scope.clone();
        tokio::task::spawn_blocking(move || -> ApiResult<()> {
            let db = db_w
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            db.upsert_bulochka_upload(&rec_w)?;
            db.record_bulochka_sent_hands_entries(&rid_w, &sent_entries)?;
            if let Some(ref ps) = ps_w {
                if let Ok(cab) = cab_w.bulochka_cabinet.lock() {
                    let _ = cab.set_cloud_sync_value(UPLOAD_SCOPE_STATE_KEY, &rid_w, ps);
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

        // Spawn quiet background tracker for this upload (Weak refs avoid pinning evicted DBs / `.write.lock`)!
        spawn_upload_poller(
            Arc::downgrade(state),
            Arc::downgrade(db_arc),
            local.base_url.clone(),
            api_key.clone(),
            remote_id,
            cur_player_scope.clone(),
        );
        created_uploads.push(rec);
    }

    Ok((
        StartVychitkaResponse {
            chunks_created: created_uploads.len() as u32,
            uploads: created_uploads,
            hands_sent_total: total_sent,
        },
        sent_pairs_all,
        subject_label,
    ))
}

pub async fn start_vychitka_upload(
    State(state): State<Arc<AppState>>,
    Json(req): Json<VychitkaSelectionRequest>,
) -> ApiResult<Json<StartVychitkaResponse>> {
    let (db_path, db_arc) = state.active_db()?;
    let (resp, _, _) = execute_vychitka_upload(&state, &db_arc, &db_path, req).await?;
    Ok(Json(resp))
}

fn spawn_upload_poller(
    state_weak: Weak<AppState>,
    db_weak: Weak<std::sync::RwLock<Database>>,
    base_url: String,
    api_key: String,
    remote_id: String,
    player_scope: Option<String>,
) {
    tokio::spawn(async move {
        for attempt in 0..90 {
            let wait_s = if attempt < 6 {
                10
            } else if attempt < 16 {
                20
            } else {
                30
            };
            tokio::time::sleep(Duration::from_secs(wait_s)).await;
            let (Some(state), Some(db_arc)) = (state_weak.upgrade(), db_weak.upgrade()) else {
                break;
            };
            match sync_single_upload_inner(
                &state,
                &db_arc,
                &base_url,
                &api_key,
                &remote_id,
                player_scope.as_deref(),
            )
            .await
            {
                Ok(rec) if !is_active_upload_status(&rec.status) => break,
                _ => {}
            }
        }
    });
}

pub(crate) async fn sync_single_upload_inner(
    state: &Arc<AppState>,
    db_arc: &Arc<std::sync::RwLock<Database>>,
    base_url: &str,
    api_key: &str,
    remote_id: &str,
    player_scope: Option<&str>,
) -> ApiResult<BulochkaUploadRecord> {
    let url = format!("{base_url}/api/v1/uploads/{remote_id}");
    let r = state
        .bulochka_http
        .get(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .send()
        .await
        .map_err(|e| ApiError::internal(format!("sync upload error: {e}")))?;
    if !r.status().is_success() {
        let code = r.status().as_u16();
        let b = r.text().await.unwrap_or_default();
        return Err(ApiError::bad_request(
            extract_api_error_message(&b).unwrap_or_else(|| format!("HTTP {code}: {b}")),
        ));
    }
    let j: serde_json::Value = r
        .json()
        .await
        .map_err(|e| ApiError::internal(format!("bad upload status json: {e}")))?;

    if let Some(hl) = j.get("hands_left").and_then(|x| x.as_u64()) {
        if let Ok(mut cache) = state.bulochka_account_cache.lock() {
            if let Some(ref mut acc) = *cache {
                acc.hands_left = Some(hl);
            }
        }
    }

    let db_r = db_arc.clone();
    let rid = remote_id.to_string();
    let mut rec = tokio::task::spawn_blocking(move || -> ApiResult<BulochkaUploadRecord> {
        let db = db_r
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        Ok(db.get_bulochka_upload(&rid)?.unwrap_or(BulochkaUploadRecord {
            remote_upload_id: rid,
            name: String::new(),
            subject_label: String::new(),
            hero_player_id: 0,
            hero_nick: String::new(),
            status: "queued".to_string(),
            hands_sent: 0,
            hands_parsed: 0,
            mistakes_count: 0,
            charged_hands: 0,
            error_text: String::new(),
            created_at: now_unix_secs(),
            updated_at: now_unix_secs(),
        }))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    if let Some(s) = j.get("status").and_then(|x| x.as_str()) {
        rec.status = s.to_string();
    }
    if rec.name.is_empty() {
        if let Some(nm) = j.get("name").and_then(|x| x.as_str()) {
            rec.name = nm.to_string();
        }
    }
    if let Some(h) = j.get("hands").and_then(|x| x.as_u64()) {
        rec.hands_parsed = h;
    }
    if let Some(m) = j.get("mistakes").and_then(|x| {
        x.as_u64().or_else(|| {
            x.as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0 && v.fract() == 0.0)
                .map(|v| v as u64)
        })
    }) {
        rec.mistakes_count = m;
    }
    if let Some(ch) = j.get("charged").and_then(|x| x.as_u64()) {
        rec.charged_hands = ch;
    }
    rec.error_text = j
        .get("error")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    rec.updated_at = now_unix_secs();

    // When `done`, pull all mistakes (both `<10%` and `10-20%`, with bins if supported) into local SQLite cache!
    if rec.status == "done" {
        let remote_says_zero_mistakes = j.get("mistakes").is_some_and(|x| {
            x.as_u64() == Some(0) || x.as_f64().is_some_and(|v| v == 0.0)
        });
        let mut offset = 0usize;
        let mut total_fetched = 0usize;
        let mut fetched_items: Vec<ParsedRemoteMistake> = Vec::new();
        loop {
            let m_url = format!(
                "{base_url}/api/v1/uploads/{remote_id}/mistakes?threshold=20&limit=200&offset={offset}&include_bins=1&include_raw=1"
            );
            let mr = match state
                .bulochka_http
                .get(&m_url)
                .header("Authorization", format!("Bearer {api_key}"))
                .send()
                .await
            {
                Ok(r) => r,
                Err(_) if remote_says_zero_mistakes => break,
                Err(e) => return Err(ApiError::internal(format!("mistakes download error: {e}"))),
            };
            if !mr.status().is_success() {
                if remote_says_zero_mistakes {
                    break;
                }
                return Err(ApiError::internal(format!(
                    "mistakes download failed: HTTP {}",
                    mr.status().as_u16()
                )));
            }
            let mj = match mr.json::<serde_json::Value>().await {
                Ok(v) => v,
                Err(_) if remote_says_zero_mistakes => break,
                Err(e) => return Err(ApiError::internal(format!("bad mistakes json: {e}"))),
            };
            let size_lo: Vec<f64> = mj
                .get("size_lo")
                .and_then(|x| serde_json::from_value(x.clone()).ok())
                .unwrap_or_default();
            let size_hi: Vec<f64> = mj
                .get("size_hi")
                .and_then(|x| serde_json::from_value(x.clone()).ok())
                .unwrap_or_default();
            let arr = mj
                .get("mistakes")
                .and_then(|x| x.as_array())
                .cloned()
                .unwrap_or_default();
            let got = arr.len();
            if got == 0 {
                break;
            }
            for item in arr {
                if let Some(parsed) = parse_mistake_item_to_eval(&item, &size_lo, &size_hi) {
                    fetched_items.push(parsed);
                }
            }
            total_fetched += got;
            let has_more_opt = mj.get("has_more").and_then(|x| x.as_bool());
            let next_off = mj
                .get("next_offset")
                .and_then(|x| x.as_u64())
                .map(|n| n as usize)
                .unwrap_or_else(|| offset.saturating_add(got));
            let total_remote = mj.get("total").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            let should_continue = match has_more_opt {
                Some(true) => next_off > offset && next_off < 100_000,
                Some(false) => false,
                None => next_off > offset && total_fetched < total_remote && next_off < 100_000,
            };
            if !should_continue {
                break;
            }
            offset = next_off;
        }

        // Merge decisions belonging to the same `hand_id`, deduplicate & sort strictly chronologically!
        let mut by_hid: HashMap<String, ParsedRemoteMistake> = HashMap::new();
        for item in fetched_items {
            merge_remote_mistake(&mut by_hid, item);
        }
        for item in by_hid.values_mut() {
            normalize_and_sort_eval_decisions(&mut item.payload.decisions);
        }

        let fallback_hero_pid = rec.hero_player_id;
        let db_w = db_arc.clone();
        let rec_w = rec.clone();
        let remote_id_cl = remote_id.to_string();
        let stored_scope = state.bulochka_cabinet.lock().ok().and_then(|cab| {
            cab.get_cloud_sync_value(UPLOAD_SCOPE_STATE_KEY, remote_id)
                .ok()
                .flatten()
        });
        let remote_json_scope = j
            .get("player")
            .or_else(|| j.get("student"))
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let resolved_player_scope = player_scope
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or(stored_scope)
            .or(remote_json_scope);
        let scope_key = cabinet_scope_key(base_url, api_key, resolved_player_scope.as_deref());
        let scope_key_cl = scope_key.clone();
        let state_cab = Arc::clone(state);
        tokio::task::spawn_blocking(move || -> ApiResult<()> {
            let cab_recs = {
                let db = db_w
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                db.upsert_bulochka_upload(&rec_w)?;
                let _ = persist_remote_mistakes_into_db(
                    &db,
                    &by_hid,
                    fallback_hero_pid,
                    &remote_id_cl,
                )?;
                let _ = db.sync_bulochka_study_sets_for_upload(
                    &remote_id_cl,
                    &rec_w.status,
                    rec_w.hands_parsed.max(rec_w.hands_sent),
                    rec_w.charged_hands,
                    &rec_w.error_text,
                );
                let mut cab_recs = Vec::with_capacity(by_hid.len());
                for item in by_hid.values() {
                    if let Ok(crec) = build_cabinet_mistake_record(
                        &scope_key_cl,
                        item,
                        Some(&db),
                        fallback_hero_pid,
                    ) {
                        cab_recs.push(crec);
                    }
                }
                cab_recs
            };
            if let Ok(mut cab) = state_cab.bulochka_cabinet.lock() {
                if !cab_recs.is_empty() {
                    let _ = cab.upsert_cabinet_mistakes(&cab_recs);
                }
                let _ = cab.sync_global_study_sets_for_upload(
                    &remote_id_cl,
                    &rec_w.status,
                    rec_w.hands_parsed.max(rec_w.hands_sent),
                    rec_w.charged_hands,
                    &rec_w.error_text,
                );
            }
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    } else {
        let db_w = db_arc.clone();
        let rec_w = rec.clone();
        let remote_id_cl = remote_id.to_string();
        let state_cab = Arc::clone(state);
        tokio::task::spawn_blocking(move || -> ApiResult<()> {
            {
                let db = db_w
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                db.upsert_bulochka_upload(&rec_w)?;
                if rec_w.status.eq_ignore_ascii_case("error")
                    && rec_w.charged_hands == 0
                    && rec_w.hands_parsed == 0
                {
                    let _ = db.delete_bulochka_sent_hands_for_upload(&remote_id_cl);
                }
                let _ = db.sync_bulochka_study_sets_for_upload(
                    &remote_id_cl,
                    &rec_w.status,
                    rec_w.hands_parsed,
                    rec_w.charged_hands,
                    &rec_w.error_text,
                );
            }
            if let Ok(mut cab) = state_cab.bulochka_cabinet.lock() {
                let _ = cab.sync_global_study_sets_for_upload(
                    &remote_id_cl,
                    &rec_w.status,
                    rec_w.hands_parsed,
                    rec_w.charged_hands,
                    &rec_w.error_text,
                );
            }
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    }

    Ok(rec)
}

fn bulochka_street_order(street: &str) -> u8 {
    match street.trim().to_ascii_lowercase().as_str() {
        "preflop" => 0,
        "flop" => 1,
        "turn" => 2,
        "river" => 3,
        _ => 4,
    }
}

fn bulochka_zone_priority(zone: &str) -> u8 {
    match zone.trim() {
        "<10%" => 0,
        "10-20%" => 1,
        _ => 2,
    }
}

/// Deduplicates hero decisions within a hand (by `hero_dec_index` when present, else by
/// `(street, hero_action, pot_bb)` — keeping the richer mistake entry over a bare `ok` copy)
/// and sorts them strictly chronologically (`preflop open -> preflop vs3Bet -> flop -> turn -> river`).
pub(crate) fn normalize_and_sort_eval_decisions(decisions: &mut Vec<BulochkaDecisionDto>) {
    let mut deduped: Vec<BulochkaDecisionDto> = Vec::with_capacity(decisions.len());
    for d in decisions.drain(..) {
        let existing_idx = deduped.iter().position(|c| {
            if let (Some(a), Some(b)) = (c.hero_dec_index, d.hero_dec_index) {
                a == b
            } else {
                c.street.eq_ignore_ascii_case(&d.street)
                    && c.hero_action.eq_ignore_ascii_case(&d.hero_action)
                    && (c.pot_bb - d.pot_bb).abs() < 0.15
                    && (c.to_call_bb - d.to_call_bb).abs() < 0.15
            }
        });
        if let Some(idx) = existing_idx {
            let cur = &deduped[idx];
            let new_is_better = bulochka_zone_priority(&d.zone) < bulochka_zone_priority(&cur.zone)
                || (bulochka_zone_priority(&d.zone) == bulochka_zone_priority(&cur.zone)
                    && d.topic.is_some()
                    && cur.topic.is_none());
            if new_is_better {
                deduped[idx] = d;
            }
        } else {
            deduped.push(d);
        }
    }
    deduped.sort_by(|a, b| {
        match (a.hero_dec_index, b.hero_dec_index) {
            (Some(ai), Some(bi)) => ai.cmp(&bi),
            _ => bulochka_street_order(&a.street)
                .cmp(&bulochka_street_order(&b.street))
                .then_with(|| a.pot_bb.total_cmp(&b.pot_bb))
                .then_with(|| a.to_call_bb.total_cmp(&b.to_call_bb)),
        }
    });
    *decisions = deduped;
}

#[derive(Clone, Debug)]
struct ParsedRemoteMistake {
    hand_id: String,
    room: Option<String>,
    hero_nick: Option<String>,
    done: bool,
    starred: bool,
    hand_history: Option<String>,
    payload: BulochkaEvalPayload,
}

fn merge_remote_mistake(map: &mut HashMap<String, ParsedRemoteMistake>, item: ParsedRemoteMistake) {
    map.entry(item.hand_id.clone())
        .and_modify(|cur| {
            cur.payload.decisions.extend(item.payload.decisions.iter().cloned());
            if cur.room.is_none() {
                cur.room = item.room.clone();
            }
            if cur.hero_nick.is_none() {
                cur.hero_nick = item.hero_nick.clone();
            }
            if cur.hand_history.is_none() {
                cur.hand_history = item.hand_history.clone();
            }
            if cur.payload.flag_key.is_none() {
                cur.payload.flag_key = item.payload.flag_key.clone();
            }
            if let Some(ref cur_fk) = cur.payload.flag_key {
                if !cur_fk.is_empty() && !cur.payload.flag_keys.iter().any(|k| k == cur_fk) {
                    cur.payload.flag_keys.push(cur_fk.clone());
                }
            }
            for fk in item
                .payload
                .flag_keys
                .iter()
                .chain(item.payload.flag_key.iter())
            {
                if !fk.is_empty() && !cur.payload.flag_keys.iter().any(|k| k == fk) {
                    cur.payload.flag_keys.push(fk.clone());
                }
            }
            if cur.payload.game_format.is_none() {
                cur.payload.game_format = item.payload.game_format.clone();
            }
            if cur.payload.stakes.is_none() {
                cur.payload.stakes = item.payload.stakes.clone();
            }
            if cur.payload.models_order.is_empty() && !item.payload.models_order.is_empty() {
                cur.payload.models_order = item.payload.models_order.clone();
            }
            if cur.payload.month.is_none() {
                cur.payload.month = item.payload.month.clone();
            }
            if cur.payload.remote_room.is_none() {
                cur.payload.remote_room = item.payload.remote_room.clone();
            }
            if cur.payload.tournament_id.is_none() {
                cur.payload.tournament_id = item.payload.tournament_id.clone();
            }
            if cur.payload.tournament_name.is_none() {
                cur.payload.tournament_name = item.payload.tournament_name.clone();
            }
            if cur.payload.tournament_buyin.is_none() {
                cur.payload.tournament_buyin = item.payload.tournament_buyin.clone();
            }
            cur.done |= item.done;
            cur.starred |= item.starred;
        })
        .or_insert(item);
}

fn resolve_hero_pid_in_hand(
    db: &Database,
    hand_uid: u64,
    hero_nick: Option<&str>,
    fallback_hero_pid: u64,
) -> u64 {
    if let Ok(Some((_, players))) = db.get_hand_summary_by_uid(hand_uid) {
        if let Some(nick) = hero_nick.filter(|s| !s.trim().is_empty()) {
            let needle = nick.trim();
            if let Some(p) = players.iter().find(|p| {
                db.player_name_owned(p.player_id)
                    .is_some_and(|(_, n)| n.eq_ignore_ascii_case(needle))
            }) {
                return p.player_id;
            }
        }
        if fallback_hero_pid > 0 && players.iter().any(|p| p.player_id == fallback_hero_pid) {
            return fallback_hero_pid;
        }
        if let Some(p) = select_bulochka_hero_rec(&players, None, None, None, |_| None, true) {
            return p.player_id;
        }
    }
    fallback_hero_pid
}

/// Persists already-matched remote mistakes into `bulochka_hand_evals` and `bulochka_sent_hands`.
/// Returns `(matched_count, unmatched_hand_ids, matched_hero_pairs)`.
fn persist_remote_mistakes_into_db(
    db: &Database,
    by_hid: &HashMap<String, ParsedRemoteMistake>,
    fallback_hero_pid: u64,
    remote_source_id: &str,
) -> ApiResult<(u64, Vec<String>, Vec<(u64, String)>, Vec<(u64, u64)>)> {
    if by_hid.is_empty() {
        return Ok((0, Vec::new(), Vec::new(), Vec::new()));
    }
    let mut all_keys: HashSet<u64> = HashSet::with_capacity(by_hid.len() * 3);
    let mut keys_per_hid: HashMap<&str, Vec<u64>> = HashMap::with_capacity(by_hid.len());
    let mut candidate_nicks: HashSet<String> = HashSet::new();
    candidate_nicks.insert("Hero".to_string());
    for (hid, item) in by_hid {
        let ks = candidate_dedup_keys_for_remote_hand(item.room.as_deref(), hid);
        for &k in &ks {
            all_keys.insert(k);
        }
        keys_per_hid.insert(hid.as_str(), ks);
        if let Some(ref nick) = item.hero_nick {
            let t = nick.trim();
            if !t.is_empty() {
                candidate_nicks.insert(t.to_string());
            }
        }
    }

    // Resolve candidate player IDs (`item.hero_nick` + `fallback_hero_pid` + `"Hero"`) across rooms
    // and run instant CSR lookup FIRST — avoids 36.7 GB linear `hands.bin` scan on 270M+ mining DBs!
    let mut candidate_pids: Vec<u64> = Vec::new();
    if fallback_hero_pid > 0 {
        candidate_pids.push(fallback_hero_pid);
    }
    for nick in &candidate_nicks {
        for r in ALL_ROOMS {
            if let Ok(Some(pid)) = db.resolve_player_id(r, nick) {
                candidate_pids.push(pid);
            }
        }
    }
    candidate_pids.sort_unstable();
    candidate_pids.dedup();

    let mut dedup_hits = if !candidate_pids.is_empty() {
        db.lookup_hand_uids_by_dedup_keys_for_players(&candidate_pids, &all_keys)
    } else {
        HashMap::new()
    };

    // Only fall back to full dedup lookup for remaining unmatched hands on small personal DBs (<= 2M hands).
    if db.fast_live_hand_count() <= 2_000_000 {
        let mut remaining_keys: HashSet<u64> = HashSet::new();
        for ks in keys_per_hid.values() {
            if !ks.iter().any(|k| dedup_hits.contains_key(k)) {
                for &k in ks {
                    remaining_keys.insert(k);
                }
            }
        }
        if !remaining_keys.is_empty() {
            dedup_hits.extend(db.lookup_hand_uids_by_dedup_keys(&remaining_keys)?);
        }
    }

    let mut matched = 0u64;
    let mut unmatched: Vec<String> = Vec::new();
    let mut sent_entries: Vec<(u64, u64, String)> = Vec::new();
    let mut matched_heroes: HashMap<u64, String> = HashMap::new();
    let mut matched_uid_pids: Vec<(u64, u64)> = Vec::new();

    for (hid, item) in by_hid {
        let mut hit: Option<(u64, u64)> = None;
        if let Some(ks) = keys_per_hid.get(hid.as_str()) {
            for &k in ks {
                if let Some(&uid) = dedup_hits.get(&k) {
                    let pid = resolve_hero_pid_in_hand(
                        db,
                        uid,
                        item.hero_nick.as_deref(),
                        fallback_hero_pid,
                    );
                    hit = Some((uid, pid));
                    break;
                }
            }
        }
        if hit.is_none() {
            hit = db.lookup_bulochka_sent_hand_by_room_id(None, hid)?;
        }

        if let Some((uid, actual_hero_pid)) = hit {
            let hero_pid = if actual_hero_pid > 0 {
                actual_hero_pid
            } else {
                fallback_hero_pid
            };
            let mut ev_rec = build_eval_record(uid, hero_pid, &item.payload)?;
            ev_rec.reviewed = item.done;
            ev_rec.starred = item.starred;
            db.upsert_bulochka_hand_eval_with_flags(&ev_rec, remote_source_id == "cabinet")?;
            matched_uid_pids.push((uid, hero_pid));
            sent_entries.push((uid, hero_pid, hid.clone()));
            if hero_pid > 0 {
                let nick = item
                    .hero_nick
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .or_else(|| db.player_name_owned(hero_pid).map(|(_, n)| n.to_string()))
                    .unwrap_or_default();
                let slot = matched_heroes.entry(hero_pid).or_default();
                if slot.is_empty() && !nick.is_empty() {
                    *slot = nick;
                }
            }
            matched += 1;
        } else {
            unmatched.push(hid.clone());
        }
    }

    if !sent_entries.is_empty() {
        let _ = db.record_bulochka_sent_hands_entries(remote_source_id, &sent_entries);
    }

    let mut matched_pairs: Vec<(u64, String)> = matched_heroes.into_iter().collect();
    matched_pairs.sort_by_key(|(pid, _)| *pid);

    Ok((matched, unmatched, matched_pairs, matched_uid_pids))
}

fn clean_bulochka_buyin_str(raw: Option<&str>) -> Option<String> {
    let owned = pd_parsers::tournament_meta::normalize_currency_mojibake(raw?.trim());
    let mut s = owned.trim();
    if s.is_empty() {
        return None;
    }
    let lo = s.to_ascii_lowercase();
    for iso in [
        " usdt", " cpcc", " usd", " eur", " gbp", " cny", " rmb", " jpy", " cad", " brl", " rub",
    ] {
        if lo.ends_with(iso) {
            let prefix = s[..s.len() - iso.len()].trim_end();
            if prefix.contains('$')
                || prefix.contains('€')
                || prefix.contains('£')
                || prefix.contains('¥')
                || prefix.contains('₮')
                || prefix.contains('₽')
            {
                s = prefix;
            }
            break;
        }
    }
    let compact: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty()
        || matches!(
            compact.as_str(),
            "$0+$0" | "$0.00+$0.00" | "0+0" | "€0+€0" | "0€+0€" | "$0+$0+$0" | "$0.00+$0.00+$0.00"
        )
    {
        return None;
    }
    Some(s.to_string())
}

fn refine_mtt_format_from_eval(
    room: Room,
    fmt: GameFormat,
    title: Option<&str>,
    buyin_raw: Option<&str>,
    eval: Option<&BulochkaEvalPayload>,
    id_prefix: &str,
    has_seat_bounty: bool,
) -> GameFormat {
    if fmt != GameFormat::Mtt {
        return fmt;
    }
    let combined = format!("{} {}", title.unwrap_or(""), buyin_raw.unwrap_or(""));
    let bounty_cents = buyin_raw
        .map(pd_parsers::tournament_meta::parse_tournament_buyin)
        .map_or(0, |pb| pb.bounty_pool_cents);
    let canonical = pd_parsers::tournament_meta::detect_tournament_format_canonical(
        room,
        &combined,
        id_prefix,
        has_seat_bounty,
        bounty_cents,
    );
    if canonical != GameFormat::Mtt {
        return canonical;
    }
    if let Some(ev) = eval {
        for d in &ev.decisions {
            if let Some(ref tt) = d.tournament_type {
                let lo = tt.trim().to_ascii_lowercase();
                if lo.contains("rocket dash") {
                    return GameFormat::RocketDash;
                }
                if lo.contains("mystery")
                    || lo.contains("myster¥")
                    || lo.contains("myster￥")
                {
                    return GameFormat::MysteryBounty;
                }
                if lo.contains("battle") && matches!(room, Room::GGPoker | Room::Unknown) {
                    return GameFormat::BattleRoyale;
                }
                if lo.contains("pko")
                    || lo.contains("bounty")
                    || lo.contains("knockout")
                    || lo == "ko"
                {
                    return GameFormat::Pko;
                }
                if lo.contains("sat") {
                    return GameFormat::Satellite;
                }
                if lo.contains("spin") || lo.contains("blast") {
                    return GameFormat::BlastSpin;
                }
                if lo.contains("sng") {
                    return GameFormat::Sng;
                }
            }
            if d.bounty == Some(true) {
                return GameFormat::Pko;
            }
        }
    }
    GameFormat::Mtt
}

fn fmt_compact_buyin(buyin_cents: i32, cur: Currency) -> String {
    let amt = (buyin_cents as f64) / 100.0;
    let sym = if matches!(cur, Currency::Chips) {
        "$"
    } else {
        currency_symbol(cur)
    };
    if amt >= 1000.0 || (amt - amt.round()).abs() < 1e-4 {
        format!("{sym}{amt:.0}")
    } else {
        format!("{sym}{amt:.2}")
    }
}

pub(crate) fn enrich_hand_detail_from_bulochka_payload(
    detail: &mut HandDetailResponse,
    payload_json: &str,
    fallback_room: &str,
    fallback_room_hand_id: &str,
) {
    if detail.room_hand_id.is_none() {
        let fb = fallback_room_hand_id.trim();
        if !fb.is_empty() {
            detail.room_hand_id = Some(fb.to_string());
        }
    }

    let payload_opt = if payload_json.trim().is_empty() {
        None
    } else {
        serde_json::from_str::<BulochkaEvalPayload>(payload_json).ok()
    };

    if let Some(ref payload) = payload_opt {
        let cash_payload = is_payload_cash(payload);
        let raw_gf = infer_payload_game_format(payload);
        if cash_payload {
            detail.tournament_id = None;
            detail.tournament_buyin_raw = None;
            detail.tournament_title = None;
            if let Some(st) = clean_opt_nonempty_str(payload.stakes.as_deref()) {
                let (sb_s, bb_s) = st.split_once('/').unwrap_or((st.as_str(), st.as_str()));
                let parse_cash_val = |tok: &str| -> f64 {
                    let clean: String = tok
                        .chars()
                        .filter(|c| c.is_ascii_digit() || *c == '.')
                        .collect();
                    clean.parse::<f64>().unwrap_or(0.0)
                };
                let sb_v = parse_cash_val(sb_s);
                let bb_v = parse_cash_val(bb_s);
                if detail.sb <= 0.0 && sb_v > 0.0 {
                    detail.sb = sb_v;
                }
                if detail.bb <= 0.0 && bb_v > 0.0 {
                    detail.bb = bb_v;
                }
                if detail.currency == "usd" || detail.currency.is_empty() {
                    let (cur_iso, _) = infer_currency_from_stakes(&st);
                    detail.currency = cur_iso;
                }
            }
            if detail.format.is_empty() || detail.format == "mtt" {
                detail.format = match raw_gf {
                    Some("cash_hu") => "cash_hu",
                    _ => "cash",
                };
            }
        } else {
            if detail.tournament_id.is_none() {
                detail.tournament_id = clean_tournament_id_str(payload.tournament_id.as_deref());
            }
            if detail.tournament_buyin_raw.is_none() {
                detail.tournament_buyin_raw =
                    clean_bulochka_buyin_str(payload.tournament_buyin.as_deref());
            }
            if detail.tournament_title.is_none() {
                detail.tournament_title =
                    pd_parsers::tournament_meta::clean_tournament_display_title(
                        payload.tournament_name.as_deref(),
                        detail.tournament_id.as_deref(),
                        detail.tournament_buyin_raw.as_deref(),
                    );
            }
        }
    }

    let cur_room = detail.room.trim().to_ascii_lowercase();
    if cur_room == "pokerstars" || cur_room == "unknown" || cur_room.is_empty() {
        let candidate = payload_opt
            .as_ref()
            .and_then(|p| p.remote_room.as_deref())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let fb = fallback_room.trim();
                (!fb.is_empty()).then_some(fb)
            });
        if let Some(r) = parse_remote_room(candidate) {
            if !matches!(r, Room::Unknown | Room::PokerStars) {
                detail.room = r.as_str().to_string();
            }
        }
    }

    if detail.format == "mtt" {
        let has_seat_bounty = detail.flags.is_pko || detail.seats.iter().any(|s| s.bounty > 0.0);
        let id_prefix: String = detail
            .room_hand_id
            .as_deref()
            .unwrap_or("")
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .collect();
        let fallback_name = payload_opt.as_ref().and_then(|p| p.tournament_name.as_deref());
        let detail_room = parse_remote_room(Some(&detail.room)).unwrap_or(Room::Unknown);
        let upgraded = refine_mtt_format_from_eval(
            detail_room,
            GameFormat::Mtt,
            detail.tournament_title.as_deref().or(fallback_name),
            detail.tournament_buyin_raw.as_deref(),
            payload_opt.as_ref(),
            &id_prefix,
            has_seat_bounty,
        );
        if upgraded != GameFormat::Mtt {
            detail.format = game_format_str(upgraded);
            if matches!(upgraded, GameFormat::Pko | GameFormat::BattleRoyale) {
                detail.flags.is_pko = true;
            }
        }
    }
}

fn parse_mistake_item_to_eval(
    item: &serde_json::Value,
    size_lo: &[f64],
    size_hi: &[f64],
) -> Option<ParsedRemoteMistake> {
    let hid = item.get("hand_id")?.as_str()?.trim().to_string();
    if hid.is_empty() {
        return None;
    }
    let spot = item.get("spot")?;
    let street = spot.get("street").and_then(|x| x.as_str()).unwrap_or("preflop").to_string();
    let pot_bb = spot.get("pot_bb").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let to_call_bb = spot.get("to_call_bb").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let zone = item.get("zone").and_then(|x| x.as_str()).unwrap_or("<10%").to_string();
    let hero_action = item.get("hero_action").and_then(|x| x.as_str()).unwrap_or("fold").to_string();
    let models_consensus = item
        .get("models_consensus")
        .and_then(|x| x.as_str())
        .unwrap_or("call")
        .to_string();
    let hero_action_prob_avg = item.get("hero_action_prob_avg").and_then(|x| x.as_f64());
    let hero_dec_index = item.get("hero_dec_index").and_then(|x| x.as_u64()).map(|n| n as u32);
    let topic = item.get("topic").and_then(|x| x.as_str()).map(String::from);
    let decision = item.get("decision").and_then(|x| x.as_str()).map(String::from);
    let tournament_type = item.get("tournament_type").and_then(|x| x.as_str()).map(String::from);
    let game_format = normalize_bulochka_game_format(
        item.get("game_format")
            .and_then(|x| x.as_str())
            .or(tournament_type.as_deref()),
    )
    .map(String::from);
    let is_cash_item = matches!(game_format.as_deref(), Some("cash" | "cash_hu"));
    let bounty = if is_cash_item {
        Some(false)
    } else {
        item.get("bounty").and_then(|x| x.as_bool())
    };
    let room = item
        .get("room")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let hero_nick = item
        .get("nick")
        .and_then(|x| x.as_str())
        .or_else(|| item.get("hero").and_then(|h| h.get("nick")).and_then(|x| x.as_str()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let flag_key = item
        .get("flag_key")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let month = item
        .get("month")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| s.len() == 7 && s.as_bytes().get(4) == Some(&b'-'));
    let done = item.get("done").and_then(|x| x.as_bool()).unwrap_or(false);
    let starred = item.get("starred").and_then(|x| x.as_bool()).unwrap_or(false);
    let hand_history = item
        .get("hand_history")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut stakes = clean_opt_nonempty_str(item.get("stakes").and_then(|x| x.as_str()));
    if stakes.is_none() && is_cash_item {
        stakes = hand_history
            .as_deref()
            .and_then(extract_cash_stakes_from_raw);
    }
    let tour_obj = item.get("tournament");
    let tournament_id = if is_cash_item {
        None
    } else {
        clean_tournament_id_str(
            tour_obj
                .and_then(|t| t.get("id"))
                .and_then(|x| x.as_str())
                .or_else(|| item.get("tournament_id").and_then(|x| x.as_str())),
        )
        .or_else(|| {
            tour_obj
                .and_then(|t| t.get("id"))
                .and_then(|x| x.as_u64())
                .filter(|&n| n > 0)
                .map(|n| n.to_string())
        })
    };
    let tournament_name = if is_cash_item {
        None
    } else {
        tour_obj
            .and_then(|t| t.get("name"))
            .or_else(|| item.get("tournament_name"))
            .or_else(|| item.get("tname"))
            .and_then(|x| x.as_str())
            .map(|s| {
                pd_parsers::tournament_meta::normalize_currency_mojibake(s.trim())
                    .trim()
                    .to_string()
            })
            .filter(|s| !s.is_empty())
    };
    let tournament_buyin = if is_cash_item {
        None
    } else {
        clean_bulochka_buyin_str(
            tour_obj
                .and_then(|t| t.get("buyin"))
                .or_else(|| item.get("buyin"))
                .and_then(|x| x.as_str()),
        )
    };

    let agree = item.get("agree").and_then(|x| x.as_bool());
    let allin_eff = item
        .get("allin_eff")
        .or_else(|| item.get("allinEff"))
        .and_then(|x| x.as_bool());
    let model_ver = item
        .get("model_ver")
        .and_then(|x| x.as_u64())
        .map(|n| n as u32)
        .unwrap_or(0);
    let models: Vec<BulochkaModelVoteDto> = item
        .get("models")
        .and_then(|x| serde_json::from_value(x.clone()).ok())
        .unwrap_or_default();

    let mut decisions = vec![BulochkaDecisionDto {
        street,
        pot_bb,
        to_call_bb,
        hero_action,
        models_consensus,
        zone,
        hero_dec_index,
        hero_action_prob_avg,
        topic,
        decision,
        tournament_type,
        bounty,
        agree,
        allin_eff,
        models,
    }];

    if let Some(others) = item.get("other_hero_decisions").and_then(|x| x.as_array()) {
        for od in others {
            let om: Vec<BulochkaModelVoteDto> = od
                .get("models")
                .and_then(|x| serde_json::from_value(x.clone()).ok())
                .unwrap_or_default();
            decisions.push(BulochkaDecisionDto {
                street: od.get("street").and_then(|x| x.as_str()).unwrap_or("preflop").to_string(),
                pot_bb: od.get("pot_bb").and_then(|x| x.as_f64()).unwrap_or(0.0),
                to_call_bb: od.get("to_call_bb").and_then(|x| x.as_f64()).unwrap_or(0.0),
                hero_action: od.get("hero_action").and_then(|x| x.as_str()).unwrap_or("check").to_string(),
                models_consensus: od
                    .get("models_consensus")
                    .and_then(|x| x.as_str())
                    .unwrap_or("check")
                    .to_string(),
                zone: "ok".to_string(),
                hero_dec_index: od.get("hero_dec_index").and_then(|x| x.as_u64()).map(|n| n as u32),
                hero_action_prob_avg: None,
                topic: None,
                decision: None,
                tournament_type: None,
                bounty: None,
                agree: od.get("agree").and_then(|x| x.as_bool()),
                allin_eff: od
                    .get("allin_eff")
                    .or_else(|| od.get("allinEff"))
                    .and_then(|x| x.as_bool()),
                models: om,
            });
        }
    }

    normalize_and_sort_eval_decisions(&mut decisions);
    let mut models_order: Vec<String> = item
        .get("models_order")
        .and_then(|x| serde_json::from_value(x.clone()).ok())
        .unwrap_or_default();
    if models_order.is_empty() {
        if let Some(first_d) = decisions.first() {
            models_order = first_d.models.iter().map(|m| m.model.clone()).collect();
        }
    }
    let flag_keys: Vec<String> = flag_key.iter().cloned().collect();
    let payload_hero = clean_opt_nonempty_str(hero_nick.as_deref());
    Some(ParsedRemoteMistake {
        hand_id: hid.clone(),
        room: room.clone(),
        hero_nick,
        done,
        starred,
        hand_history,
        payload: BulochkaEvalPayload {
            hand_id: hid,
            hero: payload_hero,
            source: "vychitka".to_string(),
            model_ver,
            game_format,
            stakes,
            models_order,
            flag_key,
            flag_keys,
            month,
            size_lo: size_lo.to_vec(),
            size_hi: size_hi.to_vec(),
            remote_room: room,
            tournament_id,
            tournament_name,
            tournament_buyin,
            decisions,
        },
    })
}

#[derive(Serialize)]
pub struct ListVychitkaUploadsResponse {
    pub uploads: Vec<BulochkaUploadRecord>,
}

pub async fn list_vychitka_uploads(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<ListVychitkaUploadsResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let uploads = tokio::task::spawn_blocking(move || -> ApiResult<Vec<BulochkaUploadRecord>> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        Ok(db.list_bulochka_uploads(50)?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(ListVychitkaUploadsResponse { uploads }))
}

pub async fn sync_vychitka_upload(
    State(state): State<Arc<AppState>>,
    AxumPath(remote_id): AxumPath<String>,
) -> ApiResult<Json<BulochkaUploadRecord>> {
    let local = read_local_config(&state)?;
    let api_key = local
        .api_key
        .ok_or_else(|| ApiError::bad_request("API-ключ bulochka.gg не подключён"))?;
    let (_p, db_arc) = state.active_db()?;
    let rec =
        sync_single_upload_inner(&state, &db_arc, &local.base_url, &api_key, &remote_id, None)
            .await?;
    Ok(Json(rec))
}

#[derive(Serialize)]
pub struct BulochkaCabinetStateResponse {
    pub cabinet: Option<BulochkaCabinetState>,
}

pub async fn get_vychitka_cabinet_state(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<BulochkaCabinetStateResponse>> {
    let state_cl = state.clone();
    let cabinet = tokio::task::spawn_blocking(move || -> ApiResult<Option<BulochkaCabinetState>> {
        let cur_key_last4 = read_local_config(&state_cl)
            .ok()
            .and_then(|c| c.api_key.as_deref().and_then(mask_last4));
        let scope_key = cabinet_scope_key_from_state(&state_cl, None).ok().flatten();
        let global_mistakes_count = scope_key
            .as_deref()
            .and_then(|sk| {
                state_cl
                    .bulochka_cabinet
                    .lock()
                    .ok()?
                    .count_cabinet_mistakes(sk)
                    .ok()
            })
            .unwrap_or(0);
        let global_st = load_cabinet_state_global(&state_cl, None).filter(|c| {
            c.key_last4
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none_or(|k| cur_key_last4.as_deref() == Some(k))
        });
        if let Some(mut st) = global_st {
            if st.synced_mistakes_total > 0 && global_mistakes_count == 0 {
                st.synced_mistakes_total = 0;
                st.last_synced_at = 0;
                st.month_versions.clear();
            }
            return Ok(Some(st));
        }
        let Some((_p, db_arc)) = active_db_opt(&state_cl) else {
            return Ok(None);
        };
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let st = load_cabinet_state(&db)
            .filter(|c| {
                c.key_last4
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none_or(|k| cur_key_last4.as_deref() == Some(k))
            })
            .map(|mut st| {
                // Legacy v5.0.40 `.pddb` fallback: global `bulochka_cabinet.sqlite` has not
                // been populated yet, so clear sync counters/markers to trigger auto-sync.
                st.last_synced_at = 0;
                st.synced_mistakes_total = 0;
                st.month_versions.clear();
                st
            });
        Ok(st)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(BulochkaCabinetStateResponse { cabinet }))
}

#[derive(Deserialize, Default)]
pub struct SyncCabinetRequest {
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub player: Option<String>,
    #[serde(default)]
    pub import_missing_hands: Option<bool>,
}

#[derive(Serialize)]
pub struct SyncCabinetResponse {
    pub ok: bool,
    pub supports_cabinet_api: bool,
    pub cabinet: BulochkaCabinetState,
    pub months_synced: u32,
    pub uploads_synced: u32,
    pub mistakes_fetched: u64,
    pub mistakes_matched_local: u64,
    pub hands_imported: u64,
    pub mistakes_unmatched: u64,
    pub evals_synced: u64,
    pub study_sets_pulled: u64,
    pub study_sets_pushed: u64,
}

pub(crate) fn url_encode_query_param(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    for b in raw.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "%{b:02X}");
            }
        }
    }
    out
}

/// Pulls already-analyzed mistakes, reviewed/starred marks, and covered dates from the player's
/// `bulochka.gg` cabinet (school auto-upload `school/<student>` OR personal `users/<uid>` OR coach player)
/// into the global `bulochka_cabinet.sqlite` store AND (when a writable `.pddb` is open) optionally into `.pddb`,
/// matching existing hands via `dedup_key`, optionally importing missing mistake hands into personal/empty DBs,
/// and saving covered days to prevent accidental double-uploads & double charges!
pub async fn sync_vychitka_cabinet(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SyncCabinetRequest>,
) -> ApiResult<Json<SyncCabinetResponse>> {
    let local = read_local_config(&state)?;
    let api_key = local
        .api_key
        .ok_or_else(|| ApiError::bad_request("API-ключ bulochka.gg не подключён"))?;
    let active_db = active_db_opt(&state);

    let cur_key_last4 = mask_last4(&api_key);
    let cur_player_scope = req
        .player
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let scope_key = cabinet_scope_key(&local.base_url, &api_key, cur_player_scope.as_deref());
    let player_q = cur_player_scope
        .as_deref()
        .map(|s| format!("player={}", url_encode_query_param(s)));

    let cab_url = match &player_q {
        Some(pq) => format!("{}/api/v1/cabinet?{pq}", local.base_url),
        None => format!("{}/api/v1/cabinet", local.base_url),
    };

    let cab_resp = state
        .bulochka_http
        .get(&cab_url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| ApiError::internal(format!("bulochka.gg недоступен: {e}")))?;

    let cab_status = cab_resp.status().as_u16();
    if cab_status == 401 || cab_status == 403 {
        return Err(ApiError::bad_request(
            "API-ключ отклонён или отозван на bulochka.gg",
        ));
    }

    // Graceful fallback when `/api/v1/cabinet` is not yet deployed on upstream:
    // sync all `done` uploads from `/api/v1/uploads` + summary counters from `/api/v1/summary`.
    if cab_status == 404 {
        let up_url = match &player_q {
            Some(pq) => format!("{}/api/v1/uploads?{pq}", local.base_url),
            None => format!("{}/api/v1/uploads", local.base_url),
        };
        let mut uploads_synced = 0u32;
        if let Some((_, ref db_arc)) = active_db {
            if let Ok(ur) = state
                .bulochka_http
                .get(&up_url)
                .header("Authorization", format!("Bearer {api_key}"))
                .send()
                .await
            {
                if ur.status().is_success() {
                    if let Ok(uj) = ur.json::<serde_json::Value>().await {
                        if let Some(arr) = uj.get("uploads").and_then(|x| x.as_array()) {
                            for u in arr {
                                let st_s = u.get("status").and_then(|x| x.as_str()).unwrap_or("");
                                let rid = u.get("id").and_then(|x| x.as_str()).unwrap_or("");
                                if st_s == "done" && !rid.is_empty() {
                                    if sync_single_upload_inner(
                                        &state,
                                        db_arc,
                                        &local.base_url,
                                        &api_key,
                                        rid,
                                        cur_player_scope.as_deref(),
                                    )
                                    .await
                                    .is_ok()
                                    {
                                        uploads_synced += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let sum_url = match &player_q {
            Some(pq) => format!("{}/api/v1/summary?{pq}", local.base_url),
            None => format!("{}/api/v1/summary", local.base_url),
        };
        let mut total_hands = 0u64;
        if let Ok(sr) = state
            .bulochka_http
            .get(&sum_url)
            .header("Authorization", format!("Bearer {api_key}"))
            .send()
            .await
        {
            if sr.status().is_success() {
                if let Ok(sj) = sr.json::<serde_json::Value>().await {
                    total_hands = sj.get("hands").and_then(|x| x.as_u64()).unwrap_or(0);
                }
            }
        }
        let mut prev = load_cabinet_state_global(&state, cur_player_scope.as_deref())
            .filter(|c| cabinet_matches_scope(c, cur_key_last4.as_deref(), cur_player_scope.as_deref()))
            .unwrap_or_default();
        if let Some((_, ref db_arc)) = active_db {
            let db_r = db_arc.clone();
            let k4_404 = cur_key_last4.clone();
            let ps_404 = cur_player_scope.clone();
            let has_global = prev.last_synced_at > 0;
            prev = tokio::task::spawn_blocking(move || -> ApiResult<BulochkaCabinetState> {
                let db = db_r
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                if !has_global {
                    if let Some(db_st) =
                        load_cabinet_state_for_scope(&db, k4_404.as_deref(), ps_404.as_deref())
                    {
                        return Ok(db_st);
                    }
                }
                Ok(prev)
            })
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
        }
        prev.total_hands = prev.total_hands.max(total_hands);
        prev.last_synced_at = now_unix_secs();
        prev.supports_cabinet_api = false;
        prev.key_last4 = cur_key_last4.clone();
        prev.player_scope = cur_player_scope.clone();
        save_cabinet_state_global(&state, cur_player_scope.as_deref(), &prev)?;
        if let Some((_, ref db_arc)) = active_db {
            let db_w = db_arc.clone();
            let prev_cl = prev.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(db) = db_w.read() {
                    if !db.is_read_only() {
                        let _ = save_cabinet_state(&db, &prev_cl);
                    }
                }
            })
            .await;
        }
        let _ = sync_cloud_asks_best_effort(&state, &local.base_url, &api_key).await;
        return Ok(Json(SyncCabinetResponse {
            ok: true,
            supports_cabinet_api: false,
            cabinet: prev,
            months_synced: 0,
            uploads_synced,
            mistakes_fetched: 0,
            mistakes_matched_local: 0,
            hands_imported: 0,
            mistakes_unmatched: 0,
            evals_synced: 0,
            study_sets_pulled: 0,
            study_sets_pushed: 0,
        }));
    }

    if cab_status >= 400 {
        let body = cab_resp.text().await.unwrap_or_default();
        return Err(ApiError::bad_request(
            extract_api_error_message(&body)
                .unwrap_or_else(|| format!("Ошибка bulochka.gg /api/v1/cabinet ({cab_status}): {body}")),
        ));
    }

    let cab_json: serde_json::Value = cab_resp
        .json()
        .await
        .map_err(|e| ApiError::internal(format!("некорректный JSON /api/v1/cabinet: {e}")))?;

    let remote_hints = RemoteCloudHints {
        evals_count: cab_json.get("evals_count").and_then(|x| x.as_u64()),
        evals_updated_at_ms: cab_json.get("evals_updated_at").and_then(|x| x.as_i64()),
        study_sets_count: cab_json.get("study_sets_count").and_then(|x| x.as_u64()),
        study_sets_updated_at_ms: cab_json.get("study_sets_updated_at").and_then(|x| x.as_i64()),
    };

    let role = cab_json
        .get("role")
        .and_then(|x| x.as_str())
        .unwrap_or("street")
        .to_string();
    let target = cab_json
        .get("target")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let label = cab_json
        .get("label")
        .and_then(|x| x.as_str())
        .unwrap_or(&target)
        .to_string();
    let school_auto_upload = cab_json
        .get("school_auto_upload")
        .and_then(|x| x.as_bool())
        .unwrap_or_else(|| role.eq_ignore_ascii_case("student"));
    let total_hands = cab_json
        .get("total_hands")
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let first_day = cab_json
        .get("first_day")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let last_day = cab_json
        .get("last_day")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let last_hand_at_ms = cab_json
        .get("last_hand_at")
        .or_else(|| cab_json.get("last_hand_at_ms"))
        .and_then(|x| x.as_i64())
        .filter(|&v| v > 0);

    let mut days: BTreeMap<String, u64> = BTreeMap::new();
    if let Some(obj) = cab_json.get("days").and_then(|x| x.as_object()) {
        for (k, v) in obj {
            if let Some(n) = v.as_u64() {
                if n > 0 {
                    days.insert(k.clone(), n);
                }
            }
        }
    }
    let first_day = first_day.or_else(|| days.keys().next().cloned());
    let last_day = last_day.or_else(|| days.keys().next_back().cloned());

    let global_prev = load_cabinet_state_global(&state, cur_player_scope.as_deref())
        .filter(|c| cabinet_matches_scope(c, cur_key_last4.as_deref(), cur_player_scope.as_deref()));
    let has_global_state = global_prev.is_some();
    let existing_global_mistakes = state
        .bulochka_cabinet
        .lock()
        .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?
        .count_cabinet_mistakes(&scope_key)?;

    let (prev_state, db_total_hands, db_read_only) = if let Some((_, ref db_arc)) = active_db {
        let db_r = db_arc.clone();
        let k4_check = cur_key_last4.clone();
        let ps_check = cur_player_scope.clone();
        tokio::task::spawn_blocking(move || -> ApiResult<(BulochkaCabinetState, u64, bool)> {
            let db = db_r
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            // Isolate cabinet state by API key (`key_last4`) and coach student (`player_scope`):
            // if either changed, treat previous state as empty so covered days never leak across accounts!
            let prev = global_prev
                .or_else(|| load_cabinet_state_for_scope(&db, k4_check.as_deref(), ps_check.as_deref()))
                .unwrap_or_default();
            Ok((
                prev,
                db.segments().iter().map(|s| s.header().n_hands).sum::<u64>(),
                db.is_read_only(),
            ))
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??
    } else {
        (global_prev.unwrap_or_default(), 0u64, true)
    };

    // Decide which months need fetching (incremental version diff unless `force == true`,
    // `target_changed`, or global `bulochka_cabinet.sqlite` still needs initial bootstrap).
    let target_changed = !prev_state.target.is_empty() && prev_state.target != target;
    let any_remote_mistakes = cab_json
        .get("months")
        .and_then(|x| x.as_array())
        .is_some_and(|arr| {
            arr.iter().any(|m| {
                let c10 = m.get("count_10").and_then(|x| x.as_u64()).unwrap_or(0);
                let c20 = m.get("count_20").and_then(|x| x.as_u64()).unwrap_or(0);
                c10 > 0 || c20 > 0
            })
        });
    let need_global_bootstrap =
        !has_global_state || (existing_global_mistakes == 0 && any_remote_mistakes);
    let force_refetch = req.force || target_changed || need_global_bootstrap;
    let mut new_month_versions = if force_refetch {
        HashMap::new()
    } else {
        prev_state.month_versions.clone()
    };

    let has_months_array = cab_json
        .get("months")
        .and_then(|x| x.as_array())
        .is_some();
    let mut remote_active_months: HashSet<String> = HashSet::new();
    let mut emptied_months: HashSet<String> = HashSet::new();
    let mut months_to_fetch: Vec<(String, String)> = Vec::new();
    if let Some(arr) = cab_json.get("months").and_then(|x| x.as_array()) {
        for m in arr {
            let Some(m_str) = m.get("month").and_then(|x| x.as_str()) else {
                continue;
            };
            let c10 = m.get("count_10").and_then(|x| x.as_u64()).unwrap_or(0);
            let c20 = m.get("count_20").and_then(|x| x.as_u64()).unwrap_or(0);
            if c10 == 0 && c20 == 0 {
                emptied_months.insert(m_str.to_string());
                new_month_versions.remove(m_str);
                continue;
            }
            remote_active_months.insert(m_str.to_string());
            let v10 = m.get("version_10").and_then(|x| x.as_str()).unwrap_or("");
            let v20 = m.get("version_20").and_then(|x| x.as_str()).unwrap_or("");
            let ver = format!("{c10}:{v10}|{c20}:{v20}");
            let unchanged = !force_refetch
                && prev_state
                    .month_versions
                    .get(m_str)
                    .is_some_and(|old| old == &ver);
            if !unchanged {
                months_to_fetch.push((m_str.to_string(), ver));
            }
        }
        for old_month in prev_state.month_versions.keys() {
            if !remote_active_months.contains(old_month) {
                emptied_months.insert(old_month.clone());
                new_month_versions.remove(old_month);
            }
        }
    }

    let mut fetched_items: Vec<ParsedRemoteMistake> = Vec::new();
    let mut fetched_month_ids: HashMap<String, HashSet<String>> = HashMap::new();
    let mut months_synced = 0u32;
    let mut any_month_failed = false;

    for (month, ver) in months_to_fetch {
        let mut offset = 0usize;
        let mut month_ok = true;
        let mut month_ids: HashSet<String> = HashSet::new();
        loop {
            let mut url = format!(
                "{}/api/v1/cabinet/mistakes?month={}&threshold=20&include_bins=1&include_raw=1&limit=200&offset={offset}",
                local.base_url,
                url_encode_query_param(&month),
            );
            if let Some(ref pq) = player_q {
                url.push('&');
                url.push_str(pq);
            }
            let Ok(mr) = state
                .bulochka_http
                .get(&url)
                .header("Authorization", format!("Bearer {api_key}"))
                .header("Accept", "application/json")
                .send()
                .await
            else {
                month_ok = false;
                break;
            };
            if !mr.status().is_success() {
                month_ok = false;
                break;
            }
            let Ok(mj) = mr.json::<serde_json::Value>().await else {
                month_ok = false;
                break;
            };
            let size_lo: Vec<f64> = mj
                .get("size_lo")
                .and_then(|x| serde_json::from_value(x.clone()).ok())
                .unwrap_or_default();
            let size_hi: Vec<f64> = mj
                .get("size_hi")
                .and_then(|x| serde_json::from_value(x.clone()).ok())
                .unwrap_or_default();
            let arr = mj
                .get("mistakes")
                .and_then(|x| x.as_array())
                .cloned()
                .unwrap_or_default();
            let got = arr.len();
            if got == 0 {
                break;
            }
            for item in arr {
                if let Some(mut parsed) = parse_mistake_item_to_eval(&item, &size_lo, &size_hi) {
                    if parsed.payload.month.is_none() {
                        parsed.payload.month = Some(month.clone());
                    }
                    month_ids.insert(parsed.hand_id.clone());
                    fetched_items.push(parsed);
                }
            }
            // Server enforces `limit=200` + 3.5 MB Vercel byte cap per page and reports
            // `has_more` + `next_offset`. Never break early on `got < 200`!
            let has_more_opt = mj.get("has_more").and_then(|x| x.as_bool());
            let next_off = mj
                .get("next_offset")
                .and_then(|x| x.as_u64())
                .map(|n| n as usize)
                .unwrap_or_else(|| offset.saturating_add(got));
            let total_remote = mj.get("total").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            let should_continue = match has_more_opt {
                Some(true) => next_off > offset && next_off < 100_000,
                Some(false) => false,
                None => next_off > offset && next_off < total_remote && next_off < 100_000,
            };
            if !should_continue {
                break;
            }
            offset = next_off;
        }
        if month_ok {
            new_month_versions.insert(month.clone(), ver);
            fetched_month_ids.insert(month, month_ids);
            months_synced += 1;
        } else {
            any_month_failed = true;
        }
    }

    let mut by_hid: HashMap<String, ParsedRemoteMistake> = HashMap::new();
    for item in fetched_items {
        merge_remote_mistake(&mut by_hid, item);
    }
    for item in by_hid.values_mut() {
        normalize_and_sort_eval_decisions(&mut item.payload.decisions);
    }
    let mistakes_fetched = by_hid.len() as u64;
    let prune_plan = CabinetPrunePlan {
        emptied_months,
        fetched_month_ids,
        full_keep_ids: (force_refetch && !any_month_failed && has_months_array)
            .then(|| by_hid.keys().cloned().collect()),
    };

    // Step A (ALWAYS runs — zero DB size gate, zero active-DB requirement):
    // Parse raw hands & persist all fetched mistakes + raw histories into global `bulochka_cabinet.sqlite`.
    let state_cab = state.clone();
    let sk_cab = scope_key.clone();
    let by_hid_cab = by_hid.clone();
    let prune_plan_cab = prune_plan.clone();
    let active_db_cab = active_db.as_ref().map(|(_, arc)| arc.clone());
    let (cab_nicks, cab_total_mistakes) = tokio::task::spawn_blocking(
        move || -> ApiResult<(Vec<String>, u64)> {
            if let Some(ref db_arc) = active_db_cab {
                if let Ok(db) = db_arc.read() {
                    return mirror_parsed_mistakes_to_global_cabinet(
                        &state_cab,
                        &sk_cab,
                        &by_hid_cab,
                        Some(&db),
                        0,
                        &prune_plan_cab,
                    );
                }
            }
            mirror_parsed_mistakes_to_global_cabinet(
                &state_cab,
                &sk_cab,
                &by_hid_cab,
                None,
                0,
                &prune_plan_cab,
            )
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    // Step B (when an active writable `.pddb` is open): match & optionally import missing hands into `.pddb`.
    let mut mistakes_matched_local = 0u64;
    let mut hands_imported = 0u64;
    let mut unmatched_hids: Vec<String> = Vec::new();
    let mut pairs_p1: Vec<(u64, String)> = Vec::new();
    let mut pairs_p2: Vec<(u64, String)> = Vec::new();
    let mut matched_uid_pids_p2: Vec<(u64, u64)> = Vec::new();

    if let Some((ref db_path, ref db_arc)) = active_db {
        let db_m1 = db_arc.clone();
        let by_hid_p1 = by_hid.clone();
        let (m1, u1, p1, matched_uid_pids_p1) = tokio::task::spawn_blocking(
            move || -> ApiResult<(u64, Vec<String>, Vec<(u64, String)>, Vec<(u64, u64)>)> {
                let db = db_m1
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                if db.is_read_only() {
                    return Ok((0, Vec::new(), Vec::new(), Vec::new()));
                }
                persist_remote_mistakes_into_db(&db, &by_hid_p1, 0, "cabinet")
            },
        )
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
        mistakes_matched_local = m1;
        unmatched_hids = u1;
        pairs_p1 = p1;

        // Pass 2: Optionally auto-import missing mistake hands from `hand_history` into personal/empty DBs
        // (skipped automatically on giant >1M-hand field mining DBs unless explicitly requested).
        let allow_import =
            !db_read_only && req.import_missing_hands.unwrap_or(db_total_hands < 1_000_000);
        if allow_import && !unmatched_hids.is_empty() {
            let mut raw_to_import: Vec<String> = Vec::new();
            let mut remaining_map: HashMap<String, ParsedRemoteMistake> = HashMap::new();
            for hid in &unmatched_hids {
                if let Some(item) = by_hid.get(hid) {
                    if let Some(ref raw) = item.hand_history {
                        if !raw.trim().is_empty() {
                            raw_to_import.push(raw.clone());
                            remaining_map.insert(hid.clone(), item.clone());
                        }
                    }
                }
            }
            if !raw_to_import.is_empty() {
                let _import_guard = state.try_acquire_import_lock(db_path)?;
                let db_imp = db_arc.clone();
                let state_imp = state.clone();
                let db_path_imp = db_path.clone();
                let (inserted_cnt, matched_after, still_unmatched, p2_heroes, uid_pids2) =
                    tokio::task::spawn_blocking(
                        move || -> ApiResult<(u64, u64, Vec<String>, Vec<(u64, String)>, Vec<(u64, u64)>)> {
                            let (canonical, quarantined) =
                                crate::importer::process_hand_chunk(raw_to_import, true, 2);
                            if canonical.is_empty() && quarantined.is_empty() {
                                let rem: Vec<String> = remaining_map.keys().cloned().collect();
                                return Ok((0, 0, rem, Vec::new(), Vec::new()));
                            }
                            let receipt = {
                                let mut db = db_imp
                                    .write()
                                    .map_err(|_| ApiError::internal("db write lock poisoned"))?;
                                let r = db.ingest_hands(
                                    "bulochka_cabinet_sync",
                                    canonical,
                                    quarantined,
                                )?;
                                state_imp.update_cached_db_meta(
                                    &db_path_imp,
                                    db.fast_live_hand_count(),
                                    Some(db.db_snapshot_sig()),
                                );
                                r
                            };
                            let db = db_imp
                                .read()
                                .map_err(|_| ApiError::internal("db lock poisoned"))?;
                            let (m2, u2, h2, uids2) = persist_remote_mistakes_into_db(
                                &db,
                                &remaining_map,
                                0,
                                "cabinet",
                            )?;
                            Ok((receipt.hands_inserted, m2, u2, h2, uids2))
                        },
                    )
                    .await
                    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
                hands_imported = inserted_cnt;
                mistakes_matched_local += matched_after;
                pairs_p2 = p2_heroes;
                matched_uid_pids_p2 = uid_pids2;
                // Rebuild unmatched list = those without raw_text + those still unmatched after import
                let still_set: HashSet<String> = still_unmatched.into_iter().collect();
                unmatched_hids.retain(|hid| {
                    by_hid
                        .get(hid)
                        .is_none_or(|x| x.hand_history.is_none() || still_set.contains(hid))
                });

                if hands_imported > 0 {
                    let db_str = db_path.display().to_string();
                    state.invalidate_db_caches(&db_str);
                    if let Ok(mut ic) = state.inactive_db_cache.lock() {
                        ic.remove(db_path);
                    }
                }
            }
        }
        let synced_months_prune: Vec<String> = prune_plan
            .fetched_month_ids
            .keys()
            .chain(prune_plan.emptied_months.iter())
            .cloned()
            .collect();
        let full_prune_active_db = force_refetch && !any_month_failed && has_months_array;
        if !synced_months_prune.is_empty() || full_prune_active_db {
            let db_pr = db_arc.clone();
            let keep_pairs: HashSet<(u64, u64)> = matched_uid_pids_p1
                .iter()
                .chain(matched_uid_pids_p2.iter())
                .copied()
                .collect();
            let mut prune_pids: HashSet<u64> = if target_changed {
                HashSet::new()
            } else {
                prev_state.matched_hero_pids.iter().copied().collect()
            };
            for &(pid, _) in pairs_p1.iter().chain(pairs_p2.iter()) {
                if pid > 0 {
                    prune_pids.insert(pid);
                }
            }
            let prune_nicks: Vec<String> = if target_changed {
                pairs_p1
                    .iter()
                    .chain(pairs_p2.iter())
                    .map(|(_, n)| n.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            } else {
                prev_state
                    .matched_hero_nicks
                    .iter()
                    .chain(pairs_p1.iter().map(|(_, n)| n))
                    .chain(pairs_p2.iter().map(|(_, n)| n))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            };
            let _ = tokio::task::spawn_blocking(move || -> ApiResult<()> {
                let db = db_pr
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                if db.is_read_only() {
                    return Ok(());
                }
                for nk in &prune_nicks {
                    for r in ALL_ROOMS {
                        if let Ok(Some(pid)) = db.resolve_player_id(r, nk) {
                            prune_pids.insert(pid);
                        }
                    }
                }
                let pid_vec: Vec<u64> = prune_pids.into_iter().collect();
                if !pid_vec.is_empty() {
                    let _ = db.prune_stale_cabinet_hand_evals(
                        &synced_months_prune,
                        &pid_vec,
                        &keep_pairs,
                        full_prune_active_db,
                    );
                }
                Ok(())
            })
            .await;
        }
    }

    let mut matched_pid_set: HashSet<u64> = if target_changed {
        HashSet::new()
    } else {
        prev_state.matched_hero_pids.iter().copied().collect()
    };
    let mut matched_nick_map: HashMap<String, String> = HashMap::new();
    if !target_changed {
        for n in &prev_state.matched_hero_nicks {
            let t = n.trim();
            if !t.is_empty() {
                matched_nick_map
                    .entry(t.to_ascii_lowercase())
                    .or_insert_with(|| t.to_string());
            }
        }
    }
    for n in cab_nicks {
        let t = n.trim();
        if !t.is_empty() {
            matched_nick_map
                .entry(t.to_ascii_lowercase())
                .or_insert_with(|| t.to_string());
        }
    }
    for (pid, nick) in pairs_p1.into_iter().chain(pairs_p2.into_iter()) {
        if pid > 0 {
            matched_pid_set.insert(pid);
        }
        let t = nick.trim();
        if !t.is_empty() {
            matched_nick_map
                .entry(t.to_ascii_lowercase())
                .or_insert_with(|| t.to_string());
        }
    }
    let mut matched_hero_pids: Vec<u64> = matched_pid_set.into_iter().collect();
    matched_hero_pids.sort_unstable();
    let mut matched_hero_nicks: Vec<String> = matched_nick_map.into_values().collect();
    matched_hero_nicks.sort();

    let mistakes_unmatched = unmatched_hids.len() as u64;
    let new_state = BulochkaCabinetState {
        role,
        target,
        label,
        school_auto_upload,
        total_hands,
        first_day,
        last_day,
        last_hand_at_ms,
        days,
        month_versions: new_month_versions,
        synced_mistakes_total: cab_total_mistakes,
        last_synced_at: if any_month_failed {
            prev_state.last_synced_at
        } else {
            now_unix_secs()
        },
        supports_cabinet_api: true,
        key_last4: cur_key_last4,
        player_scope: cur_player_scope.clone(),
        matched_hero_pids,
        matched_hero_nicks,
    };

    save_cabinet_state_global(&state, cur_player_scope.as_deref(), &new_state)?;
    if let Some((_, ref db_arc)) = active_db {
        let db_save = db_arc.clone();
        let st_save = new_state.clone();
        tokio::task::spawn_blocking(move || -> ApiResult<()> {
            let db = db_save
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            if !db.is_read_only() {
                save_cabinet_state(&db, &st_save)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    }

    let cloud_res = sync_cloud_evals_and_study_sets(
        &state,
        &local.base_url,
        &api_key,
        active_db.as_ref(),
        req.force,
        Some(remote_hints),
    )
    .await
    .unwrap_or_default();

    let _ = sync_cloud_asks_best_effort(&state, &local.base_url, &api_key).await;

    Ok(Json(SyncCabinetResponse {
        ok: !any_month_failed,
        supports_cabinet_api: true,
        cabinet: new_state,
        months_synced,
        uploads_synced: 0,
        mistakes_fetched,
        mistakes_matched_local,
        hands_imported,
        mistakes_unmatched,
        evals_synced: cloud_res.evals_synced,
        study_sets_pulled: cloud_res.study_sets_pulled,
        study_sets_pushed: cloud_res.study_sets_pushed,
    }))
}

#[derive(Deserialize, Default)]
pub struct ListMistakesQuery {
    pub scope: Option<String>,
    pub hero_player_id: Option<u64>,
    pub hero_nick: Option<String>,
    pub alias_id: Option<i64>,
    pub cohort_id: Option<i64>,
    pub player: Option<String>,
    pub zone: Option<String>,
    pub topic: Option<String>,
    pub street: Option<String>,
    #[serde(default)]
    pub only_unreviewed: bool,
    #[serde(default)]
    pub only_starred: bool,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Serialize)]
pub struct VychitkaMistakeCardDto {
    pub hand_uid: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cabinet_hand_id: Option<String>,
    pub hero_player_id: u64,
    pub hero_name: String,
    pub position: String,
    pub hole_cards: Vec<String>,
    pub board_cards: Vec<String>,
    pub net_bb: f64,
    pub timestamp_utc: i64,
    pub worst_zone: String,
    pub primary_topic: String,
    pub primary_street: String,
    pub hero_dec_index: u32,
    pub min_hero_prob: f64,
    pub hero_action: String,
    pub models_consensus: String,
    pub pot_bb: f64,
    pub reviewed: bool,
    pub starred: bool,
    #[serde(default)]
    pub has_ask: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stakes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tournament_label: Option<String>,
    pub eval: BulochkaEvalPayload,
}

#[derive(Serialize)]
pub struct TopicCountDto {
    pub topic: String,
    pub count: u64,
}

#[derive(Serialize)]
pub struct ListMistakesResponse {
    pub total: u64,
    pub unreviewed_total: u64,
    pub items: Vec<VychitkaMistakeCardDto>,
    pub topics: Vec<TopicCountDto>,
}

fn build_topic_counts<'a>(topics: impl Iterator<Item = &'a str>) -> Vec<TopicCountDto> {
    let mut topic_map: BTreeMap<String, u64> = BTreeMap::new();
    for t in topics {
        if !t.is_empty() {
            *topic_map.entry(t.to_string()).or_insert(0) += 1;
        }
    }
    let mut tvec: Vec<TopicCountDto> = topic_map
        .into_iter()
        .map(|(topic, count)| TopicCountDto { topic, count })
        .collect();
    tvec.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.topic.cmp(&b.topic)));
    tvec
}

pub async fn list_vychitka_mistakes(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ListMistakesQuery>,
) -> ApiResult<Json<ListMistakesResponse>> {
    if q.scope
        .as_deref()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("cabinet"))
    {
        let Some(scope_key) = cabinet_scope_key_from_state(&state, q.player.as_deref())? else {
            return Ok(Json(ListMistakesResponse {
                total: 0,
                unreviewed_total: 0,
                items: Vec::new(),
                topics: Vec::new(),
            }));
        };
        let coach_mode = state
            .bulochka_account_cache
            .lock()
            .ok()
            .and_then(|c| c.as_ref().map(|a| a.coach_mode))
            .unwrap_or(false);
        let is_custom_player = q.player.as_deref().is_some_and(|s| !s.trim().is_empty());
        let state_cl = state.clone();
        let resp = tokio::task::spawn_blocking(move || -> ApiResult<ListMistakesResponse> {
            ensure_all_known_db_asks_migrated(&state_cl);
            let store = state_cl
                .bulochka_cabinet
                .lock()
                .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
            let ask_presence = store.load_ask_presence().unwrap_or_default();
            let zone = q.zone.as_deref().unwrap_or("20");
            let eff_limit = q.limit.unwrap_or(5000).clamp(1, 10_000);
            let eff_offset = q.offset.unwrap_or(0);
            let (total, rows) = store.list_cabinet_mistakes(
                &scope_key,
                Some(zone),
                q.topic.as_deref(),
                q.street.as_deref(),
                q.hero_nick.as_deref(),
                q.only_unreviewed,
                q.only_starred,
                eff_limit,
                eff_offset,
            )?;
            let (unreviewed_total, topics) = if q.topic.is_none()
                && q.street.is_none()
                && !q.only_unreviewed
                && !q.only_starred
                && eff_offset == 0
                && (rows.len() as u64) >= total
            {
                let unrev = rows.iter().filter(|(r, _)| !r.reviewed).count() as u64;
                let tvec = build_topic_counts(rows.iter().map(|(r, _)| r.primary_topic.as_str()));
                (unrev, tvec)
            } else {
                let (unrev, all_unrev) = store.list_cabinet_mistakes(
                    &scope_key,
                    Some(zone),
                    None,
                    None,
                    q.hero_nick.as_deref(),
                    true,
                    false,
                    10_000,
                    0,
                )?;
                let tvec =
                    build_topic_counts(all_unrev.iter().map(|(r, _)| r.primary_topic.as_str()));
                (unrev, tvec)
            };

            let mut items = Vec::with_capacity(rows.len());
            for (rec, cab_has_ask) in rows {
                let Ok(mut eval) = serde_json::from_str::<BulochkaEvalPayload>(&rec.payload_json) else {
                    continue;
                };
                normalize_and_sort_eval_decisions(&mut eval.decisions);
                let focus_dec = eval
                    .decisions
                    .iter()
                    .find(|d| d.zone == rec.worst_zone)
                    .or_else(|| eval.decisions.first());
                let raw_hero = rec.hero_nick.trim();
                let hero_name = if raw_hero.is_empty() {
                    "Hero".to_string()
                } else {
                    rec.hero_nick.clone()
                };
                let raw_hn_opt = (!raw_hero.is_empty()).then_some(raw_hero);
                let cab_allow_alias =
                    (!coach_mode && !is_custom_player) || raw_hero.eq_ignore_ascii_case("Hero");
                let rid_trim = rec.room_hand_id.trim().to_string();
                let eval_hid = eval.hand_id.trim().to_string();
                let ask_rid_opt = (!rid_trim.is_empty())
                    .then_some(rid_trim.as_str())
                    .or_else(|| (!eval_hid.is_empty()).then_some(eval_hid.as_str()));
                let ask_dedups = collect_candidate_dedups(
                    rec.dedup_key,
                    Some(rec.room.as_str()),
                    ask_rid_opt,
                );
                let has_ask = cab_has_ask
                    || ask_presence.matches_hand_strict(
                        Some(&rec.remote_hand_id),
                        None,
                        &ask_dedups,
                        ask_rid_opt,
                        raw_hn_opt,
                        cab_allow_alias,
                        &[],
                    );
                let hole_cards = rec
                    .hole_cards
                    .split_whitespace()
                    .map(String::from)
                    .collect();
                let board_cards = rec
                    .board_cards
                    .split_whitespace()
                    .map(String::from)
                    .collect();
                let timestamp_utc = if rec.timestamp_utc > 0 {
                    rec.timestamp_utc
                } else {
                    rec.updated_at
                };
                let head_take = if rec.raw_text.trim_start().starts_with('<') {
                    40
                } else {
                    14
                };
                let head: String = rec
                    .raw_text
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .take(head_take)
                    .collect::<Vec<_>>()
                    .join("\n");
                let payload_gf = infer_payload_game_format(&eval);
                let is_cash = matches!(payload_gf, Some("cash" | "cash_hu"))
                    || (payload_gf.is_none() && raw_text_looks_like_cash(&rec.raw_text));
                let (card_format, card_game_format, card_stakes, tournament_label) = if is_cash {
                    let eff_gf = match payload_gf {
                        Some("cash_hu") => "cash_hu",
                        Some("cash") => "cash",
                        _ => {
                            let seat_cnt = head
                                .lines()
                                .filter(|l| {
                                    let t = l.trim();
                                    t.starts_with("Seat ")
                                        && !t.to_ascii_lowercase().contains("is sitting out")
                                })
                                .count();
                            if seat_cnt == 2 {
                                "cash_hu"
                            } else {
                                "cash"
                            }
                        }
                    };
                    let stakes_opt = clean_opt_nonempty_str(eval.stakes.as_deref())
                        .or_else(|| extract_cash_stakes_from_raw(&head));
                    (
                        Some(eff_gf.to_string()),
                        Some(eff_gf.to_string()),
                        stakes_opt.clone(),
                        stakes_opt,
                    )
                } else {
                    let room_parsed = parse_remote_room(
                        eval.remote_room.as_deref().or(Some(rec.room.as_str())),
                    )
                    .unwrap_or(Room::Unknown);
                    let raw_tid = (!head.is_empty())
                        .then(|| {
                            pd_parsers::tournament_meta::extract_tournament_id_from_raw(
                                room_parsed,
                                &head,
                            )
                        })
                        .flatten();
                    let tid = clean_tournament_id_str(eval.tournament_id.as_deref())
                        .or(raw_tid);
                    let bi_raw = (!head.is_empty())
                        .then(|| {
                            pd_parsers::tournament_meta::extract_tournament_buyin_raw_from_raw(
                                room_parsed,
                                &head,
                            )
                        })
                        .flatten()
                        .or_else(|| clean_bulochka_buyin_str(eval.tournament_buyin.as_deref()));
                    let raw_title = (!head.is_empty())
                        .then(|| {
                            pd_parsers::tournament_meta::extract_tournament_title_from_raw(
                                room_parsed,
                                &head,
                            )
                        })
                        .flatten();
                    let clean_title =
                        pd_parsers::tournament_meta::clean_tournament_display_title(
                            eval.tournament_name.as_deref().or(raw_title.as_deref()),
                            tid.as_deref(),
                            bi_raw.as_deref(),
                        );
                    let has_seat_bounty = head
                        .lines()
                        .any(pd_parsers::tournament_meta::seat_line_has_bounty);
                    let id_prefix: String = rec
                        .room_hand_id
                        .chars()
                        .take_while(|c| c.is_ascii_alphabetic())
                        .collect();
                    let fmt = refine_mtt_format_from_eval(
                        room_parsed,
                        GameFormat::Mtt,
                        clean_title
                            .as_deref()
                            .or(raw_title.as_deref())
                            .or(eval.tournament_name.as_deref()),
                        bi_raw.as_deref(),
                        Some(&eval),
                        &id_prefix,
                        has_seat_bounty,
                    );
                    let gf_str = if fmt == GameFormat::BlastSpin {
                        "spin"
                    } else {
                        "mtt"
                    };
                    (
                        Some(game_format_str(fmt).to_string()),
                        Some(gf_str.to_string()),
                        None,
                        clean_title.or(bi_raw),
                    )
                };
                items.push(VychitkaMistakeCardDto {
                    hand_uid: 0,
                    cabinet_hand_id: Some(rec.remote_hand_id),
                    hero_player_id: 0,
                    hero_name,
                    position: rec.position,
                    hole_cards,
                    board_cards,
                    net_bb: rec.net_bb,
                    timestamp_utc,
                    worst_zone: rec.worst_zone,
                    primary_topic: rec.primary_topic,
                    primary_street: rec.primary_street,
                    hero_dec_index: rec.hero_dec_index,
                    min_hero_prob: rec.min_hero_prob,
                    hero_action: focus_dec
                        .map(|d| d.hero_action.clone())
                        .unwrap_or_default(),
                    models_consensus: focus_dec
                        .map(|d| d.models_consensus.clone())
                        .unwrap_or_default(),
                    pot_bb: focus_dec.map(|d| d.pot_bb).unwrap_or(0.0),
                    reviewed: rec.reviewed,
                    starred: rec.starred,
                    has_ask,
                    format: card_format,
                    game_format: card_game_format,
                    stakes: card_stakes,
                    tournament_label,
                    eval,
                });
            }
            items.sort_by(|a, b| {
                b.timestamp_utc
                    .cmp(&a.timestamp_utc)
                    .then_with(|| a.min_hero_prob.total_cmp(&b.min_hero_prob))
                    .then_with(|| b.cabinet_hand_id.cmp(&a.cabinet_hand_id))
            });
            Ok(ListMistakesResponse {
                total,
                unreviewed_total,
                items,
                topics,
            })
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
        return Ok(Json(resp));
    }

    let (db_path_local, db_arc) = state.active_db()?;
    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<ListMistakesResponse> {
        ensure_all_known_db_asks_migrated(&state_cl);
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let local_db_key = normalize_study_db_path_key(&db_path_local);
        let local_ask_uids: HashSet<(u64, u64)> = db
            .list_all_bulochka_hand_asks(10_000)
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.status != "error")
            .map(|a| (a.hand_uid, a.hero_player_id))
            .collect();
        let ask_presence = state_cl
            .bulochka_cabinet
            .lock()
            .ok()
            .and_then(|s| s.load_ask_presence().ok())
            .unwrap_or_default();
        let hero_pids_filter: Option<Vec<u64>> = if let Some(aid) = q.alias_id {
            let (pids, _, _) = resolve_hero_pids(&state_cl, &db, &SubjectSpec::Alias { alias_id: aid })?;
            Some(pids)
        } else if let Some(cid) = q.cohort_id {
            let (pids, _, _) = resolve_hero_pids(&state_cl, &db, &SubjectSpec::Cohort { cohort_id: cid })?;
            Some(pids)
        } else {
            q.hero_player_id.map(|pid| vec![pid])
        };
        let zone = q.zone.as_deref().unwrap_or("20");
        let eff_limit = q.limit.unwrap_or(5000).clamp(1, 10_000);
        let eff_offset = q.offset.unwrap_or(0);
        let (total, rows) = db.list_bulochka_hand_evals_for_players(
            hero_pids_filter.as_deref(),
            Some(zone),
            q.topic.as_deref(),
            q.street.as_deref(),
            q.only_unreviewed,
            q.only_starred,
            eff_limit,
            eff_offset,
        )?;
        let (unreviewed_total, topics) = if q.topic.is_none()
            && q.street.is_none()
            && !q.only_unreviewed
            && !q.only_starred
            && eff_offset == 0
            && (rows.len() as u64) >= total
        {
            let unrev = rows.iter().filter(|r| !r.reviewed).count() as u64;
            let tvec = build_topic_counts(rows.iter().map(|r| r.primary_topic.as_str()));
            (unrev, tvec)
        } else {
            let (unrev, all_for_topics) = db.list_bulochka_hand_evals_for_players(
                hero_pids_filter.as_deref(),
                Some(zone),
                None,
                None,
                true,
                false,
                10_000,
                0,
            )?;
            let tvec =
                build_topic_counts(all_for_topics.iter().map(|r| r.primary_topic.as_str()));
            (unrev, tvec)
        };

        let mut items = Vec::with_capacity(rows.len());
        for rec in rows {
            let Ok(mut eval) = serde_json::from_str::<BulochkaEvalPayload>(&rec.payload_json) else {
                continue;
            };
            normalize_and_sort_eval_decisions(&mut eval.decisions);
            // Zero-raw-text / zero-events summary lookup -> >50x faster than `get_hand_by_uid`!
            let summary_opt = db.get_hand_summary_by_uid(rec.hand_uid).ok().flatten();
            let (hero_name, position, hole_cards, board_cards, net_bb, timestamp_utc) =
                if let Some((ref h, ref players)) = summary_opt {
                    let bb_f = (h.bb_units.max(1)) as f64;
                    let p_rec = select_bulochka_hero_rec(
                        players,
                        (rec.hero_player_id > 0).then_some(rec.hero_player_id),
                        None,
                        None,
                        |_| None,
                        false,
                    );
                    let hn = p_rec
                        .and_then(|p| db.player_name_owned(p.player_id).map(|(_, n)| n.to_string()))
                        .unwrap_or_else(|| "Hero".to_string());
                    let pos = p_rec
                        .map(|p| Position::from_u8(canonical_table_position(h, p)).as_str().to_string())
                        .unwrap_or_default();
                    let hc: Vec<String> = p_rec
                        .map(|p| {
                            p.hole_cards
                                .iter()
                                .take(p.hole_len as usize)
                                .filter_map(|&b| {
                                    let c = Card(b);
                                    c.is_valid().then(|| c.to_string())
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let bc: Vec<String> = h
                        .boards
                        .iter()
                        .take(h.board_lens[0] as usize)
                        .filter_map(|&b| {
                            let c = Card(b);
                            c.is_valid().then(|| c.to_string())
                        })
                        .collect();
                    let nb = p_rec.map_or(0.0, |p| (p.net_units as f64) / bb_f);
                    (hn, pos, hc, bc, nb, h.timestamp_utc)
                } else {
                    ("Hero".to_string(), String::new(), Vec::new(), Vec::new(), 0.0, rec.updated_at)
                };

            let payload_gf = infer_payload_game_format(&eval);
            let (card_format, card_game_format, card_stakes, tournament_label) =
                if let Some((ref h, _)) = summary_opt {
                    let raw_fmt = GameFormat::from_u8(h.format);
                    if matches!(raw_fmt, GameFormat::Cash | GameFormat::SnapZoom) {
                        let disc_opt = classify_bulochka_format(h);
                        let eff_gf = if disc_opt == Some(BulochkaDiscipline::CashHu)
                            || payload_gf == Some("cash_hu")
                        {
                            "cash_hu"
                        } else {
                            "cash"
                        };
                        let fmt_str = if eff_gf == "cash_hu" {
                            "cash_hu"
                        } else {
                            game_format_str(raw_fmt)
                        };
                        let stakes_str = clean_opt_nonempty_str(eval.stakes.as_deref())
                            .unwrap_or_else(|| format_hand_stakes_str(h));
                        (
                            Some(fmt_str.to_string()),
                            Some(eff_gf.to_string()),
                            Some(stakes_str.clone()),
                            Some(stakes_str),
                        )
                    } else {
                        let bi_raw = clean_bulochka_buyin_str(eval.tournament_buyin.as_deref());
                        let fmt = refine_mtt_format_from_eval(
                            Room::from_u8(h.room_id),
                            raw_fmt,
                            eval.tournament_name.as_deref(),
                            bi_raw.as_deref(),
                            Some(&eval),
                            "",
                            (h.flags & hand_flags::HAS_PKO) != 0 || h.bounty_pool_cents > 0,
                        );
                        let tid_clean = clean_tournament_id_str(eval.tournament_id.as_deref());
                        let clean_title =
                            pd_parsers::tournament_meta::clean_tournament_display_title(
                                eval.tournament_name.as_deref(),
                                tid_clean.as_deref(),
                                bi_raw.as_deref(),
                            );
                        let label = clean_title.or(bi_raw).or_else(|| {
                            (fmt.is_tournament() && h.buyin_is_known() && h.buyin_cents > 0).then(
                                || fmt_compact_buyin(h.buyin_cents, Currency::from_u8(h.buyin_currency)),
                            )
                        });
                        let gf_str = if fmt == GameFormat::BlastSpin {
                            "spin"
                        } else {
                            "mtt"
                        };
                        (
                            Some(game_format_str(fmt).to_string()),
                            Some(gf_str.to_string()),
                            None,
                            label,
                        )
                    }
                } else if matches!(payload_gf, Some("cash" | "cash_hu")) {
                    let eff_gf = payload_gf.unwrap_or("cash");
                    let stakes_opt = clean_opt_nonempty_str(eval.stakes.as_deref());
                    (
                        Some(eff_gf.to_string()),
                        Some(eff_gf.to_string()),
                        stakes_opt.clone(),
                        stakes_opt,
                    )
                } else {
                    let bi_raw = clean_bulochka_buyin_str(eval.tournament_buyin.as_deref());
                    let tid_clean = clean_tournament_id_str(eval.tournament_id.as_deref());
                    let clean_title =
                        pd_parsers::tournament_meta::clean_tournament_display_title(
                            eval.tournament_name.as_deref(),
                            tid_clean.as_deref(),
                            bi_raw.as_deref(),
                        );
                    (
                        payload_gf.map(String::from),
                        payload_gf.map(String::from),
                        None,
                        clean_title.or(bi_raw),
                    )
                };

            let focus_dec = eval
                .decisions
                .iter()
                .find(|d| d.zone == rec.worst_zone)
                .or_else(|| eval.decisions.first());
            let eval_hid = eval.hand_id.trim().to_string();
            let summary_dedup = summary_opt.as_ref().map_or(0, |(h, _)| h.dedup_key);
            let summary_room = summary_opt
                .as_ref()
                .map(|(h, _)| Room::from_u8(h.room_id).as_str());
            let ask_dedups = collect_candidate_dedups(
                summary_dedup,
                summary_room,
                (!eval_hid.is_empty()).then_some(eval_hid.as_str()),
            );
            let ask_ek = compute_global_eval_key(
                summary_dedup,
                &eval_hid,
                &hero_name,
                &local_db_key,
                rec.hand_uid,
                rec.hero_player_id,
            );
            let (allow_alias, other_nicks): (bool, Vec<String>) =
                if let Some((_, ref players)) = summary_opt {
                    let target_pid = players
                        .iter()
                        .find(|p| rec.hero_player_id > 0 && p.player_id == rec.hero_player_id)
                        .or_else(|| {
                            players.iter().find(|p| {
                                (p.preflop_flags & pf_flags::IS_HERO) != 0 && p.hole_len >= 2
                            })
                        })
                        .map_or(rec.hero_player_id, |p| p.player_id);
                    let allow = players.iter().any(|p| {
                        p.player_id == target_pid && (p.preflop_flags & pf_flags::IS_HERO) != 0
                    }) || hero_name.trim().eq_ignore_ascii_case("Hero");
                    let others = collect_other_seat_nicks(
                        players,
                        target_pid,
                        (!hero_name.trim().is_empty()).then_some(hero_name.as_str()),
                        |pid| db.player_name_owned(pid).map(|(_, n)| n.to_string()),
                    );
                    (allow, others)
                } else {
                    (hero_name.trim().eq_ignore_ascii_case("Hero"), Vec::new())
                };
            let has_ask = (rec.hero_player_id > 0
                && local_ask_uids.contains(&(rec.hand_uid, rec.hero_player_id)))
                || (allow_alias && local_ask_uids.contains(&(rec.hand_uid, 0)))
                || ask_presence.matches_hand_strict(
                    None,
                    Some(&ask_ek),
                    &ask_dedups,
                    (!eval_hid.is_empty()).then_some(eval_hid.as_str()),
                    (!hero_name.trim().is_empty()).then_some(hero_name.as_str()),
                    allow_alias,
                    &other_nicks,
                );
            items.push(VychitkaMistakeCardDto {
                hand_uid: rec.hand_uid,
                cabinet_hand_id: None,
                hero_player_id: rec.hero_player_id,
                hero_name,
                position,
                hole_cards,
                board_cards,
                net_bb,
                timestamp_utc,
                worst_zone: rec.worst_zone,
                primary_topic: rec.primary_topic,
                primary_street: rec.primary_street,
                hero_dec_index: rec.hero_dec_index,
                min_hero_prob: rec.min_hero_prob,
                hero_action: focus_dec
                    .map(|d| d.hero_action.clone())
                    .unwrap_or_default(),
                models_consensus: focus_dec
                    .map(|d| d.models_consensus.clone())
                    .unwrap_or_default(),
                pot_bb: focus_dec.map(|d| d.pot_bb).unwrap_or(0.0),
                reviewed: rec.reviewed,
                starred: rec.starred,
                has_ask,
                format: card_format,
                game_format: card_game_format,
                stakes: card_stakes,
                tournament_label,
                eval,
            });
        }
        // Default chronological sort: newest hands first (matching Vychitka web app!).
        items.sort_by(|a, b| {
            b.timestamp_utc
                .cmp(&a.timestamp_utc)
                .then_with(|| a.min_hero_prob.total_cmp(&b.min_hero_prob))
                .then_with(|| b.hand_uid.cmp(&a.hand_uid))
        });

        Ok(ListMistakesResponse {
            total,
            unreviewed_total,
            items,
            topics,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Deserialize)]
pub struct MarkMistakeRequest {
    #[serde(default)]
    pub hand_uid: u64,
    #[serde(default)]
    pub cabinet_hand_id: Option<String>,
    #[serde(default)]
    pub study_eval_key: Option<String>,
    #[serde(default)]
    pub hero_player_id: Option<u64>,
    #[serde(default)]
    pub reviewed: Option<bool>,
    #[serde(default)]
    pub starred: Option<bool>,
    #[serde(default)]
    pub player: Option<String>,
}

#[derive(Serialize)]
pub struct MarkMistakeResponse {
    pub updated: bool,
}

fn collect_flag_keys_and_month(
    eval_payload: Option<&BulochkaEvalPayload>,
    ts_utc: Option<i64>,
) -> (Vec<String>, Option<String>) {
    let mut flag_keys: Vec<String> = Vec::new();
    if let Some(p) = eval_payload {
        for fk in &p.flag_keys {
            let t = fk.trim();
            if !t.is_empty() && !flag_keys.iter().any(|x| x == t) {
                flag_keys.push(t.to_string());
            }
        }
        if let Some(ref fk) = p.flag_key {
            let t = fk.trim();
            if !t.is_empty() && !flag_keys.iter().any(|x| x == t) {
                flag_keys.push(t.to_string());
            }
        }
    }
    let mut month = eval_payload
        .and_then(|p| p.month.clone())
        .filter(|s| s.len() == 7 && s.as_bytes().get(4) == Some(&b'-'));
    if month.is_none() {
        if let Some(ts) = ts_utc.filter(|&v| v > 0) {
            let m = month_msk_from_utc_secs(ts);
            if m.len() == 7 {
                month = Some(m);
            }
        }
    }
    (flag_keys, month)
}

pub async fn mark_vychitka_mistake(
    State(state): State<Arc<AppState>>,
    Json(req): Json<MarkMistakeRequest>,
) -> ApiResult<Json<MarkMistakeResponse>> {
    let reviewed = req.reviewed;
    let starred = req.starred;
    let cab_hid_opt = req
        .cabinet_hand_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let study_eval_key_opt = req
        .study_eval_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let player_req = req
        .player
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let (updated, flag_keys, month_opt, player_scope_opt, pay_key_opt) = if let Some(cab_hid) = cab_hid_opt {
        let scope_key = cabinet_scope_key_from_state(&state, player_req.as_deref())?
            .ok_or_else(|| ApiError::bad_request("API-ключ bulochka.gg не подключён"))?;
        let active_db = active_db_opt(&state);
        let state_cl = state.clone();
        let req_player_cl = player_req.clone();
        tokio::task::spawn_blocking(
            move || -> ApiResult<(bool, Vec<String>, Option<String>, Option<String>, Option<String>)> {
                let (updated, rec_opt, cab_player_scope, pay_key_opt) = {
                    let store = state_cl
                        .bulochka_cabinet
                        .lock()
                        .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
                    let updated =
                        store.mark_cabinet_mistake(&scope_key, &cab_hid, reviewed, starred)?;
                    let rec_opt = store.get_cabinet_mistake(&scope_key, &cab_hid)?;
                    let mut pay_key_opt = None;
                    if updated {
                        if let Some(ref rec) = rec_opt {
                            let hn = (!rec.hero_nick.trim().is_empty())
                                .then_some(rec.hero_nick.as_str());
                            if rec.dedup_key != 0 {
                                let _ = store.mark_global_hand_eval_by_dedup(
                                    rec.dedup_key,
                                    hn,
                                    reviewed,
                                    starred,
                                );
                                if let Ok(Some(gev)) =
                                    store.find_global_hand_eval_by_dedup(rec.dedup_key, hn, true)
                                {
                                    pay_key_opt =
                                        store.get_global_eval_pay_key(&gev.eval_key).ok().flatten();
                                }
                            } else if !rec.room_hand_id.trim().is_empty() {
                                if let Ok(Some(gev)) = store.find_global_eval_by_room_hand_and_hero(
                                    &rec.room_hand_id,
                                    &rec.hero_nick,
                                ) {
                                    pay_key_opt =
                                        store.get_global_eval_pay_key(&gev.eval_key).ok().flatten();
                                }
                            }
                        }
                    }
                    let pscope = store
                        .get_cabinet_state_json(&scope_key)?
                        .and_then(|s| serde_json::from_str::<BulochkaCabinetState>(&s).ok())
                        .and_then(|c| c.player_scope)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    (updated, rec_opt, pscope, pay_key_opt)
                };
                if updated {
                    if let Some((rec, (_, db_arc))) = rec_opt.as_ref().zip(active_db.as_ref()) {
                        if let Ok(db) = db_arc.read() {
                            if !db.is_read_only() {
                                let mut uid_hit: Option<(u64, u64)> = None;
                                let cab_hn = (!rec.hero_nick.trim().is_empty())
                                    .then_some(rec.hero_nick.as_str());
                                if rec.dedup_key != 0 && db.fast_live_hand_count() <= 2_000_000 {
                                    let ks = HashSet::from([rec.dedup_key]);
                                    if let Ok(hits) = db.lookup_hand_uids_by_dedup_keys(&ks) {
                                        if let Some(&u) = hits.get(&rec.dedup_key) {
                                            let pid = resolve_hero_pid_in_hand(&db, u, cab_hn, 0);
                                            if pid > 0 {
                                                uid_hit = Some((u, pid));
                                            }
                                        }
                                    }
                                }
                                if uid_hit.is_none() && !rec.room_hand_id.is_empty() {
                                    if let Ok(Some((u, pid))) =
                                        db.lookup_bulochka_sent_hand_by_room_id(None, &rec.room_hand_id)
                                    {
                                        let resolved = if pid > 0 {
                                            pid
                                        } else {
                                            resolve_hero_pid_in_hand(&db, u, cab_hn, 0)
                                        };
                                        if resolved > 0 {
                                            uid_hit = Some((u, resolved));
                                        }
                                    }
                                }
                                if uid_hit.is_none() {
                                    if let Ok(Some((u, pid))) =
                                        db.lookup_bulochka_sent_hand_by_room_id(None, &cab_hid)
                                    {
                                        let resolved = if pid > 0 {
                                            pid
                                        } else {
                                            resolve_hero_pid_in_hand(&db, u, cab_hn, 0)
                                        };
                                        if resolved > 0 {
                                            uid_hit = Some((u, resolved));
                                        }
                                    }
                                }
                                if let Some((uid, pid)) = uid_hit {
                                    let _ = db.mark_bulochka_hand_eval(uid, Some(pid), reviewed, starred);
                                }
                            }
                        }
                    }
                }
                let eval_payload = rec_opt
                    .as_ref()
                    .and_then(|m| serde_json::from_str::<BulochkaEvalPayload>(&m.payload_json).ok());
                let (flag_keys, month) = collect_flag_keys_and_month(
                    eval_payload.as_ref(),
                    rec_opt.as_ref().map(|r| r.timestamp_utc),
                );
                let player_scope = req_player_cl.or(cab_player_scope);
                Ok((updated, flag_keys, month, player_scope, pay_key_opt))
            },
        )
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??
    } else if let Some(eval_key) = study_eval_key_opt {
        let scope_key_opt = cabinet_scope_key_from_state(&state, player_req.as_deref())
            .ok()
            .flatten();
        let active_db = active_db_opt(&state);
        let state_cl = state.clone();
        let req_player_cl = player_req.clone();
        tokio::task::spawn_blocking(
            move || -> ApiResult<(bool, Vec<String>, Option<String>, Option<String>, Option<String>)> {
                let (mut updated, rec_opt, cab_player_scope, pay_key_opt) = {
                    let store = state_cl
                        .bulochka_cabinet
                        .lock()
                        .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
                    let upd = store.mark_global_hand_eval(&eval_key, reviewed, starred)?;
                    let rec_opt = store.get_global_hand_eval(&eval_key)?;
                    let mut pay_key_opt = store.get_global_eval_pay_key(&eval_key).ok().flatten();
                    let hand_row_opt = if rec_opt.is_none() {
                        store.get_global_study_set_hand_by_eval_key(&eval_key)?
                    } else {
                        None
                    };
                    let (dk, rid, hn) = if let Some(ref r) = rec_opt {
                        (r.dedup_key, r.room_hand_id.clone(), r.hero_nick.clone())
                    } else if let Some(ref h) = hand_row_opt {
                        (h.dedup_key, h.room_hand_id.clone(), h.hero_nick.clone())
                    } else {
                        (0, String::new(), String::new())
                    };
                    if pay_key_opt.is_none() && dk != 0 {
                        let hn_opt = (!hn.trim().is_empty()).then_some(hn.as_str());
                        if let Ok(Some(gev)) = store.find_global_hand_eval_by_dedup(dk, hn_opt, true) {
                            pay_key_opt = store.get_global_eval_pay_key(&gev.eval_key).ok().flatten();
                        }
                    }
                    let mut pscope = None;
                    let mut cab_hit_rec: Option<BulochkaCabinetMistakeRecord> = None;
                    if let Some(ref sk) = scope_key_opt {
                        pscope = store
                            .get_cabinet_state_json(sk)?
                            .and_then(|s| serde_json::from_str::<BulochkaCabinetState>(&s).ok())
                            .and_then(|c| c.player_scope)
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                        let hn_opt = (!hn.trim().is_empty()).then_some(hn.as_str());
                        let cab_allow_alias = hn_opt.is_none() || hn.trim().eq_ignore_ascii_case("Hero");
                        let cab_dks = collect_candidate_dedups(dk, None, (!rid.trim().is_empty()).then_some(rid.as_str()));
                        let cab_rids: Vec<String> = (!rid.trim().is_empty())
                            .then(|| vec![rid.clone()])
                            .unwrap_or_default();
                        if let Ok(Some(hit)) = store.find_cabinet_mistake_for_local_hand(
                            sk,
                            &cab_dks,
                            &cab_rids,
                            hn_opt,
                            cab_allow_alias,
                            &[],
                        ) {
                            let _ = store.mark_cabinet_mistake(
                                sk,
                                &hit.remote_hand_id,
                                reviewed,
                                starred,
                            );
                            if rec_opt.is_none() {
                                cab_hit_rec = Some(hit);
                            }
                        }
                    }
                    (upd || cab_hit_rec.is_some(), rec_opt.map(|r| (r.dedup_key, r.room_hand_id, r.hero_nick, r.timestamp_utc, r.payload_json, r.source_db_path, r.source_hand_uid, r.source_hero_pid)).or_else(|| {
                        cab_hit_rec.map(|c| (c.dedup_key, c.room_hand_id, c.hero_nick, c.timestamp_utc, c.payload_json, String::new(), 0, 0))
                    }), pscope, pay_key_opt)
                };
                if updated {
                    if let (Some((dk, rid, hn, _ts, _pj, src_db, src_uid, src_pid)), Some((active_path, db_arc))) =
                        (rec_opt.as_ref(), active_db.as_ref())
                    {
                        let active_key = normalize_study_db_path_key(active_path);
                        let study_hn = (!hn.trim().is_empty()).then_some(hn.as_str());
                        if let Ok(db) = db_arc.read() {
                            if !db.is_read_only() {
                                let mut uid_hit: Option<(u64, u64)> = None;
                                if &active_key == src_db && *src_uid > 0 {
                                    let resolved = if *src_pid > 0 {
                                        *src_pid
                                    } else {
                                        resolve_hero_pid_in_hand(&db, *src_uid, study_hn, 0)
                                    };
                                    if resolved > 0 {
                                        uid_hit = Some((*src_uid, resolved));
                                    }
                                }
                                if uid_hit.is_none() && *dk != 0 && db.fast_live_hand_count() <= 2_000_000 {
                                    let ks = HashSet::from([*dk]);
                                    if let Ok(hits) = db.lookup_hand_uids_by_dedup_keys(&ks) {
                                        if let Some(&u) = hits.get(dk) {
                                            let resolved = resolve_hero_pid_in_hand(&db, u, study_hn, 0);
                                            if resolved > 0 {
                                                uid_hit = Some((u, resolved));
                                            }
                                        }
                                    }
                                }
                                if uid_hit.is_none() && !rid.is_empty() {
                                    if let Ok(Some((u, pid))) =
                                        db.lookup_bulochka_sent_hand_by_room_id(None, rid)
                                    {
                                        let resolved = if pid > 0 {
                                            pid
                                        } else {
                                            resolve_hero_pid_in_hand(&db, u, study_hn, 0)
                                        };
                                        if resolved > 0 {
                                            uid_hit = Some((u, resolved));
                                        }
                                    }
                                }
                                if let Some((uid, pid)) = uid_hit {
                                    let _ = db.mark_bulochka_hand_eval(uid, Some(pid), reviewed, starred);
                                }
                            }
                        }
                    }
                }
                let eval_payload = rec_opt
                    .as_ref()
                    .and_then(|(_, _, _, _, pj, _, _, _)| serde_json::from_str::<BulochkaEvalPayload>(pj).ok());
                let (flag_keys, month) = collect_flag_keys_and_month(
                    eval_payload.as_ref(),
                    rec_opt.as_ref().map(|(_, _, _, ts, _, _, _, _)| *ts),
                );
                let player_scope = req_player_cl.or(cab_player_scope);
                let _ = &mut updated;
                Ok((updated, flag_keys, month, player_scope, pay_key_opt))
            },
        )
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??
    } else {
        let (active_path, db_arc) = state.active_db()?;
        let scope_key_opt = cabinet_scope_key_from_state(&state, player_req.as_deref()).ok().flatten();
        let state_cl = state.clone();
        let req_player_cl = player_req.clone();
        let db_key_cl = normalize_study_db_path_key(&active_path);
        tokio::task::spawn_blocking(
            move || -> ApiResult<(bool, Vec<String>, Option<String>, Option<String>, Option<String>)> {
                let (updated, flag_keys, month, player_scope, dedup_opt, rid_opt, hero_nick_opt, cab_match_ctx, eval_rec_opt, stored_opt) = {
                    let db = db_arc
                        .read()
                        .map_err(|_| ApiError::internal("db lock poisoned"))?;
                    let updated = db.mark_bulochka_hand_eval(
                        req.hand_uid,
                        req.hero_player_id,
                        reviewed,
                        starred,
                    )?;
                    let eval_rec = db.get_bulochka_hand_eval(req.hand_uid, req.hero_player_id)?;
                    let eval_payload = eval_rec
                        .as_ref()
                        .and_then(|m| serde_json::from_str::<BulochkaEvalPayload>(&m.payload_json).ok());
                    let summary = db.get_hand_summary_by_uid(req.hand_uid).ok().flatten();
                    let ts_utc = summary.as_ref().map(|(h, _)| h.timestamp_utc);
                    let (flag_keys, month) =
                        collect_flag_keys_and_month(eval_payload.as_ref(), ts_utc);
                    let db_player_scope = load_cabinet_state(&db)
                        .and_then(|c| c.player_scope)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());

                    let stored_opt = db.get_hand_by_uid(req.hand_uid).ok().flatten();
                    let rid_opt = stored_opt
                        .as_ref()
                        .and_then(|st| extract_room_hand_id_from_raw(&st.raw_text))
                        .or_else(|| eval_payload.as_ref().map(|p| p.hand_id.clone()));
                    let dedup_opt = summary.as_ref().and_then(|(h, _)| {
                        if h.dedup_key != 0 {
                            Some(h.dedup_key)
                        } else {
                            rid_opt.as_deref().map(|rid| compute_hand_dedup_key(Room::from_u8(h.room_id), rid))
                        }
                    });
                    let pid = req
                        .hero_player_id
                        .or_else(|| eval_rec.as_ref().map(|e| e.hero_player_id))
                        .unwrap_or(0);
                    let hero_nick_opt = (pid > 0)
                        .then(|| db.player_name_owned(pid).map(|(_, n)| n.to_string()))
                        .flatten();
                    let snap = stored_opt.as_ref().map(|st| {
                        build_hand_snapshot_from_stored(
                            st,
                            pid,
                            hero_nick_opt.as_deref(),
                            rid_opt.as_deref(),
                            &db_key_cl,
                            true,
                            |p| db.player_name_owned(p).map(|(_, n)| n.to_string()),
                        )
                    });
                    let cab_match_ctx = summary.as_ref().map(|(h, players)| {
                        let room_str = Room::from_u8(h.room_id).as_str();
                        let dks = collect_candidate_dedups(
                            dedup_opt.unwrap_or(0),
                            Some(room_str),
                            rid_opt.as_deref(),
                        );
                        let allow = (pid > 0
                            && players.iter().any(|p| {
                                p.player_id == pid && (p.preflop_flags & pf_flags::IS_HERO) != 0
                            }))
                            || hero_nick_opt
                                .as_deref()
                                .is_some_and(|n| n.trim().eq_ignore_ascii_case("Hero"));
                        let others = collect_other_seat_nicks(
                            players,
                            pid,
                            hero_nick_opt.as_deref(),
                            |p| db.player_name_owned(p).map(|(_, n)| n.to_string()),
                        );
                        (dks, allow, others)
                    });
                    (
                        updated,
                        flag_keys,
                        month,
                        req_player_cl.or(db_player_scope),
                        dedup_opt,
                        rid_opt,
                        hero_nick_opt,
                        cab_match_ctx,
                        eval_rec.zip(snap),
                        stored_opt.is_some(),
                    )
                };
                let mut pay_key_opt = None;
                if updated {
                    if let Ok(store) = state_cl.bulochka_cabinet.lock() {
                        if let Some(ref sk) = scope_key_opt {
                            let cab_rids: Vec<String> = rid_opt
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(|s| vec![s.to_string()])
                                .unwrap_or_default();
                            let (cab_dks, cab_allow, cab_others) = match cab_match_ctx {
                                Some((ref dks, allow, ref others)) => (dks.as_slice(), allow, others.as_slice()),
                                None => (&[][..], hero_nick_opt.as_deref().is_none_or(|n| n.trim().eq_ignore_ascii_case("Hero")), &[][..]),
                            };
                            if let Ok(Some(hit)) = store.find_cabinet_mistake_for_local_hand(
                                sk,
                                cab_dks,
                                &cab_rids,
                                hero_nick_opt.as_deref(),
                                cab_allow,
                                cab_others,
                            ) {
                                let _ = store.mark_cabinet_mistake(
                                    sk,
                                    &hit.remote_hand_id,
                                    reviewed,
                                    starred,
                                );
                            }
                        }
                        let marked_global = if let Some(dk) = dedup_opt.filter(|&k| k != 0) {
                            let m = store
                                .mark_global_hand_eval_by_dedup(
                                    dk,
                                    hero_nick_opt.as_deref(),
                                    reviewed,
                                    starred,
                                )
                                .unwrap_or(false);
                            if let Ok(Some(gev)) = store.find_global_hand_eval_by_dedup(
                                dk,
                                hero_nick_opt.as_deref(),
                                true,
                            ) {
                                pay_key_opt = store.get_global_eval_pay_key(&gev.eval_key).ok().flatten();
                            }
                            m
                        } else {
                            false
                        };
                        if !marked_global {
                            if let Some((ev, snap)) = eval_rec_opt {
                                if store.mark_global_hand_eval(&snap.eval_key, reviewed, starred).ok() == Some(false) && ev.source == "evaluate" {
                                    let _ = store.upsert_global_hand_eval(&build_global_eval_record(&ev, &snap, &db_key_cl));
                                }
                                if pay_key_opt.is_none() {
                                    pay_key_opt = store.get_global_eval_pay_key(&snap.eval_key).ok().flatten();
                                }
                            }
                        }
                    }
                }
                let _ = stored_opt;
                Ok((updated, flag_keys, month, player_scope, pay_key_opt))
            },
        )
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??
    };

    // Best-effort two-way sync of `done`/`starred` back to bulochka.gg web cabinet for ALL flag_keys
    // AND single `/evaluate` marks (`POST /api/v1/cabinet/evals/marks`).
    if updated && (!flag_keys.is_empty() || pay_key_opt.is_some()) {
        if let Ok(local) = read_local_config(&state) {
            if let Some(api_key) = local.api_key {
                if !flag_keys.is_empty() {
                    let http = state.bulochka_http.clone();
                    let url = match &player_scope_opt {
                        Some(pl) => format!(
                            "{}/api/v1/cabinet/marks?player={}",
                            local.base_url,
                            url_encode_query_param(pl)
                        ),
                        None => format!("{}/api/v1/cabinet/marks", local.base_url),
                    };
                    let key_marks = api_key.clone();
                    let pscope = player_scope_opt.clone();
                    let mopt = month_opt.clone();
                    tokio::spawn(async move {
                        for flag_key in flag_keys {
                            let mut body = serde_json::json!({ "flag_key": flag_key });
                            if let Some(r) = reviewed {
                                body["done"] = serde_json::Value::Bool(r);
                            }
                            if let Some(s) = starred {
                                body["starred"] = serde_json::Value::Bool(s);
                            }
                            if let Some(ref m) = mopt {
                                body["month"] = serde_json::Value::String(m.clone());
                            }
                            if let Some(ref pl) = pscope {
                                body["player"] = serde_json::Value::String(pl.clone());
                            }
                            let _ = http
                                .post(&url)
                                .header("Authorization", format!("Bearer {key_marks}"))
                                .json(&body)
                                .send()
                                .await;
                        }
                    });
                }
                if let Some(pk) = pay_key_opt {
                    let http = state.bulochka_http.clone();
                    let eval_marks_url = format!("{}/api/v1/cabinet/evals/marks", local.base_url);
                    tokio::spawn(async move {
                        let body = serde_json::json!({
                            "pay_key": pk,
                            "reviewed": reviewed,
                            "starred": starred,
                        });
                        let _ = http
                            .post(&eval_marks_url)
                            .header("Authorization", format!("Bearer {api_key}"))
                            .json(&body)
                            .send()
                            .await;
                    });
                }
            }
        }
    }

    Ok(Json(MarkMistakeResponse { updated }))
}

#[derive(Deserialize)]
pub struct BadgesRequest {
    pub hand_uids: Vec<u64>,
    #[serde(default)]
    pub hero_player_id: Option<u64>,
    #[serde(default)]
    pub alias_id: Option<i64>,
}

#[derive(Serialize)]
pub struct BadgesResponse {
    pub badges: HashMap<u64, BulochkaBadgeRecord>,
}

pub async fn get_hand_badges(
    State(state): State<Arc<AppState>>,
    Json(req): Json<BadgesRequest>,
) -> ApiResult<Json<BadgesResponse>> {
    let (db_path, db_arc) = state.active_db()?;
    let state_cl = state.clone();
    let badges = tokio::task::spawn_blocking(move || -> ApiResult<HashMap<u64, BulochkaBadgeRecord>> {
        ensure_all_known_db_asks_migrated(&state_cl);
        let db_key = normalize_study_db_path_key(&db_path);
        let capped_uids: Vec<u64> = req.hand_uids.iter().copied().take(500).collect();
        let (mut map, map_meta, missing) = {
            let db = db_arc
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            let hero_pids_filter: Option<Vec<u64>> = if let Some(aid) = req.alias_id {
                let (pids, _, _) =
                    resolve_hero_pids(&state_cl, &db, &SubjectSpec::Alias { alias_id: aid }).unwrap_or_default();
                if pids.is_empty() {
                    return Ok(HashMap::new());
                } else {
                    Some(pids)
                }
            } else {
                req.hero_player_id.map(|pid| vec![pid])
            };
            let rows = db.get_bulochka_badges_with_meta_for_hands_players(&capped_uids, hero_pids_filter.as_deref())?;
            let mut rows_by_uid: HashMap<u64, Vec<BulochkaLocalBadgeRow>> =
                HashMap::with_capacity(capped_uids.len().min(500));
            for r in rows {
                rows_by_uid.entry(r.badge.hand_uid).or_default().push(r);
            }
            let mut map = HashMap::with_capacity(capped_uids.len().min(500));

            let mut nick_cache: HashMap<u64, Option<String>> = HashMap::new();
            let mut resolve_nick = |pid: u64| -> Option<String> {
                nick_cache
                    .entry(pid)
                    .or_insert_with(|| db.player_name_owned(pid).map(|(_, n)| n.to_string()))
                    .clone()
            };

            let mut map_meta: Vec<(u64, u64, u64, Option<String>, bool, Vec<String>, String, i64, u32)> = Vec::new();
            let mut missing: Vec<(u64, u64, u64, Option<String>, bool, Vec<String>)> = Vec::new();
            for &uid in &capped_uids {
                let Ok(Some((hand, players))) = db.get_hand_summary_by_uid(uid) else {
                    continue;
                };
                let hero_rec_opt = if let Some(ref pids) = hero_pids_filter {
                    players
                        .iter()
                        .find(|p| pids.contains(&p.player_id) && (p.preflop_flags & pf_flags::IS_HERO) != 0 && p.hole_len >= 2)
                        .or_else(|| players.iter().find(|p| pids.contains(&p.player_id) && p.hole_len >= 2))
                        .or_else(|| players.iter().find(|p| pids.contains(&p.player_id)))
                } else {
                    select_bulochka_hero_rec(&players, None, None, None, |_| None, false)
                };
                let cand_rows = rows_by_uid.remove(&uid).unwrap_or_default();
                let eff_pid = hero_rec_opt.map_or(0, |p| p.player_id);
                let hn = (eff_pid > 0).then(|| resolve_nick(eff_pid)).flatten();
                let allow_alias = hero_rec_opt
                    .is_some_and(|p| (p.preflop_flags & pf_flags::IS_HERO) != 0)
                    || hn
                        .as_deref()
                        .is_some_and(|n| n.trim().eq_ignore_ascii_case("Hero"));
                let other_nicks = collect_other_seat_nicks(
                    &players,
                    eff_pid,
                    hn.as_deref(),
                    &mut resolve_nick,
                );

                let row_matches_hero = |r: &BulochkaLocalBadgeRow| -> (bool, bool) {
                    let pid_ok = (eff_pid > 0 && r.badge.hero_player_id == eff_pid)
                        || (r.badge.hero_player_id == 0 && allow_alias);
                    if !pid_ok {
                        return (false, false);
                    }
                    let ph_opt = r
                        .payload_hero
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let payload_ok = match ph_opt {
                        Some(ph) => bulochka_nick_matches_strict_excluding(
                            ph,
                            hn.as_deref(),
                            allow_alias,
                            &other_nicks,
                        )
                        .is_some(),
                        None => allow_alias || r.badge.hero_player_id > 0,
                    };
                    (true, payload_ok)
                };

                let mut matched_exact: Option<BulochkaLocalBadgeRow> = None;
                let mut matched_legacy: Option<BulochkaLocalBadgeRow> = None;
                let mut rejected_ask_badge: Option<BulochkaBadgeRecord> = None;
                let mut had_any_pid_row = false;
                for r in cand_rows {
                    let (pid_ok, payload_ok) = row_matches_hero(&r);
                    if !pid_ok {
                        continue;
                    }
                    had_any_pid_row = true;
                    if payload_ok {
                        if eff_pid > 0 && r.badge.hero_player_id == eff_pid {
                            if matched_exact.is_none() {
                                matched_exact = Some(r);
                            }
                        } else if matched_legacy.is_none() {
                            matched_legacy = Some(r);
                        }
                    } else if r.badge.has_ask && rejected_ask_badge.is_none() {
                        let mut b = r.badge;
                        b.worst_zone = "ask".to_string();
                        b.primary_topic.clear();
                        b.primary_street.clear();
                        b.hero_dec_index = 0;
                        b.min_hero_prob = 1.0;
                        b.reviewed = false;
                        b.starred = false;
                        rejected_ask_badge = Some(b);
                    }
                }
                if let Some(existing) = matched_exact.or(matched_legacy) {
                    let row_pid = existing.badge.hero_player_id;
                    map.insert(uid, existing.badge);
                    map_meta.push((
                        uid,
                        row_pid,
                        hand.dedup_key,
                        hn,
                        allow_alias,
                        other_nicks,
                        existing.source,
                        existing.updated_at,
                        existing.model_ver,
                    ));
                } else {
                    if let Some(b) = rejected_ask_badge {
                        map.insert(uid, b);
                    }
                    if hand.dedup_key != 0 && (hero_rec_opt.is_some() || had_any_pid_row) {
                        missing.push((
                            uid,
                            eff_pid,
                            hand.dedup_key,
                            hn,
                            allow_alias,
                            other_nicks,
                        ));
                    }
                }
            }
            (map, map_meta, missing)
        };

        let ask_presence: AskPresenceSet = if let Ok(store) = state_cl.bulochka_cabinet.lock() {
            store.load_ask_presence().unwrap_or_default()
        } else {
            AskPresenceSet::default()
        };

        if !ask_presence.is_empty() {
            for (uid, hero_pid, dk, want_nick, allow_alias, other_nicks, _, _, _) in &map_meta {
                if map.get(uid).is_some_and(|b| b.has_ask) {
                    continue;
                }
                let ek = compute_global_eval_key(
                    *dk,
                    "",
                    want_nick.as_deref().unwrap_or(""),
                    &db_key,
                    *uid,
                    *hero_pid,
                );
                if ask_presence.matches_hand_strict(
                    None,
                    Some(&ek),
                    &[*dk],
                    None,
                    want_nick.as_deref(),
                    *allow_alias,
                    other_nicks,
                ) {
                    if let Some(b) = map.get_mut(uid) {
                        b.has_ask = true;
                    }
                }
            }
        }

        if !missing.is_empty() || !map_meta.is_empty() {
            let scope_key_opt = cabinet_scope_key_from_state(&state_cl, None).ok().flatten();
            let mut dedup_keys: Vec<u64> = Vec::with_capacity(missing.len() + map_meta.len());
            for (_, _, dk, _, _, _) in &missing {
                if *dk != 0 {
                    dedup_keys.push(*dk);
                }
            }
            for (_, _, dk, _, _, _, _, _, _) in &map_meta {
                if *dk != 0 {
                    dedup_keys.push(*dk);
                }
            }
            let (global_by_dedup, cab_by_dedup, cab_state_opt): (
                HashMap<u64, Vec<GlobalEvalBadgeRow>>,
                HashMap<u64, Vec<CabinetMistakeBadgeRow>>,
                Option<BulochkaCabinetState>,
            ) = if let Ok(store) = state_cl.bulochka_cabinet.lock() {
                let g = store
                    .list_global_eval_badges_by_dedups(&dedup_keys)
                    .unwrap_or_default();
                let c = if let Some(ref sk) = scope_key_opt {
                    store
                        .list_cabinet_mistake_badges_by_dedups(sk, &dedup_keys)
                        .unwrap_or_default()
                } else {
                    HashMap::new()
                };
                let cs = scope_key_opt
                    .as_deref()
                    .and_then(|sk| store.get_cabinet_state_json(sk).ok().flatten())
                    .and_then(|j| serde_json::from_str::<BulochkaCabinetState>(&j).ok());
                (g, c, cs)
            } else {
                (HashMap::new(), HashMap::new(), None)
            };

            for (uid, hero_pid, dk, want_nick, allow_alias, other_nicks, local_src, local_upd, local_ver) in map_meta {
                if local_src.is_empty() {
                    continue;
                }
                let best_global = global_by_dedup.get(&dk).and_then(|rows| {
                    pick_best_global_badge(rows, want_nick.as_deref(), allow_alias, &other_nicks)
                });
                let best_cab = cab_by_dedup.get(&dk).and_then(|rows| {
                    pick_best_cabinet_badge(rows, want_nick.as_deref(), allow_alias, &other_nicks)
                });

                let global_beats = best_global.is_some_and(|g| {
                    eval_candidate_beats_current(
                        &g.source,
                        g.model_ver,
                        g.updated_at,
                        &local_src,
                        local_ver,
                        local_upd,
                    )
                });
                let cab_beats = best_cab.is_some_and(|c| {
                    !global_beats
                        && eval_candidate_beats_current(
                            "vychitka",
                            c.model_ver,
                            c.updated_at,
                            &local_src,
                            local_ver,
                            local_upd,
                        )
                });

                if global_beats {
                    if let (Some(g), Some(b)) = (best_global, map.get_mut(&uid)) {
                        b.worst_zone = g.worst_zone.clone();
                        b.primary_topic = g.primary_topic.clone();
                        b.primary_street = g.primary_street.clone();
                        b.hero_dec_index = g.hero_dec_index;
                        b.min_hero_prob = g.min_hero_prob;
                        b.reviewed = g.reviewed;
                        b.starred = g.starred;
                    }
                } else if cab_beats {
                    if let (Some(c), Some(b)) = (best_cab, map.get_mut(&uid)) {
                        b.worst_zone = c.worst_zone.clone();
                        b.primary_topic = c.primary_topic.clone();
                        b.primary_street = c.primary_street.clone();
                        b.hero_dec_index = c.hero_dec_index;
                        b.min_hero_prob = c.min_hero_prob;
                        b.reviewed = c.reviewed;
                        b.starred = c.starred;
                        b.has_ask |= c.has_ask;
                    }
                } else if local_src != "evaluate" && best_global.is_none() && best_cab.is_none() {
                    if let Some(ref cab_st) = cab_state_opt {
                        let owner_match = (hero_pid > 0 && cab_st.matched_hero_pids.contains(&hero_pid))
                            || want_nick.as_deref().is_some_and(|wn| {
                                cab_st
                                    .matched_hero_nicks
                                    .iter()
                                    .any(|n| n.trim().eq_ignore_ascii_case(wn.trim()))
                            });
                        if cab_st.supports_cabinet_api && cab_st.last_synced_at > local_upd && owner_match {
                            let keep_ask = map.get(&uid).is_some_and(|b| b.has_ask);
                            if keep_ask {
                                if let Some(b) = map.get_mut(&uid) {
                                    b.worst_zone = "ask".to_string();
                                    b.primary_topic.clear();
                                    b.primary_street.clear();
                                    b.hero_dec_index = 0;
                                    b.min_hero_prob = 1.0;
                                    b.reviewed = false;
                                    b.starred = false;
                                }
                            } else {
                                map.remove(&uid);
                            }
                        }
                    }
                }
            }

            for (uid, hero_pid, dk, want_nick, allow_alias, other_nicks) in missing {
                let best_global = global_by_dedup.get(&dk).and_then(|rows| {
                    pick_best_global_badge(rows, want_nick.as_deref(), allow_alias, &other_nicks)
                });
                let best_cab = cab_by_dedup.get(&dk).and_then(|rows| {
                    pick_best_cabinet_badge(rows, want_nick.as_deref(), allow_alias, &other_nicks)
                });
                let ek = compute_global_eval_key(
                    dk,
                    "",
                    want_nick.as_deref().unwrap_or(""),
                    &db_key,
                    uid,
                    hero_pid,
                );
                let unified_has_ask = !ask_presence.is_empty()
                    && ask_presence.matches_hand_strict(
                        best_cab.map(|c| c.remote_hand_id.as_str()),
                        Some(&ek),
                        &[dk],
                        None,
                        want_nick.as_deref(),
                        allow_alias,
                        &other_nicks,
                    );
                let local_has_ask = map.get(&uid).is_some_and(|b| b.has_ask);
                let cab_has_ask = best_cab.is_some_and(|c| c.has_ask) || unified_has_ask || local_has_ask;
                if let Some(g) = best_global {
                    map.insert(
                        uid,
                        BulochkaBadgeRecord {
                            hand_uid: uid,
                            hero_player_id: hero_pid,
                            worst_zone: g.worst_zone.clone(),
                            primary_topic: g.primary_topic.clone(),
                            primary_street: g.primary_street.clone(),
                            hero_dec_index: g.hero_dec_index,
                            min_hero_prob: g.min_hero_prob,
                            reviewed: g.reviewed,
                            starred: g.starred,
                            has_ask: cab_has_ask,
                        },
                    );
                } else if let Some(c) = best_cab {
                    map.insert(
                        uid,
                        BulochkaBadgeRecord {
                            hand_uid: uid,
                            hero_player_id: hero_pid,
                            worst_zone: c.worst_zone.clone(),
                            primary_topic: c.primary_topic.clone(),
                            primary_street: c.primary_street.clone(),
                            hero_dec_index: c.hero_dec_index,
                            min_hero_prob: c.min_hero_prob,
                            reviewed: c.reviewed,
                            starred: c.starred,
                            has_ask: cab_has_ask,
                        },
                    );
                } else if unified_has_ask {
                    map.insert(
                        uid,
                        BulochkaBadgeRecord {
                            hand_uid: uid,
                            hero_player_id: hero_pid,
                            worst_zone: "ask".to_string(),
                            primary_topic: String::new(),
                            primary_street: String::new(),
                            hero_dec_index: 0,
                            min_hero_prob: 1.0,
                            reviewed: false,
                            starred: false,
                            has_ask: true,
                        },
                    );
                }
            }
        }
        Ok(map)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(BadgesResponse { badges }))
}

// ============================================================================
// Study Sets: Spot Model Exploration (`study_all`) & Spot Mistakes (`mistakes`)
// ============================================================================

static STUDY_SET_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static LAST_STUDY_UPLOAD_SYNC: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, std::time::Instant>>,
> = std::sync::OnceLock::new();

const MAX_STUDY_ALL_HANDS: usize = 500;
const SINGLE_EVALS_SET_ID: &str = "__single_evals__";

fn normalize_focus_street(raw: Option<&str>) -> String {
    match raw
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "preflop" | "префлоп" => "preflop".to_string(),
        "flop" | "флоп" => "flop".to_string(),
        "turn" | "тёрн" | "терн" => "turn".to_string(),
        "river" | "ривер" => "river".to_string(),
        _ => String::new(),
    }
}

fn normalize_consensus_action(raw: &str) -> &'static str {
    let lc = raw.trim().to_ascii_lowercase();
    if lc.contains("allin") || lc.contains("all-in") || lc.contains("all_in") {
        "allin"
    } else if lc.contains("raise") || lc.contains("bet") {
        "raise"
    } else if lc.contains("call") {
        "call"
    } else if lc.contains("check") {
        "check"
    } else {
        "fold"
    }
}

#[derive(Deserialize, Default)]
pub struct StudySetPreviewRequest {
    #[serde(default)]
    pub subject: SubjectSpec,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub hand_uids: Vec<u64>,
    #[serde(default)]
    pub focus_street: Option<String>,
    #[serde(default)]
    pub stat_id: Option<String>,
    #[serde(default)]
    pub coach_player_name: Option<String>,
    #[serde(default)]
    pub include_already_sent: bool,
    #[serde(default)]
    pub max_hands: Option<usize>,
}

#[derive(Serialize)]
pub struct StudySetPreviewResponse {
    pub subject_label: String,
    pub hero_player_id: Option<u64>,
    pub hero_nick: Option<String>,
    pub is_cabinet_owner: bool,
    pub cabinet_school_auto_upload: bool,
    pub known_cards_pct: Option<f64>,
    pub recommended_mode: String,
    pub total_input_hands: u64,
    pub eligible_hands: u64,
    pub mistakes_eligible_hands: u64,
    pub cached_eval_hands: u64,
    pub to_evaluate_hands: u64,
    pub capped_evaluate_hands: u64,
    pub skipped_no_cards: u64,
    pub skipped_non_mtt_or_plo: u64,
    pub skipped_rit: u64,
    pub skipped_no_decision: u64,
    pub evaluate_price_hands: u32,
    pub study_all_cost_hands: u64,
    pub study_all_eta_seconds: u64,
    pub mistakes_new_to_send: u64,
    pub mistakes_already_sent: u64,
    pub mistakes_already_in_cabinet: u64,
    pub mistakes_will_send: u64,
    pub mistakes_warning: Option<String>,
    pub study_warning: Option<String>,
    pub coach_mode: bool,
    pub hands_left: Option<u64>,
    pub eval_left: Option<u64>,
}

async fn get_cached_or_fetch_account(
    state: &Arc<AppState>,
    base_url: &str,
    api_key: Option<&str>,
) -> Option<BulochkaAccountDto> {
    if let Ok(c) = state.bulochka_account_cache.lock() {
        if let Some(ref acc) = *c {
            let expired = state
                .bulochka_account_cached_at
                .lock()
                .ok()
                .and_then(|g| *g)
                .is_some_and(|t| t.elapsed() > Duration::from_secs(900));
            if !expired {
                return Some(acc.clone());
            }
        }
    }
    let key = api_key?;
    if let Ok(acc) = fetch_remote_account(&state.bulochka_http, base_url, key).await {
        if let Ok(mut c) = state.bulochka_account_cache.lock() {
            *c = Some(acc.clone());
        }
        if let Ok(mut ts) = state.bulochka_account_cached_at.lock() {
            *ts = Some(std::time::Instant::now());
        }
        return Some(acc);
    }
    state
        .bulochka_account_cache
        .lock()
        .ok()
        .and_then(|c| c.clone())
}

fn pick_best_global_hand_eval_row(
    rows: Vec<BulochkaGlobalEvalRecord>,
    hero_nick: Option<&str>,
    allow_hero_alias: bool,
    other_seat_nicks: &[String],
    only_evaluate: bool,
) -> Option<BulochkaGlobalEvalRecord> {
    rows.into_iter()
        .filter_map(|r| {
            if only_evaluate && r.source != "evaluate" {
                return None;
            }
            let tier = bulochka_nick_matches_strict_excluding(
                &r.hero_nick,
                hero_nick,
                allow_hero_alias,
                other_seat_nicks,
            )?;
            if let Some(ph) = pd_storage::extract_json_hero_nick(&r.payload_json) {
                bulochka_nick_matches_strict_excluding(
                    &ph,
                    hero_nick,
                    allow_hero_alias,
                    other_seat_nicks,
                )?;
            }
            match serde_json::from_str::<BulochkaEvalPayload>(&r.payload_json) {
                Ok(p) => {
                    if !eval_payload_matches_hero_nick(
                        &p,
                        hero_nick,
                        allow_hero_alias,
                        other_seat_nicks,
                    ) {
                        return None;
                    }
                }
                Err(_) if only_evaluate => return None,
                Err(_) => {}
            }
            let model_ver = extract_payload_model_ver(&r.payload_json);
            Some((tier, model_ver, r))
        })
        .min_by_key(|(tier, model_ver, r)| {
            (
                u8::from(*model_ver < TARGET_BULOCHKA_MODEL_VER),
                u8::from(r.source != "evaluate"),
                *tier,
                std::cmp::Reverse(r.updated_at),
            )
        })
        .map(|(_, _, r)| r)
}

fn select_best_global_hand_eval_for_hero(
    store: &pd_storage::BulochkaCabinetStore,
    dedup_key: u64,
    hero_nick: Option<&str>,
    allow_hero_alias: bool,
    other_seat_nicks: &[String],
    only_evaluate: bool,
) -> Option<BulochkaGlobalEvalRecord> {
    if dedup_key == 0 {
        return None;
    }
    let rows = store.list_global_hand_evals_by_dedup(dedup_key).ok()?;
    pick_best_global_hand_eval_row(
        rows,
        hero_nick,
        allow_hero_alias,
        other_seat_nicks,
        only_evaluate,
    )
}

fn local_eval_payload_matches_hero(
    payload_json: &str,
    hero_nick: Option<&str>,
    allow_hero_alias: bool,
    other_seat_nicks: &[String],
) -> bool {
    let raw_ok = pd_storage::extract_json_hero_nick(payload_json).is_none_or(|ph| {
        bulochka_nick_matches_strict_excluding(&ph, hero_nick, allow_hero_alias, other_seat_nicks)
            .is_some()
    });
    raw_ok
        && serde_json::from_str::<BulochkaEvalPayload>(payload_json)
            .ok()
            .is_none_or(|p| {
                eval_payload_matches_hero_nick(&p, hero_nick, allow_hero_alias, other_seat_nicks)
            })
}

fn local_eval_payload_matches_hero_for_row(
    payload_json: &str,
    hero_player_id: u64,
    hero_nick: Option<&str>,
    allow_hero_alias: bool,
    other_seat_nicks: &[String],
) -> bool {
    let raw_ok = pd_storage::extract_json_hero_nick(payload_json).is_none_or(|ph| {
        bulochka_nick_matches_strict_excluding(&ph, hero_nick, allow_hero_alias, other_seat_nicks)
            .is_some()
    });
    let parsed_ok = match serde_json::from_str::<BulochkaEvalPayload>(payload_json) {
        Ok(p) => eval_payload_matches_hero_nick_for_row(
            &p,
            hero_player_id,
            hero_nick,
            allow_hero_alias,
            other_seat_nicks,
        ),
        Err(_) => allow_hero_alias || hero_player_id > 0,
    };
    raw_ok && parsed_ok
}

fn badge_row_matches_hero(
    hero_nick: &str,
    payload_hero: Option<&str>,
    want_nick: Option<&str>,
    allow_alias: bool,
    other_nicks: &[String],
) -> Option<u8> {
    let tier =
        bulochka_nick_matches_strict_excluding(hero_nick, want_nick, allow_alias, other_nicks)?;
    if let Some(ph) = payload_hero.map(str::trim).filter(|s| !s.is_empty()) {
        bulochka_nick_matches_strict_excluding(ph, want_nick, allow_alias, other_nicks)?;
    }
    Some(tier)
}

fn pick_best_global_badge<'a>(
    rows: &'a [GlobalEvalBadgeRow],
    want_nick: Option<&str>,
    allow_alias: bool,
    other_nicks: &[String],
) -> Option<&'a GlobalEvalBadgeRow> {
    rows.iter()
        .filter_map(|r| {
            badge_row_matches_hero(
                &r.hero_nick,
                r.payload_hero.as_deref(),
                want_nick,
                allow_alias,
                other_nicks,
            )
            .map(|tier| (tier, r))
        })
        .min_by_key(|(tier, r)| {
            (
                u8::from(r.model_ver < TARGET_BULOCHKA_MODEL_VER),
                u8::from(r.source != "evaluate"),
                *tier,
                std::cmp::Reverse(r.updated_at),
            )
        })
        .map(|(_, r)| r)
}

fn pick_best_cabinet_badge<'a>(
    rows: &'a [CabinetMistakeBadgeRow],
    want_nick: Option<&str>,
    allow_alias: bool,
    other_nicks: &[String],
) -> Option<&'a CabinetMistakeBadgeRow> {
    rows.iter()
        .filter_map(|r| {
            badge_row_matches_hero(
                &r.hero_nick,
                r.payload_hero.as_deref(),
                want_nick,
                allow_alias,
                other_nicks,
            )
            .map(|tier| (tier, r))
        })
        .min_by_key(|(tier, r)| {
            (
                u8::from(r.model_ver < TARGET_BULOCHKA_MODEL_VER),
                *tier,
                std::cmp::Reverse(r.updated_at),
            )
        })
        .map(|(_, r)| r)
}

pub async fn preview_study_set(
    State(state): State<Arc<AppState>>,
    Json(req): Json<StudySetPreviewRequest>,
) -> ApiResult<Json<StudySetPreviewResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let local = read_local_config(&state).ok();
    let base_url = local
        .as_ref()
        .map(|c| c.base_url.clone())
        .unwrap_or_else(|| DEFAULT_BULOCHKA_BASE_URL.to_string());
    let api_key = local.as_ref().and_then(|c| c.api_key.clone());
    let acc_opt = get_cached_or_fetch_account(&state, &base_url, api_key.as_deref()).await;

    let evaluate_price_hands = acc_opt
        .as_ref()
        .map(|a| a.limits.evaluate_price_hands.max(1))
        .unwrap_or(20);
    let rate_per_min = acc_opt
        .as_ref()
        .map(|a| a.limits.evaluate_rate_per_minute.max(1))
        .unwrap_or(12);
    let coach_mode = acc_opt.as_ref().is_some_and(|a| a.coach_mode);
    let hands_left = acc_opt.as_ref().and_then(|a| a.hands_left);
    let eval_left = acc_opt
        .as_ref()
        .and_then(|a| a.eval_left.or_else(|| a.trial.as_ref().and_then(|t| t.eval_left)));
    let has_api_key = api_key.is_some();

    let state_cl = state.clone();
    let db_cl = db_arc.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<StudySetPreviewResponse> {
        let (_study_prev, study_chosen, mistakes_prev, cached_local_flags, dedup_nicks) = {
            let db = db_cl
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;

            let study_cap = req
                .max_hands
                .unwrap_or(MAX_STUDY_ALL_HANDS)
                .clamp(1, MAX_STUDY_ALL_HANDS);
            let study_sel = VychitkaSelectionRequest {
                subject: req.subject.clone(),
                filter: req.filter.clone(),
                hand_uids: req.hand_uids.clone(),
                include_already_sent: true,
                max_hands: Some(study_cap),
                upload_name: None,
                coach_player_name: req.coach_player_name.clone(),
            };
            let (study_prev, mut study_chosen) =
                scan_vychitka_candidates(&state_cl, &db, &study_sel, true, &|| false)?;
            study_chosen.truncate(study_cap);

            let mistakes_sel = VychitkaSelectionRequest {
                subject: req.subject,
                filter: req.filter,
                hand_uids: req.hand_uids.clone(),
                include_already_sent: req.include_already_sent,
                max_hands: req.max_hands.map(|n| n.clamp(1, 200_000)),
                upload_name: None,
                coach_player_name: req.coach_player_name,
            };
            let (mistakes_prev, _) =
                scan_vychitka_candidates(&state_cl, &db, &mistakes_sel, false, &|| false)?;

            let uids: Vec<u64> = study_chosen.iter().map(|(u, _)| *u).collect();
            let pids_opt = (!study_prev.hero_player_ids.is_empty()).then_some(study_prev.hero_player_ids.as_slice());
            let eval_map = db.get_bulochka_hand_evals_all_for_uids(&uids, pids_opt)?;

            let mut local_cached = Vec::with_capacity(study_chosen.len());
            let mut missing_dedups: Vec<(usize, u64, u64, u64, Option<String>)> = Vec::new();
            for (idx, &(uid, pid)) in study_chosen.iter().enumerate() {
                let summary_opt = db.get_hand_summary_by_uid(uid).ok().flatten();
                let players = summary_opt
                    .as_ref()
                    .map(|(_, ps)| ps.as_slice())
                    .unwrap_or(&[]);
                let hnick = (pid > 0)
                    .then(|| db.player_name_owned(pid).map(|(_, n)| n.to_string()))
                    .flatten();
                let is_hero_seat = pid > 0
                    && players.iter().any(|p| {
                        p.player_id == pid
                            && (p.preflop_flags & pd_model::pf_flags::IS_HERO) != 0
                    });
                let allow_alias = is_hero_seat
                    || hnick
                        .as_deref()
                        .is_some_and(|n| n.trim().eq_ignore_ascii_case("Hero"));
                let other_nicks =
                    collect_other_seat_nicks(players, pid, hnick.as_deref(), |p| {
                        db.player_name_owned(p).map(|(_, n)| n.to_string())
                    });
                let is_valid_local = pick_best_local_study_eval(
                    eval_map.get(&uid).map(|v| v.as_slice()).unwrap_or(&[]),
                    pid,
                    hnick.as_deref(),
                    allow_alias,
                    &other_nicks,
                )
                .is_some();
                if is_valid_local {
                    local_cached.push(true);
                } else {
                    local_cached.push(false);
                    if let Some((h, _)) = summary_opt {
                        if h.dedup_key != 0 {
                            missing_dedups.push((idx, uid, pid, h.dedup_key, hnick));
                        }
                    }
                }
            }
            (study_prev, study_chosen, mistakes_prev, local_cached, missing_dedups)
        };

        let mut cached_flags = cached_local_flags;
        if !dedup_nicks.is_empty() {
            let mut candidate_rows = Vec::new();
            if let Ok(store) = state_cl.bulochka_cabinet.lock() {
                for (idx, uid, pid, dk, hnick) in dedup_nicks {
                    if let Ok(rows) = store.list_global_hand_evals_by_dedup(dk) {
                        if !rows.is_empty() {
                            candidate_rows.push((idx, uid, pid, hnick, rows));
                        }
                    }
                }
            }
            if !candidate_rows.is_empty() {
                let db = db_cl
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                for (idx, uid, pid, hnick, rows) in candidate_rows {
                    let players = db
                        .get_hand_summary_by_uid(uid)
                        .ok()
                        .flatten()
                        .map(|(_, ps)| ps)
                        .unwrap_or_default();
                    let is_hero_seat = pid > 0
                        && players.iter().any(|p| {
                            p.player_id == pid
                                && (p.preflop_flags & pd_model::pf_flags::IS_HERO) != 0
                        });
                    let allow_alias = is_hero_seat
                        || hnick.as_deref().is_some_and(|n| n.trim().eq_ignore_ascii_case("Hero"));
                    let other_nicks =
                        collect_other_seat_nicks(&players, pid, hnick.as_deref(), |p| {
                            db.player_name_owned(p).map(|(_, n)| n.to_string())
                        });
                    if pick_best_global_hand_eval_row(
                        rows,
                        hnick.as_deref(),
                        allow_alias,
                        &other_nicks,
                        true,
                    )
                    .filter(|r| {
                        extract_payload_model_ver(&r.payload_json) >= TARGET_BULOCHKA_MODEL_VER
                    })
                    .is_some()
                    {
                        cached_flags[idx] = true;
                    }
                }
            }
        }

        let mut cached_eval_hands = 0u64;
        let mut to_evaluate_hands = 0u64;
        for is_cached in cached_flags {
            if is_cached {
                cached_eval_hands += 1;
            } else {
                to_evaluate_hands += 1;
            }
        }

        let eligible_hands = study_chosen.len() as u64;
        let capped_evaluate_hands = to_evaluate_hands.min(MAX_STUDY_ALL_HANDS as u64);
        let study_all_cost_hands = if eval_left.is_some() {
            capped_evaluate_hands
        } else {
            capped_evaluate_hands.saturating_mul(u64::from(evaluate_price_hands))
        };
        let interval_ms = (60_000u64 / u64::from(rate_per_min)).clamp(150, 5_000);
        let study_all_eta_seconds = (capped_evaluate_hands.saturating_mul(interval_ms) + 999) / 1000;

        let recommended_mode = if mistakes_prev.is_cabinet_owner {
            "mistakes".to_string()
        } else {
            "study_all".to_string()
        };

        let study_warning = if !has_api_key && capped_evaluate_hands > 0 {
            Some("Подключите API-ключ bulochka.gg в Настройках, чтобы оценивать новые раздачи.".to_string())
        } else if capped_evaluate_hands > 0
            && eval_left.is_none()
            && hands_left.is_some_and(|hl| hl < study_all_cost_hands)
        {
            Some(format!(
                "Остаток квоты ({hl} рук) меньше стоимости полного разбора ({study_all_cost_hands} рук) — прогресс остановится при исчерпании квоты.",
                hl = hands_left.unwrap_or(0)
            ))
        } else if eligible_hands == 0 && mistakes_prev.total_scanned > 0 {
            mistakes_prev.warning.clone()
        } else {
            None
        };

        let total_input_hands = if req.hand_uids.is_empty() {
            mistakes_prev.total_scanned
        } else {
            req.hand_uids.len() as u64
        };

        Ok(StudySetPreviewResponse {
            subject_label: mistakes_prev.subject_label,
            hero_player_id: mistakes_prev.hero_player_id,
            hero_nick: mistakes_prev.hero_nick,
            is_cabinet_owner: mistakes_prev.is_cabinet_owner,
            cabinet_school_auto_upload: mistakes_prev.cabinet_school_auto_upload,
            known_cards_pct: mistakes_prev.known_cards_pct,
            recommended_mode,
            total_input_hands,
            eligible_hands,
            mistakes_eligible_hands: mistakes_prev.eligible_mtt_nlh,
            cached_eval_hands,
            to_evaluate_hands,
            capped_evaluate_hands,
            skipped_no_cards: mistakes_prev.skipped_no_cards,
            skipped_non_mtt_or_plo: mistakes_prev.skipped_non_mtt_or_plo,
            skipped_rit: mistakes_prev.skipped_rit,
            skipped_no_decision: mistakes_prev.skipped_no_decision,
            evaluate_price_hands,
            study_all_cost_hands,
            study_all_eta_seconds,
            mistakes_new_to_send: mistakes_prev.new_to_send,
            mistakes_already_sent: mistakes_prev.already_sent,
            mistakes_already_in_cabinet: mistakes_prev.already_in_cabinet,
            mistakes_will_send: mistakes_prev.will_send,
            mistakes_warning: mistakes_prev.warning,
            study_warning,
            coach_mode,
            hands_left,
            eval_left,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Deserialize)]
pub struct StartStudySetRequest {
    #[serde(default)]
    pub name: Option<String>,
    pub mode: String,
    #[serde(default)]
    pub subject: SubjectSpec,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub hand_uids: Vec<u64>,
    #[serde(default)]
    pub focus_street: Option<String>,
    #[serde(default)]
    pub stat_id: Option<String>,
    #[serde(default)]
    pub coach_player_name: Option<String>,
    #[serde(default)]
    pub include_already_sent: bool,
    #[serde(default)]
    pub max_hands: Option<usize>,
    #[serde(default)]
    pub folder: Option<String>,
}

#[derive(Serialize)]
pub struct StartStudySetResponse {
    pub set: BulochkaStudySetRecord,
    #[serde(default)]
    pub uploads: Vec<BulochkaUploadRecord>,
}

pub async fn start_study_set(
    State(state): State<Arc<AppState>>,
    Json(req): Json<StartStudySetRequest>,
) -> ApiResult<Json<StartStudySetResponse>> {
    let mode = req.mode.trim().to_ascii_lowercase();
    if mode != "study_all" && mode != "mistakes" {
        return Err(ApiError::bad_request(
            "mode должен быть 'study_all' или 'mistakes'",
        ));
    }

    let (db_path, db_arc) = state.active_db()?;
    let db_key_str = normalize_study_db_path_key(&db_path);
    let focus_street = normalize_focus_street(req.focus_street.as_deref());
    let stat_id = req.stat_id.as_deref().unwrap_or("").trim().to_string();
    let folder_clean = normalize_study_folder_path(req.folder.as_deref().unwrap_or(""));
    let now = now_unix_secs();
    let seq = STUDY_SET_SEQ.fetch_add(1, Ordering::Relaxed);
    let set_id = format!("study_{now}_{seq}");
    let alias_id = match req.subject {
        SubjectSpec::Alias { alias_id } => Some(alias_id),
        _ => None,
    };

    if mode == "mistakes" {
        let upload_name = req
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let sel = VychitkaSelectionRequest {
            subject: req.subject.clone(),
            filter: req.filter.clone(),
            hand_uids: req.hand_uids.clone(),
            include_already_sent: req.include_already_sent,
            max_hands: req.max_hands,
            upload_name: upload_name.clone(),
            coach_player_name: req.coach_player_name.clone(),
        };
        let (upload_resp, sent_pairs, subject_label) =
            execute_vychitka_upload(&state, &db_arc, &db_path, sel).await?;

        let primary_upload = upload_resp.uploads.first();
        let remote_upload_id = primary_upload
            .map(|u| u.remote_upload_id.clone())
            .unwrap_or_default();
        let hero_player_id = primary_upload.map_or(0, |u| u.hero_player_id);
        let status = primary_upload
            .map(|u| u.status.clone())
            .unwrap_or_else(|| "queued".to_string());
        let set_name = upload_name.unwrap_or_else(|| {
            if !stat_id.is_empty() {
                format!("{stat_id} · {subject_label}")
            } else {
                format!("Ошибки · {subject_label}")
            }
        });
        let total_hands = sent_pairs.len() as u64;
        let rec = BulochkaStudySetRecord {
            set_id: set_id.clone(),
            name: set_name,
            mode: "mistakes".to_string(),
            subject_label,
            hero_player_id,
            alias_id,
            focus_street,
            stat_id,
            remote_upload_id,
            status,
            total_hands,
            done_hands: 0,
            cached_hands: 0,
            failed_hands: 0,
            charged_hands: 0,
            error_text: String::new(),
            created_at: now,
            updated_at: now,
        };
        let hand_rows: Vec<BulochkaStudySetHandRecord> = sent_pairs
            .iter()
            .enumerate()
            .map(|(i, &(hand_uid, pid))| BulochkaStudySetHandRecord {
                set_id: set_id.clone(),
                ord: i as u32,
                hand_uid,
                hero_player_id: pid,
                status: "pending".to_string(),
                error_text: String::new(),
            })
            .collect();

        let state_w = state.clone();
        let db_w = db_arc.clone();
        let rec_w = rec.clone();
        let db_key_w = db_key_str.clone();
        let folder_w = folder_clean.clone();
        tokio::task::spawn_blocking(move || -> ApiResult<()> {
            let global_hand_rows: Vec<BulochkaGlobalStudySetHandRecord> = {
                let db = db_w
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                if !db.is_read_only() {
                    db.upsert_bulochka_study_set(&rec_w)?;
                    db.replace_bulochka_study_set_hands(&rec_w.set_id, &hand_rows)?;
                }
                let include_raw = sent_pairs.len() <= 1_000;
                let mut g_rows = Vec::with_capacity(sent_pairs.len());
                for (i, &(hand_uid, pid)) in sent_pairs.iter().enumerate() {
                    let snap = if include_raw {
                        if let Ok(Some(stored)) = db.get_hand_by_uid(hand_uid) {
                            build_hand_snapshot_from_stored(
                                &stored,
                                pid,
                                None,
                                None,
                                &db_key_w,
                                true,
                                |p| db.player_name_owned(p).map(|(_, n)| n.to_string()),
                            )
                        } else {
                            let hn = db
                                .player_name_owned(pid)
                                .map(|(_, n)| n.to_string())
                                .unwrap_or_default();
                            HandSnapshot {
                                eval_key: compute_global_eval_key(0, "", &hn, &db_key_w, hand_uid, pid),
                                hero_nick: hn,
                                ..Default::default()
                            }
                        }
                    } else if let Ok(Some((ref h, ref players))) = db.get_hand_summary_by_uid(hand_uid) {
                        let hero_rec = select_bulochka_hero_rec(
                            players,
                            (pid > 0).then_some(pid),
                            None,
                            None,
                            |_| None,
                            true,
                        );
                        let hn = hero_rec
                            .and_then(|p| db.player_name_owned(p.player_id).map(|(_, n)| n.to_string()))
                            .or_else(|| db.player_name_owned(pid).map(|(_, n)| n.to_string()))
                            .unwrap_or_else(|| "Hero".to_string());
                        let pos = hero_rec
                            .map(|p| Position::from_u8(canonical_table_position(h, p)).as_str().to_string())
                            .unwrap_or_default();
                        let hc = hero_rec
                            .map(|p| join_cards(&p.hole_cards, p.hole_len as usize))
                            .unwrap_or_default();
                        let bc = join_cards(&h.boards[..5], h.board_lens[0] as usize);
                        let nb = hero_rec.map_or(0.0, |p| (p.net_units as f64) / (h.bb_units.max(1) as f64));
                        HandSnapshot {
                            eval_key: compute_global_eval_key(h.dedup_key, "", &hn, &db_key_w, hand_uid, pid),
                            dedup_key: h.dedup_key,
                            room_hand_id: String::new(),
                            room: Room::from_u8(h.room_id).as_str().to_string(),
                            hero_nick: hn,
                            position: pos,
                            hole_cards: hc,
                            board_cards: bc,
                            timestamp_utc: h.timestamp_utc,
                            net_bb: nb,
                            raw_text: String::new(),
                        }
                    } else {
                        let hn = db
                            .player_name_owned(pid)
                            .map(|(_, n)| n.to_string())
                            .unwrap_or_default();
                        HandSnapshot {
                            eval_key: compute_global_eval_key(0, "", &hn, &db_key_w, hand_uid, pid),
                            hero_nick: hn,
                            ..Default::default()
                        }
                    };
                    g_rows.push(BulochkaGlobalStudySetHandRecord {
                        set_id: rec_w.set_id.clone(),
                        ord: i as u32,
                        eval_key: snap.eval_key,
                        hand_uid,
                        hero_player_id: pid,
                        dedup_key: snap.dedup_key,
                        room_hand_id: snap.room_hand_id,
                        room: snap.room,
                        hero_nick: snap.hero_nick,
                        position: snap.position,
                        hole_cards: snap.hole_cards,
                        board_cards: snap.board_cards,
                        timestamp_utc: snap.timestamp_utc,
                        net_bb: snap.net_bb,
                        raw_text: snap.raw_text,
                        status: "pending".to_string(),
                        error_text: String::new(),
                    });
                }
                g_rows
            };
            let mut store = state_w
                .bulochka_cabinet
                .lock()
                .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
            store.upsert_global_study_set(&rec_w, &db_key_w)?;
            store.replace_global_study_set_hands(&rec_w.set_id, &global_hand_rows)?;
            if !folder_w.is_empty() {
                let _ = store.set_study_set_folder(&rec_w.set_id, &folder_w);
            }
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

        if let Ok(local_cfg) = read_local_config(&state) {
            if let Some(api_key) = local_cfg.api_key {
                let st_push = state.clone();
                let bu_push = local_cfg.base_url;
                let sid_push = set_id.clone();
                tokio::spawn(async move {
                    let _ = push_study_set_to_cloud(st_push, bu_push, api_key, sid_push, true).await;
                });
            }
        }

        return Ok(Json(StartStudySetResponse {
            set: rec,
            uploads: upload_resp.uploads,
        }));
    }

    // `mode == "study_all"`
    let local = read_local_config(&state)?;
    let api_key = local
        .api_key
        .ok_or_else(|| ApiError::bad_request("Сначала подключите API-ключ bulochka.gg в Настройках"))?;
    let acc_opt = get_cached_or_fetch_account(&state, &local.base_url, Some(&api_key)).await;
    let rate_per_min = acc_opt
        .as_ref()
        .map(|a| a.limits.evaluate_rate_per_minute.max(1))
        .unwrap_or(12);

    let limit = req.max_hands.unwrap_or(MAX_STUDY_ALL_HANDS).clamp(1, MAX_STUDY_ALL_HANDS);
    let state_cl = state.clone();
    let db_cl = db_arc.clone();
    let set_id_cl = set_id.clone();
    let focus_cl = focus_street.clone();
    let stat_cl = stat_id.clone();
    let db_key_cl = db_key_str.clone();
    let folder_w = folder_clean.clone();
    let name_opt = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let (rec, pending_pairs) = tokio::task::spawn_blocking(
        move || -> ApiResult<(BulochkaStudySetRecord, Vec<(u64, u64, String)>)> {
            let (prev, chosen, local_evals, snaps, snap_ctx) = {
                let db = db_cl
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                let study_sel = VychitkaSelectionRequest {
                    subject: req.subject,
                    filter: req.filter,
                    hand_uids: req.hand_uids,
                    include_already_sent: true,
                    max_hands: Some(limit),
                    upload_name: None,
                    coach_player_name: req.coach_player_name,
                };
                let (prev, mut chosen) =
                    scan_vychitka_candidates(&state_cl, &db, &study_sel, true, &|| false)?;
                chosen.truncate(limit);
                if chosen.is_empty() {
                    return Err(ApiError::bad_request(
                        prev.warning
                            .unwrap_or_else(|| "Нет подходящих NLH раздач (MTT или без-анте кеш 2–6max) с известными картами".to_string()),
                    ));
                }

                let uids: Vec<u64> = chosen.iter().map(|(u, _)| *u).collect();
                let pids_opt =
                    (!prev.hero_player_ids.is_empty()).then_some(prev.hero_player_ids.as_slice());
                let local_evals = db.get_bulochka_hand_evals_all_for_uids(&uids, pids_opt)?;

                let mut snaps: Vec<HandSnapshot> = Vec::with_capacity(chosen.len());
                let mut snap_ctx: Vec<(bool, Vec<String>)> = Vec::with_capacity(chosen.len());
                for &(uid, pid) in &chosen {
                    let parsed_hid = local_evals
                        .get(&uid)
                        .and_then(|v| {
                            v.iter()
                                .filter(|e| pid == 0 || e.hero_player_id == pid || e.hero_player_id == 0)
                                .max_by_key(|e| (u8::from(e.hero_player_id == pid), e.updated_at))
                        })
                        .and_then(|e| serde_json::from_str::<BulochkaEvalPayload>(&e.payload_json).ok())
                        .map(|p| p.hand_id);
                    let mut is_hero_seat = false;
                    let mut other_nicks = Vec::new();
                    let snap = if let Ok(Some(stored)) = db.get_hand_by_uid(uid) {
                        is_hero_seat = pid > 0
                            && stored.players.iter().any(|p| {
                                p.player_id == pid
                                    && (p.preflop_flags & pd_model::pf_flags::IS_HERO) != 0
                            });
                        let hero_nick_opt = (pid > 0)
                            .then(|| db.player_name_owned(pid).map(|(_, n)| n.to_string()))
                            .flatten();
                        other_nicks = collect_other_seat_nicks(
                            &stored.players,
                            pid,
                            hero_nick_opt.as_deref(),
                            |p| db.player_name_owned(p).map(|(_, n)| n.to_string()),
                        );
                        build_hand_snapshot_from_stored(
                            &stored,
                            pid,
                            None,
                            parsed_hid.as_deref(),
                            &db_key_cl,
                            true,
                            |p| db.player_name_owned(p).map(|(_, n)| n.to_string()),
                        )
                    } else {
                        let hn = db
                            .player_name_owned(pid)
                            .map(|(_, n)| n.to_string())
                            .unwrap_or_default();
                        let rid = parsed_hid.unwrap_or_default();
                        HandSnapshot {
                            eval_key: compute_global_eval_key(0, &rid, &hn, &db_key_cl, uid, pid),
                            room_hand_id: rid,
                            hero_nick: hn,
                            ..Default::default()
                        }
                    };
                    let allow_alias = is_hero_seat
                        || snap.hero_nick.trim().eq_ignore_ascii_case("Hero");
                    snap_ctx.push((allow_alias, other_nicks));
                    snaps.push(snap);
                }
                (prev, chosen, local_evals, snaps, snap_ctx)
            };

            let mut cached_flags: Vec<bool> = vec![false; chosen.len()];
            let mut mirror_global_evals: Vec<BulochkaGlobalEvalRecord> = Vec::new();
            let mut mirror_local_evals: Vec<BulochkaHandEvalRecord> = Vec::new();
            {
                let store = state_cl
                    .bulochka_cabinet
                    .lock()
                    .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
                for (idx, &(uid, pid)) in chosen.iter().enumerate() {
                    let snap = &snaps[idx];
                    let (allow_alias, ref other_nicks) = snap_ctx[idx];
                    let hero_nick_opt = clean_opt_nonempty_str(Some(&snap.hero_nick));
                    if let Some(local_ev) = pick_best_local_study_eval(
                        local_evals.get(&uid).map(|v| v.as_slice()).unwrap_or(&[]),
                        pid,
                        hero_nick_opt.as_deref(),
                        allow_alias,
                        other_nicks,
                    ) {
                        cached_flags[idx] = true;
                        mirror_global_evals.push(build_global_eval_record(
                            local_ev,
                            snap,
                            &db_key_cl,
                        ));
                    } else if snap.dedup_key != 0 {
                        if let Some(g_ev) = select_best_global_hand_eval_for_hero(
                            &store,
                            snap.dedup_key,
                            hero_nick_opt.as_deref(),
                            allow_alias,
                            other_nicks,
                            true,
                        )
                        .filter(|r| {
                            extract_payload_model_ver(&r.payload_json) >= TARGET_BULOCHKA_MODEL_VER
                        })
                        {
                            cached_flags[idx] = true;
                            mirror_local_evals.push(global_eval_to_local_record(&g_ev, uid, pid));
                        }
                    }
                }
            }

            let mut local_hand_rows: Vec<BulochkaStudySetHandRecord> = Vec::with_capacity(chosen.len());
            let mut global_hand_rows: Vec<BulochkaGlobalStudySetHandRecord> =
                Vec::with_capacity(chosen.len());
            let mut pending: Vec<(u64, u64, String)> = Vec::new();
            let mut cached_cnt = 0u64;
            for (idx, &(uid, pid)) in chosen.iter().enumerate() {
                let snap = &snaps[idx];
                let is_cached = cached_flags[idx];
                if is_cached {
                    cached_cnt += 1;
                } else {
                    pending.push((uid, pid, snap.eval_key.clone()));
                }
                let st_str = if is_cached {
                    "cached".to_string()
                } else {
                    "pending".to_string()
                };
                local_hand_rows.push(BulochkaStudySetHandRecord {
                    set_id: set_id_cl.clone(),
                    ord: idx as u32,
                    hand_uid: uid,
                    hero_player_id: pid,
                    status: st_str.clone(),
                    error_text: String::new(),
                });
                global_hand_rows.push(BulochkaGlobalStudySetHandRecord {
                    set_id: set_id_cl.clone(),
                    ord: idx as u32,
                    eval_key: snap.eval_key.clone(),
                    hand_uid: uid,
                    hero_player_id: pid,
                    dedup_key: snap.dedup_key,
                    room_hand_id: snap.room_hand_id.clone(),
                    room: snap.room.clone(),
                    hero_nick: snap.hero_nick.clone(),
                    position: snap.position.clone(),
                    hole_cards: snap.hole_cards.clone(),
                    board_cards: snap.board_cards.clone(),
                    timestamp_utc: snap.timestamp_utc,
                    net_bb: snap.net_bb,
                    raw_text: snap.raw_text.clone(),
                    status: st_str,
                    error_text: String::new(),
                });
            }

            let default_name = if !focus_cl.is_empty() {
                format!("{} · {}", prev.subject_label, focus_cl.to_uppercase())
            } else {
                format!("Изучение спота · {}", prev.subject_label)
            };
            let rec = BulochkaStudySetRecord {
                set_id: set_id_cl.clone(),
                name: name_opt.unwrap_or(default_name),
                mode: "study_all".to_string(),
                subject_label: prev.subject_label,
                hero_player_id: prev.hero_player_id.unwrap_or(0),
                alias_id,
                focus_street: focus_cl,
                stat_id: stat_cl,
                remote_upload_id: String::new(),
                status: if pending.is_empty() {
                    "done".to_string()
                } else {
                    "running".to_string()
                },
                total_hands: chosen.len() as u64,
                done_hands: cached_cnt,
                cached_hands: cached_cnt,
                failed_hands: 0,
                charged_hands: 0,
                error_text: String::new(),
                created_at: now,
                updated_at: now,
            };

            {
                let mut store = state_cl
                    .bulochka_cabinet
                    .lock()
                    .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
                if !mirror_global_evals.is_empty() {
                    let _ = store.upsert_global_hand_evals(&mirror_global_evals);
                }
                store.upsert_global_study_set(&rec, &db_key_cl)?;
                store.replace_global_study_set_hands(&set_id_cl, &global_hand_rows)?;
                if !folder_w.is_empty() {
                    let _ = store.set_study_set_folder(&set_id_cl, &folder_w);
                }
            }

            if let Ok(db) = db_cl.read() {
                if !db.is_read_only() {
                    for ev in &mirror_local_evals {
                        let _ = db.upsert_bulochka_hand_eval(ev);
                    }
                    let _ = db.upsert_bulochka_study_set(&rec);
                    let _ = db.replace_bulochka_study_set_hands(&set_id_cl, &local_hand_rows);
                }
            }

            Ok((rec, pending))
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let base_url_init = local.base_url.clone();
    let api_key_init = api_key.clone();
    let set_id_init = set_id.clone();
    let state_init = state.clone();
    if pending_pairs.is_empty() {
        tokio::spawn(async move {
            let _ = push_study_set_to_cloud(state_init, base_url_init, api_key_init, set_id_init, true).await;
        });
    } else {
        tokio::spawn(async move {
            let _ = push_study_set_to_cloud(state_init, base_url_init, api_key_init, set_id_init, true).await;
        });

        let cancel_flag = Arc::new(AtomicBool::new(false));
        if let Ok(mut m) = state.active_study_cancels.lock() {
            m.insert(set_id.clone(), cancel_flag.clone());
        }

        let state_bg = state.clone();
        let db_bg = db_arc.clone();
        let base_url_bg = local.base_url.clone();
        let db_key_bg = db_key_str.clone();
        let mut cur_rec = rec.clone();
        let pacing_ms = if base_url_bg.contains("127.0.0.1") || base_url_bg.contains("localhost") {
            10u64
        } else {
            (60_000u64 / u64::from(rate_per_min)).clamp(150, 5_000)
        };

        tokio::spawn(async move {
            let mut aborted_by_cancel = false;
            let mut aborted_by_quota = false;

            for (idx, (hand_uid, hero_pid, eval_key)) in pending_pairs.into_iter().enumerate() {
                if cancel_flag.load(Ordering::Relaxed) {
                    aborted_by_cancel = true;
                    break;
                }
                if idx > 0 {
                    tokio::time::sleep(Duration::from_millis(pacing_ms)).await;
                    if cancel_flag.load(Ordering::Relaxed) {
                        aborted_by_cancel = true;
                        break;
                    }
                }

                let mut attempt_res = evaluate_hand_remote_and_save(
                    &state_bg,
                    &db_bg,
                    &base_url_bg,
                    &api_key,
                    hand_uid,
                    Some(hero_pid),
                    alias_id,
                    false,
                )
                .await;

                if let Err(ref fail) = attempt_res {
                    if let Some(wait_s) = fail.retry_after_s {
                        let clamped = wait_s.clamp(1, 30);
                        for _ in 0..(clamped * 5) {
                            if cancel_flag.load(Ordering::Relaxed) {
                                aborted_by_cancel = true;
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                        if aborted_by_cancel {
                            break;
                        }
                        attempt_res = evaluate_hand_remote_and_save(
                            &state_bg,
                            &db_bg,
                            &base_url_bg,
                            &api_key,
                            hand_uid,
                            Some(hero_pid),
                            alias_id,
                            false,
                        )
                        .await;
                    }
                }

                let (hand_status, hand_err) = match attempt_res {
                    Ok(ok_resp) => {
                        cur_rec.done_hands = cur_rec.done_hands.saturating_add(1);
                        if ok_resp.cached_locally {
                            cur_rec.cached_hands = cur_rec.cached_hands.saturating_add(1);
                            ("cached".to_string(), String::new())
                        } else {
                            cur_rec.charged_hands =
                                cur_rec.charged_hands.saturating_add(ok_resp.charged);
                            ("done".to_string(), String::new())
                        }
                    }
                    Err(fail) => {
                        cur_rec.failed_hands = cur_rec.failed_hands.saturating_add(1);
                        if fail.quota_exhausted {
                            aborted_by_quota = true;
                            cur_rec.status = "error".to_string();
                            cur_rec.error_text = fail.api.message.clone();
                        }
                        ("error".to_string(), fail.api.message)
                    }
                };
                cur_rec.updated_at = now_unix_secs();

                let st_u = state_bg.clone();
                let db_u = db_bg.clone();
                let sid_u = cur_rec.set_id.clone();
                let ek_u = eval_key.clone();
                let db_key_u = db_key_bg.clone();
                let mut rec_snap = cur_rec.clone();
                let exists = tokio::task::spawn_blocking(move || -> bool {
                    let global_exists = {
                        let Ok(store) = st_u.bulochka_cabinet.lock() else {
                            return false;
                        };
                        if store.get_global_study_set(&sid_u).ok().flatten().is_none() {
                            false
                        } else {
                            let _ = store.update_global_study_set_hand(
                                &sid_u,
                                &ek_u,
                                &hand_status,
                                &hand_err,
                            );
                            if !aborted_by_quota && rec_snap.status == "running" {
                                rec_snap.updated_at = now_unix_secs();
                            }
                            let _ = store.upsert_global_study_set(&rec_snap, &db_key_u);
                            true
                        }
                    };
                    if !global_exists {
                        return false;
                    }
                    if let Ok(db) = db_u.read() {
                        if !db.is_read_only() && db.get_bulochka_study_set(&sid_u).ok().flatten().is_some() {
                            let _ = db.update_bulochka_study_set_hand(
                                &sid_u,
                                hand_uid,
                                &hand_status,
                                &hand_err,
                            );
                            let _ = db.upsert_bulochka_study_set(&rec_snap);
                        }
                    }
                    true
                })
                .await
                .unwrap_or(false);

                if !exists {
                    aborted_by_cancel = true;
                    break;
                }
                if aborted_by_quota {
                    break;
                }
            }

            if !aborted_by_quota {
                cur_rec.status = if aborted_by_cancel || cancel_flag.load(Ordering::Relaxed) {
                    "cancelled".to_string()
                } else if cur_rec.done_hands == 0 && cur_rec.failed_hands > 0 {
                    "error".to_string()
                } else {
                    "done".to_string()
                };
                cur_rec.updated_at = now_unix_secs();
                let st_f = state_bg.clone();
                let db_f = db_bg.clone();
                let sid_f = cur_rec.set_id.clone();
                let rec_f = cur_rec.clone();
                let db_key_f = db_key_bg.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(store) = st_f.bulochka_cabinet.lock() {
                        if store.get_global_study_set(&sid_f).ok().flatten().is_some() {
                            let _ = store.upsert_global_study_set(&rec_f, &db_key_f);
                        }
                    }
                    if let Ok(db) = db_f.read() {
                        if !db.is_read_only() && db.get_bulochka_study_set(&sid_f).ok().flatten().is_some() {
                            let _ = db.upsert_bulochka_study_set(&rec_f);
                        }
                    }
                })
                .await;
            }

            if let Ok(mut m) = state_bg.active_study_cancels.lock() {
                m.remove(&cur_rec.set_id);
            }
            let _ = push_study_set_to_cloud(
                state_bg,
                base_url_bg,
                api_key,
                cur_rec.set_id,
                true,
            )
            .await;
        });
    }

    Ok(Json(StartStudySetResponse {
        set: rec,
        uploads: Vec::new(),
    }))
}

#[derive(Serialize)]
pub struct StudySetListItemDto {
    #[serde(flatten)]
    pub set: BulochkaStudySetRecord,
    pub folder: String,
}

#[derive(Serialize)]
pub struct ListStudySetsResponse {
    pub sets: Vec<StudySetListItemDto>,
    pub folders: Vec<String>,
}

pub async fn list_study_sets(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<ListStudySetsResponse>> {
    let state_cl = state.clone();
    let (sets, folders) =
        tokio::task::spawn_blocking(move || -> ApiResult<(Vec<StudySetListItemDto>, Vec<String>)> {
            ensure_all_known_study_dbs_migrated(&state_cl);
            let store = state_cl
                .bulochka_cabinet
                .lock()
                .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
            let raw_sets = store.list_global_study_sets(0)?;
            let mut folder_map = store.list_study_set_folders_map()?;
            let folders = store.list_study_folders()?;
            let sets = raw_sets
                .into_iter()
                .map(|set| {
                    let folder = folder_map.remove(&set.set_id).unwrap_or_default();
                    StudySetListItemDto { set, folder }
                })
                .collect();
            Ok((sets, folders))
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(ListStudySetsResponse { sets, folders }))
}

#[derive(Deserialize, Default)]
pub struct StudySetDetailQuery {
    #[serde(default)]
    pub hero_player_id: Option<u64>,
    #[serde(default)]
    pub alias_id: Option<i64>,
    #[serde(default)]
    pub hero_nick: Option<String>,
}

#[derive(Serialize)]
pub struct StudySetActionFreqDto {
    pub action: String,
    pub mean_pct: f64,
    pub sum_pct: f64,
}

#[derive(Serialize)]
pub struct StudySetSummaryDto {
    pub total_hands: u64,
    pub evaluated_hands: u64,
    pub ok_hands: u64,
    pub zone_10_20_hands: u64,
    pub zone_lt10_hands: u64,
    pub failed_hands: u64,
    pub pending_hands: u64,
    pub focus_street: String,
    pub target_street_decisions: u64,
    pub fallback_all_street_decisions: u64,
    pub decision_samples: u64,
    pub action_frequencies: Vec<StudySetActionFreqDto>,
    pub avg_raise_size_pot_pct: Option<f64>,
    pub raise_size_samples: u64,
    pub consensus_breakdown: Vec<TopicCountDto>,
    pub model_names: Vec<String>,
}

#[derive(Serialize)]
pub struct StudySetHandItemDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eval_key: Option<String>,
    pub ord: u32,
    pub hand_uid: u64,
    pub hero_player_id: u64,
    pub status: String,
    pub error_text: String,
    pub hero_name: String,
    pub position: String,
    pub hole_cards: Vec<String>,
    pub board_cards: Vec<String>,
    pub net_bb: f64,
    pub timestamp_utc: i64,
    pub worst_zone: String,
    pub primary_topic: String,
    pub primary_street: String,
    pub focus_street_matched: bool,
    pub focus_dec_index: u32,
    pub focus_hero_action: String,
    pub focus_models_consensus: String,
    pub focus_hero_prob: f64,
    pub pot_bb: f64,
    pub reviewed: bool,
    pub starred: bool,
    #[serde(default)]
    pub has_ask: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stakes: Option<String>,
    pub eval: Option<BulochkaEvalPayload>,
}

#[derive(Serialize)]
pub struct StudySetDetailResponse {
    pub set: BulochkaStudySetRecord,
    pub folder: String,
    pub summary: StudySetSummaryDto,
    pub items: Vec<StudySetHandItemDto>,
}

struct GlobalStudyItemRow {
    ord: u32,
    eval_key: String,
    dedup_key: u64,
    room_hand_id: String,
    hand_uid: u64,
    hero_player_id: u64,
    status: String,
    error_text: String,
    hero_name: String,
    position: String,
    hole_cards: String,
    board_cards: String,
    net_bb: f64,
    timestamp_utc: i64,
    eval_meta: Option<BulochkaGlobalEvalRecord>,
}

pub async fn get_study_set_detail(
    State(state): State<Arc<AppState>>,
    AxumPath(set_id): AxumPath<String>,
    Query(q): Query<StudySetDetailQuery>,
) -> ApiResult<Json<StudySetDetailResponse>> {
    // Recover stale active `mistakes` uploads (e.g. after app restart lost in-memory poller).
    if set_id != SINGLE_EVALS_SET_ID {
        let stale_upload = {
            state
                .bulochka_cabinet
                .lock()
                .ok()
                .and_then(|store| store.get_global_study_set(&set_id).ok().flatten())
                .and_then(|(set_rec, _)| {
                    let age_s = now_unix_secs().saturating_sub(set_rec.updated_at);
                    if set_rec.mode == "mistakes"
                        && is_active_upload_status(&set_rec.status)
                        && !set_rec.remote_upload_id.trim().is_empty()
                        && age_s >= 12
                    {
                        Some(set_rec.remote_upload_id)
                    } else {
                        None
                    }
                })
        };
        if let Some(remote_id) = stale_upload {
            let sync_allowed = {
                let lock = LAST_STUDY_UPLOAD_SYNC
                    .get_or_init(|| std::sync::Mutex::new(HashMap::new()));
                if let Ok(mut guard) = lock.lock() {
                    let now_inst = std::time::Instant::now();
                    let ok = guard
                        .get(&remote_id)
                        .map_or(true, |prev| now_inst.duration_since(*prev).as_secs() >= 8);
                    if ok {
                        guard.insert(remote_id.clone(), now_inst);
                    }
                    ok
                } else {
                    false
                }
            };
            if sync_allowed {
                if let (Some((_, db_arc)), Ok(local)) =
                    (active_db_opt(&state), read_local_config(&state))
                {
                    if let Some(api_key) = local.api_key {
                        let _ = sync_single_upload_inner(
                            &state,
                            &db_arc,
                            &local.base_url,
                            &api_key,
                            &remote_id,
                            None,
                        )
                        .await;
                    }
                }
            }
        }
    }

    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<StudySetDetailResponse> {
        ensure_all_known_study_dbs_migrated(&state_cl);
        ensure_all_known_db_asks_migrated(&state_cl);
        let scope_key_opt = cabinet_scope_key_from_state(&state_cl, None).ok().flatten();

        // Optional backwards-compatible pid/alias -> `(room, nick)` resolution ONLY when an explicit filter is passed.
        // Never widen an unresolved explicit filter back into `None` ("all players").
        let explicit_hero_scopes: Option<Vec<(Option<String>, String)>> = if let Some(ref nick) = q
            .hero_nick
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(vec![(None, nick.to_string())])
        } else if q.alias_id.is_some() || q.hero_player_id.is_some() {
            if let Some((_, db_arc)) = active_db_opt(&state_cl) {
                if let Ok(db) = db_arc.read() {
                    if let Some(aid) = q.alias_id {
                        if let Ok((pids, _, _)) =
                            resolve_hero_pids(&state_cl, &db, &SubjectSpec::Alias { alias_id: aid })
                        {
                            let scopes: Vec<(Option<String>, String)> = pids
                                .into_iter()
                                .filter_map(|p| {
                                    db.player_name_owned(p).map(|(rm, n)| {
                                        let rm_opt = (rm != Room::Unknown)
                                            .then(|| rm.as_str().to_string());
                                        (rm_opt, n)
                                    })
                                })
                                .collect();
                            Some(scopes)
                        } else {
                            Some(Vec::new())
                        }
                    } else if let Some(pid) = q.hero_player_id {
                        let scopes = db
                            .player_name_owned(pid)
                            .map(|(rm, n)| {
                                let rm_opt =
                                    (rm != Room::Unknown).then(|| rm.as_str().to_string());
                                vec![(rm_opt, n)]
                            })
                            .unwrap_or_default();
                        Some(scopes)
                    } else {
                        Some(Vec::new())
                    }
                } else {
                    Some(Vec::new())
                }
            } else {
                Some(Vec::new())
            }
        } else {
            None
        };

        let (set_rec, set_folder, item_rows, ask_presence): (BulochkaStudySetRecord, String, Vec<GlobalStudyItemRow>, AskPresenceSet) = {
            let store = state_cl
                .bulochka_cabinet
                .lock()
                .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
            let ask_presence = store.load_ask_presence().unwrap_or_default();
            if set_id == SINGLE_EVALS_SET_ID {
                let (evals, total_matched) =
                    store.list_global_single_eval_hands_scoped(explicit_hero_scopes.as_deref(), 500)?;
                let now = now_unix_secs();
                let subj_label = match &explicit_hero_scopes {
                    Some(scopes) if !scopes.is_empty() => scopes
                        .iter()
                        .map(|(rm, n)| match rm {
                            Some(r) => format!("{n} ({r})"),
                            None => n.clone(),
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                    Some(_) => "Совпадений не найдено".to_string(),
                    None => "Все одиночные /evaluate".to_string(),
                };
                let synth = BulochkaStudySetRecord {
                    set_id: SINGLE_EVALS_SET_ID.to_string(),
                    name: "Одиночные разборы".to_string(),
                    mode: "study_all".to_string(),
                    subject_label: subj_label,
                    hero_player_id: q.hero_player_id.unwrap_or(0),
                    alias_id: q.alias_id,
                    focus_street: String::new(),
                    stat_id: String::new(),
                    remote_upload_id: String::new(),
                    status: "done".to_string(),
                    total_hands: total_matched,
                    done_hands: total_matched,
                    cached_hands: total_matched,
                    failed_hands: 0,
                    charged_hands: 0,
                    error_text: String::new(),
                    created_at: evals.last().map_or(now, |r| r.updated_at),
                    updated_at: evals.first().map_or(now, |r| r.updated_at),
                };
                let rows = evals
                    .into_iter()
                    .enumerate()
                    .map(|(idx, ev)| {
                        let hn = if ev.hero_nick.trim().is_empty() {
                            "Hero".to_string()
                        } else {
                            ev.hero_nick.clone()
                        };
                        let ts = if ev.timestamp_utc > 0 {
                            ev.timestamp_utc
                        } else {
                            ev.updated_at
                        };
                        GlobalStudyItemRow {
                            ord: idx as u32,
                            eval_key: ev.eval_key.clone(),
                            dedup_key: ev.dedup_key,
                            room_hand_id: ev.room_hand_id.clone(),
                            hand_uid: ev.source_hand_uid,
                            hero_player_id: ev.source_hero_pid,
                            status: "done".to_string(),
                            error_text: String::new(),
                            hero_name: hn,
                            position: ev.position.clone(),
                            hole_cards: ev.hole_cards.clone(),
                            board_cards: ev.board_cards.clone(),
                            net_bb: ev.net_bb,
                            timestamp_utc: ts,
                            eval_meta: Some(ev),
                        }
                    })
                    .collect();
                (synth, String::new(), rows, ask_presence)
            } else {
                let (set_rec, _source_db) = store
                    .get_global_study_set(&set_id)?
                    .ok_or_else(|| ApiError::not_found(format!("study set {set_id} not found")))?;
                let set_folder = store
                    .list_study_set_folders_map()
                    .ok()
                    .and_then(|mut m| m.remove(&set_id))
                    .unwrap_or_default();
                let hand_rows = store.list_global_study_set_hands(&set_id)?;
                let keys: Vec<String> = hand_rows.iter().map(|h| h.eval_key.clone()).collect();
                let evals_by_key = store.get_global_hand_evals_by_keys(&keys)?;
                let is_mistakes_mode = set_rec.mode == "mistakes";
                let mut rows = Vec::with_capacity(hand_rows.len());
                for hr in hand_rows {
                    let mut ev_opt = evals_by_key.get(&hr.eval_key).cloned();
                    if ev_opt.is_none() && hr.dedup_key != 0 {
                        let hn_opt = (!hr.hero_nick.trim().is_empty()).then_some(hr.hero_nick.as_str());
                        ev_opt = store
                            .find_global_hand_eval_by_dedup(hr.dedup_key, hn_opt, false)
                            .ok()
                            .flatten();
                    }
                    if ev_opt.is_none() && is_mistakes_mode {
                        if let Some(ref sk) = scope_key_opt {
                            let fallback_rid = if !hr.room_hand_id.is_empty() {
                                Some(hr.room_hand_id.clone())
                            } else if hr.hand_uid > 0 {
                                Some(hr.hand_uid.to_string())
                            } else {
                                None
                            };
                            let hn_opt = (!hr.hero_nick.trim().is_empty()).then_some(hr.hero_nick.as_str());
                            let cab_allow_alias =
                                hn_opt.is_none() || hr.hero_nick.trim().eq_ignore_ascii_case("Hero");
                            let cab_dks = collect_candidate_dedups(
                                hr.dedup_key,
                                (!hr.room.trim().is_empty()).then_some(hr.room.as_str()),
                                fallback_rid.as_deref(),
                            );
                            let cab_rids: Vec<String> = fallback_rid.into_iter().collect();
                            if let Ok(Some(cab)) = store.find_cabinet_mistake_for_local_hand(
                                sk,
                                &cab_dks,
                                &cab_rids,
                                hn_opt,
                                cab_allow_alias,
                                &[],
                            ) {
                                ev_opt = Some(BulochkaGlobalEvalRecord {
                                    eval_key: hr.eval_key.clone(),
                                    dedup_key: if hr.dedup_key != 0 { hr.dedup_key } else { cab.dedup_key },
                                    room_hand_id: if !hr.room_hand_id.is_empty() { hr.room_hand_id.clone() } else { cab.room_hand_id },
                                    room: if !hr.room.is_empty() { hr.room.clone() } else { cab.room },
                                    hero_nick: if !hr.hero_nick.is_empty() { hr.hero_nick.clone() } else { cab.hero_nick },
                                    position: if !hr.position.is_empty() { hr.position.clone() } else { cab.position },
                                    hole_cards: if !hr.hole_cards.is_empty() { hr.hole_cards.clone() } else { cab.hole_cards },
                                    board_cards: if !hr.board_cards.is_empty() { hr.board_cards.clone() } else { cab.board_cards },
                                    timestamp_utc: if hr.timestamp_utc > 0 { hr.timestamp_utc } else { cab.timestamp_utc },
                                    net_bb: if hr.timestamp_utc > 0 { hr.net_bb } else { cab.net_bb },
                                    source: "vychitka".to_string(),
                                    worst_zone: cab.worst_zone,
                                    primary_topic: cab.primary_topic,
                                    primary_street: cab.primary_street,
                                    hero_dec_index: cab.hero_dec_index,
                                    min_hero_prob: cab.min_hero_prob,
                                    reviewed: cab.reviewed,
                                    starred: cab.starred,
                                    payload_json: cab.payload_json,
                                    raw_text: if !hr.raw_text.is_empty() { hr.raw_text.clone() } else { cab.raw_text },
                                    source_db_path: String::new(),
                                    source_hand_uid: hr.hand_uid,
                                    source_hero_pid: hr.hero_player_id,
                                    updated_at: cab.updated_at,
                                });
                            }
                        }
                    }

                    let hero_name = if !hr.hero_nick.trim().is_empty() {
                        hr.hero_nick.clone()
                    } else if let Some(ref e) = ev_opt {
                        if !e.hero_nick.trim().is_empty() {
                            e.hero_nick.clone()
                        } else {
                            "Hero".to_string()
                        }
                    } else {
                        "Hero".to_string()
                    };
                    let ts = if hr.timestamp_utc > 0 {
                        hr.timestamp_utc
                    } else if let Some(ref e) = ev_opt {
                        e.timestamp_utc.max(e.updated_at)
                    } else {
                        set_rec.updated_at
                    };
                    let eff_dk = if hr.dedup_key != 0 {
                        hr.dedup_key
                    } else {
                        ev_opt.as_ref().map_or(0, |e| e.dedup_key)
                    };
                    let eff_rid = if !hr.room_hand_id.trim().is_empty() {
                        hr.room_hand_id.clone()
                    } else {
                        ev_opt.as_ref().map_or_else(String::new, |e| e.room_hand_id.clone())
                    };
                    rows.push(GlobalStudyItemRow {
                        ord: hr.ord,
                        eval_key: hr.eval_key,
                        dedup_key: eff_dk,
                        room_hand_id: eff_rid,
                        hand_uid: hr.hand_uid,
                        hero_player_id: hr.hero_player_id,
                        status: hr.status,
                        error_text: hr.error_text,
                        hero_name,
                        position: if !hr.position.is_empty() {
                            hr.position
                        } else {
                            ev_opt.as_ref().map_or_else(String::new, |e| e.position.clone())
                        },
                        hole_cards: if !hr.hole_cards.is_empty() {
                            hr.hole_cards
                        } else {
                            ev_opt.as_ref().map_or_else(String::new, |e| e.hole_cards.clone())
                        },
                        board_cards: if !hr.board_cards.is_empty() {
                            hr.board_cards
                        } else {
                            ev_opt.as_ref().map_or_else(String::new, |e| e.board_cards.clone())
                        },
                        net_bb: if hr.timestamp_utc > 0 {
                            hr.net_bb
                        } else {
                            ev_opt.as_ref().map_or(0.0, |e| e.net_bb)
                        },
                        timestamp_utc: ts,
                        eval_meta: ev_opt,
                    });
                }
                (set_rec, set_folder, rows, ask_presence)
            }
        };

        let is_mistakes_mode = set_rec.mode == "mistakes";
        let set_is_done = set_rec.status == "done";
        let focus_street = normalize_focus_street(Some(&set_rec.focus_street));
        let mut items: Vec<StudySetHandItemDto> = Vec::with_capacity(item_rows.len());
        let mut evaluated_hands = 0u64;
        let mut ok_hands = 0u64;
        let mut zone_10_20_hands = 0u64;
        let mut zone_lt10_hands = 0u64;
        let mut failed_hands = 0u64;
        let mut pending_hands = 0u64;

        let mut target_street_decisions = 0u64;
        let mut all_street_decisions = 0u64;

        for row in item_rows {
            let eval_opt = row.eval_meta;
            let (parsed_eval, worst_zone, primary_topic, primary_street, reviewed, starred) =
                if let Some(ref rec) = eval_opt {
                    let mut p = serde_json::from_str::<BulochkaEvalPayload>(&rec.payload_json).ok();
                    if let Some(ref mut payload) = p {
                        normalize_and_sort_eval_decisions(&mut payload.decisions);
                    }
                    (
                        p,
                        rec.worst_zone.clone(),
                        rec.primary_topic.clone(),
                        rec.primary_street.clone(),
                        rec.reviewed,
                        rec.starred,
                    )
                } else {
                    (None, String::new(), String::new(), String::new(), false, false)
                };

            let hole_cards: Vec<String> = row
                .hole_cards
                .split_whitespace()
                .map(String::from)
                .collect();
            let board_cards: Vec<String> = row
                .board_cards
                .split_whitespace()
                .map(String::from)
                .collect();

            let mut item_status = row.status;
            let mut item_worst_zone = worst_zone;
            let (focus_street_matched, focus_dec_index, focus_hero_action, focus_models_consensus, focus_hero_prob, pot_bb) =
                if let Some(ref payload) = parsed_eval {
                    evaluated_hands += 1;
                    match item_worst_zone.as_str() {
                        "<10%" => zone_lt10_hands += 1,
                        "10-20%" => zone_10_20_hands += 1,
                        _ => ok_hands += 1,
                    }
                    for d in &payload.decisions {
                        if !d.models.is_empty() {
                            all_street_decisions += 1;
                            if !focus_street.is_empty() && d.street.eq_ignore_ascii_case(&focus_street) {
                                target_street_decisions += 1;
                            }
                        }
                    }
                    let target_dec = if !focus_street.is_empty() {
                        payload
                            .decisions
                            .iter()
                            .find(|d| d.street.eq_ignore_ascii_case(&focus_street))
                    } else {
                        None
                    };
                    let matched = target_dec.is_some();
                    let focus_dec = target_dec
                        .or_else(|| {
                            payload
                                .decisions
                                .iter()
                                .find(|d| d.zone == item_worst_zone)
                        })
                        .or_else(|| payload.decisions.first());
                    let dec_idx = focus_dec
                        .and_then(|d| d.hero_dec_index)
                        .unwrap_or_else(|| {
                            eval_opt.as_ref().map_or(0, |r| r.hero_dec_index)
                        });
                    let hero_act = focus_dec
                        .map(|d| d.hero_action.clone())
                        .unwrap_or_default();
                    let consensus = focus_dec
                        .map(|d| d.models_consensus.clone())
                        .unwrap_or_default();
                    let hero_prob = focus_dec
                        .and_then(|d| d.hero_action_prob_avg)
                        .unwrap_or_else(|| eval_opt.as_ref().map_or(1.0, |r| r.min_hero_prob));
                    let pot = focus_dec.map(|d| d.pot_bb).unwrap_or(0.0);
                    (matched, dec_idx, hero_act, consensus, hero_prob, pot)
                } else {
                    if item_status == "error" || item_status == "skipped" {
                        failed_hands += 1;
                    } else if is_mistakes_mode
                        && (item_status == "done" || item_status == "cached" || set_is_done)
                    {
                        evaluated_hands += 1;
                        ok_hands += 1;
                        item_status = "done".to_string();
                        item_worst_zone = "ok".to_string();
                    } else if set_rec.status != "cancelled" {
                        pending_hands += 1;
                    }
                    (false, 0, String::new(), String::new(), 1.0, 0.0)
                };

            let study_coach_mode = state_cl
                .bulochka_account_cache
                .lock()
                .ok()
                .and_then(|c| c.as_ref().map(|a| a.coach_mode))
                .unwrap_or(false);
            let row_hn_opt = (!row.hero_name.trim().is_empty()).then_some(row.hero_name.as_str());
            let row_allow_alias = (!study_coach_mode && row_hn_opt.is_none())
                || row.hero_name.trim().eq_ignore_ascii_case("Hero");
            let has_ask = ask_presence.matches_hand_strict(
                Some(&row.eval_key),
                Some(&row.eval_key),
                &[row.dedup_key],
                (!row.room_hand_id.trim().is_empty()).then_some(row.room_hand_id.as_str()),
                row_hn_opt,
                row_allow_alias,
                &[],
            );
            let item_game_format = parsed_eval
                .as_ref()
                .and_then(infer_payload_game_format)
                .map(String::from);
            let item_stakes = parsed_eval
                .as_ref()
                .and_then(|p| clean_opt_nonempty_str(p.stakes.as_deref()));
            let item_format = item_game_format.clone();
            items.push(StudySetHandItemDto {
                eval_key: Some(row.eval_key),
                ord: row.ord,
                hand_uid: row.hand_uid,
                hero_player_id: row.hero_player_id,
                status: item_status,
                error_text: row.error_text,
                hero_name: row.hero_name,
                position: row.position,
                hole_cards,
                board_cards,
                net_bb: row.net_bb,
                timestamp_utc: row.timestamp_utc,
                worst_zone: item_worst_zone,
                primary_topic,
                primary_street,
                focus_street_matched,
                focus_dec_index,
                focus_hero_action,
                focus_models_consensus,
                focus_hero_prob,
                pot_bb,
                reviewed,
                starred,
                has_ask,
                format: item_format,
                game_format: item_game_format,
                stakes: item_stakes,
                eval: parsed_eval,
            });
        }

        if is_mistakes_mode {
            fn mistake_item_rank(it: &StudySetHandItemDto) -> u8 {
                if it.eval.is_some() {
                    match it.worst_zone.as_str() {
                        "<10%" => 0,
                        "10-20%" => 1,
                        _ => 2,
                    }
                } else if it.status == "done" || it.status == "cached" {
                    3
                } else if it.status == "error" || it.status == "skipped" {
                    4
                } else {
                    5
                }
            }
            items.sort_by(|a, b| {
                mistake_item_rank(a)
                    .cmp(&mistake_item_rank(b))
                    .then_with(|| a.ord.cmp(&b.ord))
            });
        }

        // Compute strictly arithmetic-mean model action frequencies across decisions (NEVER medians).
        let use_focus = !focus_street.is_empty() && target_street_decisions > 0;
        let mut decision_samples = 0u64;
        let mut sum_fold = 0.0f64;
        let mut sum_check = 0.0f64;
        let mut sum_call = 0.0f64;
        let mut sum_raise = 0.0f64;
        let mut sum_allin = 0.0f64;
        let mut raise_size_sum = 0.0f64;
        let mut raise_size_samples = 0u64;
        let mut consensus_map: BTreeMap<String, u64> = BTreeMap::new();
        let mut model_names: Vec<String> = Vec::new();
        let mut seen_models: HashSet<String> = HashSet::new();

        for item in &items {
            let Some(ref ev) = item.eval else {
                continue;
            };
            for d in &ev.decisions {
                if d.models.is_empty() {
                    continue;
                }
                if use_focus && !d.street.eq_ignore_ascii_case(&focus_street) {
                    continue;
                }
                let m_cnt = d.models.len() as f64;
                let mut df = 0.0f64;
                let mut dchk = 0.0f64;
                let mut dc = 0.0f64;
                let mut dr = 0.0f64;
                let mut dai = 0.0f64;
                let mut d_sz_sum = 0.0f64;
                let mut d_sz_cnt = 0u64;

                for m in &d.models {
                    if !m.model.is_empty() && seen_models.insert(m.model.clone()) {
                        model_names.push(m.model.clone());
                    }
                    df += m.fold;
                    dchk += m.check;
                    dc += m.call;
                    dr += m.raise;
                    dai += m.allin;
                    if let Some(sz) = m.raise_size_pot {
                        if sz.is_finite() && sz > 0.0 && (m.raise > 0.005 || m.allin > 0.005) {
                            d_sz_sum += sz * 100.0;
                            d_sz_cnt += 1;
                        }
                    }
                }
                df /= m_cnt;
                dchk /= m_cnt;
                dc /= m_cnt;
                dr /= m_cnt;
                dai /= m_cnt;
                let raw_tot = df + dchk + dc + dr + dai;
                let scale = if raw_tot <= 1.5 { 100.0 } else { 1.0 };

                sum_fold += df * scale;
                sum_check += dchk * scale;
                sum_call += dc * scale;
                sum_raise += dr * scale;
                sum_allin += dai * scale;
                decision_samples += 1;

                if d_sz_cnt > 0 {
                    raise_size_sum += d_sz_sum / (d_sz_cnt as f64);
                    raise_size_samples += 1;
                }
                let cons_key = normalize_consensus_action(&d.models_consensus).to_string();
                *consensus_map.entry(cons_key).or_insert(0) += 1;
            }
        }

        let action_frequencies = if decision_samples > 0 {
            let denom = decision_samples as f64;
            vec![
                StudySetActionFreqDto {
                    action: "fold".to_string(),
                    mean_pct: sum_fold / denom,
                    sum_pct: sum_fold,
                },
                StudySetActionFreqDto {
                    action: "check".to_string(),
                    mean_pct: sum_check / denom,
                    sum_pct: sum_check,
                },
                StudySetActionFreqDto {
                    action: "call".to_string(),
                    mean_pct: sum_call / denom,
                    sum_pct: sum_call,
                },
                StudySetActionFreqDto {
                    action: "raise".to_string(),
                    mean_pct: sum_raise / denom,
                    sum_pct: sum_raise,
                },
                StudySetActionFreqDto {
                    action: "allin".to_string(),
                    mean_pct: sum_allin / denom,
                    sum_pct: sum_allin,
                },
            ]
        } else {
            Vec::new()
        };

        let mut consensus_breakdown: Vec<TopicCountDto> = consensus_map
            .into_iter()
            .map(|(topic, count)| TopicCountDto { topic, count })
            .collect();
        consensus_breakdown.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.topic.cmp(&b.topic)));

        let summary = StudySetSummaryDto {
            total_hands: items.len() as u64,
            evaluated_hands,
            ok_hands,
            zone_10_20_hands,
            zone_lt10_hands,
            failed_hands,
            pending_hands,
            focus_street: set_rec.focus_street.clone(),
            target_street_decisions,
            fallback_all_street_decisions: all_street_decisions,
            decision_samples,
            action_frequencies,
            avg_raise_size_pot_pct: (raise_size_samples > 0)
                .then(|| raise_size_sum / (raise_size_samples as f64)),
            raise_size_samples,
            consensus_breakdown,
            model_names,
        };

        Ok(StudySetDetailResponse {
            set: set_rec,
            folder: set_folder,
            summary,
            items,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Serialize)]
pub struct CancelStudySetResponse {
    pub cancelled: bool,
    pub set: BulochkaStudySetRecord,
}

pub async fn cancel_study_set(
    State(state): State<Arc<AppState>>,
    AxumPath(set_id): AxumPath<String>,
) -> ApiResult<Json<CancelStudySetResponse>> {
    if set_id == SINGLE_EVALS_SET_ID {
        return Err(ApiError::bad_request(
            "Виртуальный список одиночных разборов нельзя отменить",
        ));
    }
    if let Ok(m) = state.active_study_cancels.lock() {
        if let Some(flag) = m.get(&set_id) {
            flag.store(true, Ordering::Relaxed);
        }
    }
    let state_cl = state.clone();
    let active_db = active_db_opt(&state);
    let sid = set_id.clone();
    let set_rec = tokio::task::spawn_blocking(move || -> ApiResult<BulochkaStudySetRecord> {
        let mut rec = {
            let store = state_cl
                .bulochka_cabinet
                .lock()
                .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
            let (mut r, src_db) = store
                .get_global_study_set(&sid)?
                .ok_or_else(|| ApiError::not_found(format!("study set {sid} not found")))?;
            if is_active_upload_status(&r.status) {
                r.status = "cancelled".to_string();
                r.updated_at = now_unix_secs();
                store.upsert_global_study_set(&r, &src_db)?;
            }
            r
        };
        if let Some((_, db_arc)) = active_db {
            if let Ok(db) = db_arc.read() {
                if !db.is_read_only() && db.get_bulochka_study_set(&sid).ok().flatten().is_some() {
                    let _ = db.upsert_bulochka_study_set(&rec);
                }
            }
        }
        let _ = &mut rec;
        Ok(rec)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    if set_rec.status == "cancelled" {
        if let Ok(local) = read_local_config(&state) {
            if let Some(api_key) = local.api_key {
                let st_push = state.clone();
                let bu_push = local.base_url;
                let sid_push = set_id.clone();
                tokio::spawn(async move {
                    let _ = push_study_set_to_cloud(st_push, bu_push, api_key, sid_push, false).await;
                });
            }
        }
    }

    Ok(Json(CancelStudySetResponse {
        cancelled: true,
        set: set_rec,
    }))
}

#[derive(Serialize)]
pub struct DeleteStudySetResponse {
    pub deleted: bool,
}

pub async fn delete_study_set(
    State(state): State<Arc<AppState>>,
    AxumPath(set_id): AxumPath<String>,
) -> ApiResult<Json<DeleteStudySetResponse>> {
    if set_id == SINGLE_EVALS_SET_ID {
        return Err(ApiError::bad_request(
            "Виртуальный список одиночных разборов нельзя удалить",
        ));
    }
    if let Ok(mut m) = state.active_study_cancels.lock() {
        if let Some(flag) = m.remove(&set_id) {
            flag.store(true, Ordering::Relaxed);
        }
    }
    let state_cl = state.clone();
    let active_db = active_db_opt(&state);
    let sid = set_id.clone();
    let deleted = tokio::task::spawn_blocking(move || -> ApiResult<bool> {
        ensure_all_known_study_dbs_migrated(&state_cl);
        let del_global = {
            let mut store = state_cl
                .bulochka_cabinet
                .lock()
                .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
            store.delete_global_study_set(&sid)?
        };
        let mut del_local = false;
        if let Some((_, db_arc)) = active_db {
            if let Ok(db) = db_arc.read() {
                if !db.is_read_only() {
                    del_local = db.delete_bulochka_study_set(&sid).unwrap_or(false);
                }
            }
        }
        let deleted_any = del_global || del_local;
        if deleted_any && is_valid_cloud_set_id(&sid) {
            if let Ok(store) = state_cl.bulochka_cabinet.lock() {
                let _ = store.enqueue_pending_study_set_delete(&sid, now_unix_secs() * 1000);
            }
        }
        Ok(deleted_any)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    if !deleted {
        return Err(ApiError::not_found(format!("study set {set_id} not found")));
    }

    if is_valid_cloud_set_id(&set_id) {
        if let Ok(local) = read_local_config(&state) {
            if let Some(api_key) = local.api_key {
                let http = state.bulochka_http.clone();
                let st_del = state.clone();
                let sid_del = set_id.clone();
                let del_url = format!(
                    "{}/api/v1/cabinet/study-sets/{}",
                    local.base_url,
                    url_encode_query_param(&set_id)
                );
                tokio::spawn(async move {
                    if let Ok(resp) = http
                        .delete(&del_url)
                        .header("Authorization", format!("Bearer {api_key}"))
                        .send()
                        .await
                    {
                        if resp.status().is_success() || resp.status().as_u16() == 404 {
                            let _ = tokio::task::spawn_blocking(move || {
                                if let Ok(store) = st_del.bulochka_cabinet.lock() {
                                    let _ = store.remove_pending_study_set_delete(&sid_del);
                                }
                            })
                            .await;
                        }
                    }
                });
            }
        }
    }

    Ok(Json(DeleteStudySetResponse { deleted }))
}

// ============================================================================
// Study Sets Folders (`bulochka_cabinet.sqlite`) & `bulochka.gg` §13 Cloud Sync
// ============================================================================

#[derive(Serialize)]
pub struct StudyFoldersResponse {
    pub folders: Vec<String>,
}

#[derive(Deserialize)]
pub struct CreateStudyFolderRequest {
    #[serde(alias = "name")]
    pub folder: String,
}

#[derive(Deserialize)]
pub struct RenameStudyFolderRequest {
    #[serde(alias = "old_name")]
    pub old_folder: String,
    #[serde(alias = "new_name")]
    pub new_folder: String,
}

#[derive(Deserialize)]
pub struct DeleteStudyFolderRequest {
    #[serde(alias = "name")]
    pub folder: String,
}

#[derive(Deserialize)]
pub struct MoveStudySetFolderRequest {
    #[serde(default)]
    pub folder: String,
}

#[derive(Serialize)]
pub struct MoveStudySetFolderResponse {
    pub updated: bool,
    pub set_id: String,
    pub folder: String,
    pub folders: Vec<String>,
}

pub async fn list_study_folders(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<StudyFoldersResponse>> {
    let state_cl = state.clone();
    let folders = tokio::task::spawn_blocking(move || -> ApiResult<Vec<String>> {
        let store = state_cl
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        Ok(store.list_study_folders()?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(StudyFoldersResponse { folders }))
}

pub async fn create_study_folder(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateStudyFolderRequest>,
) -> ApiResult<Json<StudyFoldersResponse>> {
    let norm = normalize_study_folder_path(&req.folder);
    if norm.is_empty() {
        return Err(ApiError::bad_request("Название папки не может быть пустым"));
    }
    let state_cl = state.clone();
    let folders = tokio::task::spawn_blocking(move || -> ApiResult<Vec<String>> {
        let store = state_cl
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        let _ = store.create_study_folder(&norm)?;
        Ok(store.list_study_folders()?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(StudyFoldersResponse { folders }))
}

pub async fn rename_study_folder(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RenameStudyFolderRequest>,
) -> ApiResult<Json<StudyFoldersResponse>> {
    let old_norm = normalize_study_folder_path(&req.old_folder);
    let new_norm = normalize_study_folder_path(&req.new_folder);
    if old_norm.is_empty() || new_norm.is_empty() {
        return Err(ApiError::bad_request(
            "Укажите старое и новое имя папки",
        ));
    }
    if new_norm.starts_with(&format!("{old_norm}/")) {
        return Err(ApiError::bad_request(
            "Нельзя перенести папку внутрь самой себя",
        ));
    }
    let state_cl = state.clone();
    let folders = tokio::task::spawn_blocking(move || -> ApiResult<Vec<String>> {
        let mut store = state_cl
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        let _ = store.rename_study_folder(&old_norm, &new_norm)?;
        Ok(store.list_study_folders()?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(StudyFoldersResponse { folders }))
}

pub async fn delete_study_folder(
    State(state): State<Arc<AppState>>,
    Json(req): Json<DeleteStudyFolderRequest>,
) -> ApiResult<Json<StudyFoldersResponse>> {
    let norm = normalize_study_folder_path(&req.folder);
    if norm.is_empty() {
        return Err(ApiError::bad_request("Укажите папку для удаления"));
    }
    let state_cl = state.clone();
    let folders = tokio::task::spawn_blocking(move || -> ApiResult<Vec<String>> {
        let mut store = state_cl
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        let _ = store.delete_study_folder(&norm)?;
        Ok(store.list_study_folders()?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(StudyFoldersResponse { folders }))
}

pub async fn move_study_set_folder(
    State(state): State<Arc<AppState>>,
    AxumPath(set_id): AxumPath<String>,
    Json(req): Json<MoveStudySetFolderRequest>,
) -> ApiResult<Json<MoveStudySetFolderResponse>> {
    if set_id == SINGLE_EVALS_SET_ID {
        return Err(ApiError::bad_request(
            "«Одиночные разборы» всегда закреплены наверху и не перемещаются в папки",
        ));
    }
    let folder = normalize_study_folder_path(&req.folder);
    let folder_cl = folder.clone();
    let sid = set_id.clone();
    let state_cl = state.clone();
    let (updated, folders) = tokio::task::spawn_blocking(move || -> ApiResult<(bool, Vec<String>)> {
        let store = state_cl
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        let updated = store.set_study_set_folder(&sid, &folder_cl)?;
        let folders = store.list_study_folders()?;
        Ok((updated, folders))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    if !updated {
        return Err(ApiError::not_found(format!("study set {set_id} not found")));
    }
    Ok(Json(MoveStudySetFolderResponse {
        updated,
        set_id,
        folder,
        folders,
    }))
}

#[derive(Deserialize, Default)]
pub struct SyncStudySetsCloudRequest {
    #[serde(default)]
    pub force: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CloudSyncResult {
    pub ok: bool,
    pub evals_synced: u64,
    pub study_sets_pulled: u64,
    pub study_sets_deleted: u64,
    pub study_sets_pushed: u64,
    pub backfill_queued: u64,
}

pub(crate) fn extract_hand_id_and_hero_from_ask_text(text: &str) -> (Option<String>, Option<String>) {
    let mut hero_nick: Option<String> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(after) = line.strip_prefix("Dealt to ") {
            if let Some(bracket) = after.find(" [") {
                let nick = after[..bracket].trim();
                if !nick.is_empty() && nick.len() <= 64 {
                    hero_nick = Some(nick.to_string());
                    break;
                }
            }
        } else if let Some(after) = line.strip_prefix("Hero:").or_else(|| line.strip_prefix("Герой:")) {
            let nick = after.split(['(', '—', ',']).next().unwrap_or("").trim();
            if !nick.is_empty() && nick.len() <= 64 {
                hero_nick = Some(nick.to_string());
                break;
            }
        }
    }

    let mut room_hand_id: Option<String> = None;
    let lower = text.to_ascii_lowercase();
    let collect_id_token = |tail: &str| -> Option<String> {
        let trimmed = tail.trim_start_matches([' ', '\t', '#', '№', ':']);
        let tok: String = trimmed
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect();
        let tok_clean = tok.trim_end_matches('.');
        if !normalize_room_hand_id_for_link(tok_clean).is_empty() {
            Some(tok_clean.to_string())
        } else {
            None
        }
    };

    for pat in [
        "hand #",
        "game #",
        "hand id:",
        "hand id #",
        "game no :",
        "game no:",
        "gameid:",
    ] {
        let mut search_from = 0usize;
        while let Some(pos) = lower[search_from..].find(pat) {
            let start = search_from + pos + pat.len();
            if let Some(id) = collect_id_token(&text[start..]) {
                room_hand_id = Some(id);
                break;
            }
            search_from = start;
        }
        if room_hand_id.is_some() {
            break;
        }
    }

    if room_hand_id.is_none() {
        for raw_line in text.lines() {
            if let Some(pos) = raw_line.find("Раздача #").or_else(|| raw_line.find("Раздача №")) {
                let after = &raw_line[pos + "Раздача ".len()..];
                if let Some(id) = collect_id_token(after) {
                    room_hand_id = Some(id);
                    break;
                }
            }
        }
    }

    if room_hand_id.is_none() {
        for (idx, _) in text.match_indices('#') {
            let tail = &text[idx + 1..];
            let tok: String = tail
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect();
            let b = tok.as_bytes();
            let is_gg_pref = b.len() >= 7
                && b[0].is_ascii_alphabetic()
                && b[1].is_ascii_alphabetic()
                && b[2..].iter().filter(|c| c.is_ascii_digit()).count() >= 5;
            let is_digits = tok.len() >= 7 && tok.bytes().filter(|c| c.is_ascii_digit()).count() >= 6;
            if is_gg_pref || is_digits {
                room_hand_id = Some(tok);
                break;
            }
        }
    }

    (room_hand_id, hero_nick)
}

fn clean_cloud_ask_display_prompt(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("Вычитка:") {
        if let Some(nl) = rest.find('\n') {
            s = rest[nl + 1..].trim_start();
        }
    }
    let hh_markers = [
        "\nPokerStars Hand #",
        "\nPoker Hand #",
        "\nWinamax Poker",
        "\n888poker",
        "\n#Game No",
        "\nGame #",
        "\n<session",
        "\n<game",
        "\n*** HOLE CARDS ***",
    ];
    let mut cut_at: Option<usize> = None;
    for m in hh_markers {
        if let Some(idx) = s.find(m) {
            cut_at = Some(cut_at.map_or(idx, |prev| prev.min(idx)));
        }
    }
    let head = cut_at.map_or(s, |idx| s[..idx].trim());
    if head.is_empty()
        || head.starts_with("PokerStars Hand #")
        || head.starts_with("Poker Hand #")
        || head.starts_with("<session")
        || head.starts_with("<game")
        || head.starts_with("Разбери эту турнирную раздачу:")
        || head.starts_with("Разбери эту кеш-раздачу:")
        || head.starts_with("Analyze this tournament hand, explain")
        || head.starts_with("Analyze this cash hand, explain")
    {
        "Разобрать раздачу с Булочкой".to_string()
    } else {
        head.chars().take(1200).collect()
    }
}

fn parse_cloud_ask_ts(v: Option<&serde_json::Value>, fallback: i64) -> i64 {
    let Some(val) = v else {
        return fallback;
    };
    if let Some(n) = val.as_i64() {
        return if n > 10_000_000_000 { n / 1000 } else { n };
    }
    if let Some(s) = val.as_str() {
        if let Ok(dt) = DateTime::parse_from_rfc3339(s.trim()) {
            return dt.timestamp();
        }
    }
    fallback
}

/// Best-effort cloud Ask history sync (`GET /api/v1/ask?limit=50&offset=...` + `GET /api/v1/ask/{id}`).
/// Processes items chronologically so follow-up questions in the same `thread` inherit hand linkage
/// from the root question even when the follow-up text contains no hand ID.
pub(crate) async fn sync_cloud_asks_best_effort(
    state: &Arc<AppState>,
    base_url: &str,
    api_key: &str,
) -> usize {
    #[derive(Clone)]
    struct CloudAskListItem {
        id: String,
        thread: String,
        asked_at: i64,
        question: String,
        answered: bool,
    }

    let mut list_items: Vec<CloudAskListItem> = Vec::new();
    let mut offset = 0usize;
    for _page in 0..5 {
        let url = format!("{base_url}/api/v1/ask?limit=50&offset={offset}");
        let Ok(resp) = state
            .bulochka_http
            .get(&url)
            .header("Authorization", format!("Bearer {api_key}"))
            .header("Accept", "application/json")
            .send()
            .await
        else {
            break;
        };
        if !resp.status().is_success() {
            break;
        }
        let Ok(j) = resp.json::<serde_json::Value>().await else {
            break;
        };
        let Some(arr) = j.get("questions").and_then(|x| x.as_array()) else {
            break;
        };
        if arr.is_empty() {
            break;
        }
        let mut page_ids: Vec<String> = Vec::with_capacity(arr.len());
        let now = now_unix_secs();
        for item in arr {
            let Some(id) = item.get("id").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            page_ids.push(id.to_string());
            list_items.push(CloudAskListItem {
                id: id.to_string(),
                thread: item
                    .get("thread")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                asked_at: parse_cloud_ask_ts(item.get("asked_at"), now),
                question: item
                    .get("question")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                answered: item
                    .get("answered")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false),
            });
        }
        let all_known_terminal = {
            let ids_chk = page_ids;
            let st_chk = state.clone();
            tokio::task::spawn_blocking(move || -> bool {
                let Ok(store) = st_chk.bulochka_cabinet.lock() else {
                    return false;
                };
                ids_chk.iter().all(|id| {
                    store
                        .get_cabinet_ask(id)
                        .ok()
                        .flatten()
                        .is_some_and(|r| matches!(r.status.as_str(), "done" | "error" | "refused"))
                })
            })
            .await
            .unwrap_or(false)
        };
        if all_known_terminal {
            break;
        }
        let more = j.get("more").and_then(|x| x.as_bool()).unwrap_or(false);
        if !more {
            break;
        }
        let next_off = j
            .get("next_offset")
            .and_then(|x| x.as_u64())
            .map(|n| n as usize)
            .unwrap_or(offset + arr.len());
        if next_off <= offset {
            break;
        }
        offset = next_off;
    }

    if list_items.is_empty() {
        return 0;
    }

    // Chronological ascending so root ask runs BEFORE any follow-up in the same thread!
    list_items.sort_by(|a, b| a.asked_at.cmp(&b.asked_at).then_with(|| a.id.cmp(&b.id)));

    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut thread_links: HashMap<String, (String, u64, String, String, String)> = HashMap::new();
    let mut detail_fetches = 0usize;
    let mut synced = 0usize;

    for item in list_items {
        if !seen_ids.insert(item.id.clone()) {
            continue;
        }
        let st_exist = state.clone();
        let aid = item.id.clone();
        let tid_chk = item.thread.clone();
        let (existing_opt, thr_exist_opt) = tokio::task::spawn_blocking(
            move || -> (Option<BulochkaCabinetAskRecord>, Option<BulochkaCabinetAskRecord>) {
                let Ok(store) = st_exist.bulochka_cabinet.lock() else {
                    return (None, None);
                };
                let ex = store.get_cabinet_ask(&aid).ok().flatten();
                let th = if !tid_chk.is_empty() {
                    store.find_ask_by_thread_id(&tid_chk).ok().flatten()
                } else {
                    None
                };
                (ex, th)
            },
        )
        .await
        .unwrap_or((None, None));

        if let Some(ref ex) = existing_opt {
            if !item.thread.is_empty()
                && (!ex.eval_key.is_empty() || ex.dedup_key != 0 || !ex.room_hand_id.is_empty())
            {
                thread_links.entry(item.thread.clone()).or_insert((
                    ex.eval_key.clone(),
                    ex.dedup_key,
                    ex.room_hand_id.clone(),
                    ex.hero_nick.clone(),
                    ex.remote_hand_id.clone(),
                ));
            }
            if matches!(ex.status.as_str(), "done" | "error" | "refused") {
                continue;
            }
        }

        if detail_fetches >= 30 {
            continue;
        }
        detail_fetches += 1;

        let detail_url = format!("{base_url}/api/v1/ask/{}", item.id);
        let Ok(resp) = state
            .bulochka_http
            .get(&detail_url)
            .header("Authorization", format!("Bearer {api_key}"))
            .header("Accept", "application/json")
            .send()
            .await
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(dj) = resp.json::<serde_json::Value>().await else {
            continue;
        };

        let status = dj
            .get("status")
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| if item.answered { "done".into() } else { "running".into() });
        let thread_id = dj
            .get("thread")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&item.thread)
            .to_string();
        let answer_md = dj
            .get("answer")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let answered_by = dj
            .get("answered_by")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let ask_model = dj
            .get("model")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_ASK_MODEL)
            .to_string();
        let ask_effort = dj
            .get("effort")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_ASK_EFFORT)
            .to_string();
        let error_text = if matches!(status.as_str(), "error" | "refused") {
            dj.get("message")
                .or_else(|| dj.get("error"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        };

        let (ext_rid, ext_hero) = extract_hand_id_and_hero_from_ask_text(&item.question);
        let st_link = state.clone();
        let thr_key = thread_id.clone();
        let in_batch_thr = if !thr_key.is_empty() {
            thread_links.get(&thr_key).cloned()
        } else {
            None
        };
        let display_prompt = clean_cloud_ask_display_prompt(&item.question);
        let rec_res = tokio::task::spawn_blocking(move || -> ApiResult<BulochkaCabinetAskRecord> {
            let store = st_link
                .bulochka_cabinet
                .lock()
                .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
            let (eval_key, dedup_key, room_hand_id, hero_nick, remote_hand_id) =
                if let Some(ref rid) = ext_rid {
                    if let Some((ek, dk, hn, rh)) = store
                        .find_hand_link_by_room_hand_id(rid, ext_hero.as_deref())
                        .unwrap_or(None)
                    {
                        let final_hn = if !hn.trim().is_empty() {
                            hn
                        } else {
                            ext_hero.clone().unwrap_or_default()
                        };
                        (ek, dk, rid.clone(), final_hn, rh)
                    } else {
                        let hn = ext_hero.clone().unwrap_or_default();
                        let ek = compute_global_eval_key(0, rid, &hn, "cloud", 0, 0);
                        (ek.clone(), 0, rid.clone(), hn, ek)
                    }
                } else if let Some((ek, dk, rid, hn, rh)) = in_batch_thr {
                    let final_hn = if !hn.trim().is_empty() {
                        hn
                    } else {
                        ext_hero.clone().unwrap_or_default()
                    };
                    (ek, dk, rid, final_hn, rh)
                } else if let Some(ref te) = thr_exist_opt {
                    (
                        te.eval_key.clone(),
                        te.dedup_key,
                        te.room_hand_id.clone(),
                        if !te.hero_nick.trim().is_empty() {
                            te.hero_nick.clone()
                        } else {
                            ext_hero.clone().unwrap_or_default()
                        },
                        te.remote_hand_id.clone(),
                    )
                } else {
                    let hn = ext_hero.clone().unwrap_or_default();
                    let rh = format!("cloud:{}", item.id);
                    (String::new(), 0, String::new(), hn, rh)
                };

            let rec = BulochkaCabinetAskRecord {
                ask_id: item.id.clone(),
                scope_key: GLOBAL_STUDY_ASK_SCOPE.to_string(),
                remote_hand_id,
                eval_key,
                dedup_key,
                room_hand_id,
                hero_nick,
                thread_id,
                model: ask_model,
                effort: ask_effort,
                prompt_text: display_prompt,
                status,
                answer_md,
                answered_by,
                price_credits: 1,
                error_text,
                created_at: item.asked_at,
                updated_at: now_unix_secs(),
            };
            store.upsert_cabinet_ask(&rec)?;
            Ok(rec)
        })
        .await;

        if let Ok(Ok(saved)) = rec_res {
            synced += 1;
            if !saved.thread_id.is_empty()
                && (!saved.eval_key.is_empty() || saved.dedup_key != 0 || !saved.room_hand_id.is_empty())
            {
                thread_links.entry(saved.thread_id.clone()).or_insert((
                    saved.eval_key,
                    saved.dedup_key,
                    saved.room_hand_id,
                    saved.hero_nick,
                    saved.remote_hand_id,
                ));
            }
        }
    }

    synced
}

pub async fn sync_study_sets_cloud(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SyncStudySetsCloudRequest>,
) -> ApiResult<Json<CloudSyncResult>> {
    let local = read_local_config(&state)?;
    let api_key = local
        .api_key
        .ok_or_else(|| ApiError::bad_request("Сначала подключите API-ключ bulochka.gg в Настройках"))?;
    let active_db = active_db_opt(&state);
    let hints = fetch_cloud_hints_from_cabinet(&state.bulochka_http, &local.base_url, &api_key).await?;
    let res = sync_cloud_evals_and_study_sets(
        &state,
        &local.base_url,
        &api_key,
        active_db.as_ref(),
        req.force,
        hints,
    )
    .await?;
    let _ = sync_cloud_asks_best_effort(&state, &local.base_url, &api_key).await;
    Ok(Json(res))
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RemoteCloudHints {
    evals_count: Option<u64>,
    evals_updated_at_ms: Option<i64>,
    study_sets_count: Option<u64>,
    study_sets_updated_at_ms: Option<i64>,
}

async fn fetch_cloud_hints_from_cabinet(
    http: &reqwest::Client,
    base_url: &str,
    api_key: &str,
) -> ApiResult<Option<RemoteCloudHints>> {
    let cab_url = format!("{base_url}/api/v1/cabinet");
    let resp = http
        .get(&cab_url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| ApiError::internal(format!("bulochka.gg недоступен: {e}")))?;
    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return Err(ApiError::bad_request(
            "API-ключ отклонён или отозван на bulochka.gg",
        ));
    }
    if status == 404 {
        return Ok(None);
    }
    if status >= 400 {
        let body = resp.text().await.unwrap_or_default();
        return Err(ApiError::bad_request(
            extract_api_error_message(&body)
                .unwrap_or_else(|| format!("Ошибка /api/v1/cabinet ({status}): {body}")),
        ));
    }
    let j: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| ApiError::internal(format!("некорректный JSON /api/v1/cabinet: {e}")))?;
    Ok(Some(RemoteCloudHints {
        evals_count: j.get("evals_count").and_then(|x| x.as_u64()),
        evals_updated_at_ms: j.get("evals_updated_at").and_then(|x| x.as_i64()),
        study_sets_count: j.get("study_sets_count").and_then(|x| x.as_u64()),
        study_sets_updated_at_ms: j.get("study_sets_updated_at").and_then(|x| x.as_i64()),
    }))
}

#[allow(dead_code)]
#[derive(Clone)]
struct CloudEvalBackfillCandidate {
    eval_key: String,
    hero_nick: String,
    room: String,
    raw_text: String,
    source_db_path: String,
    dedup_key: u64,
    source_hand_uid: u64,
    source_hero_pid: u64,
}

fn pick_best_local_study_eval<'a>(
    rows: &'a [BulochkaHandEvalRecord],
    pid: u64,
    hero_nick: Option<&str>,
    allow_alias: bool,
    other_nicks: &[String],
) -> Option<&'a BulochkaHandEvalRecord> {
    rows.iter()
        .filter(|e| {
            e.source == "evaluate"
                && extract_payload_model_ver(&e.payload_json) >= TARGET_BULOCHKA_MODEL_VER
                && ((pid > 0 && (e.hero_player_id == pid || e.hero_player_id == 0)) || pid == 0)
                && local_eval_payload_matches_hero(&e.payload_json, hero_nick, allow_alias, other_nicks)
        })
        .max_by_key(|e| (u8::from(pid > 0 && e.hero_player_id == pid), e.updated_at))
}

#[cfg_attr(not(test), allow(dead_code))]
fn format_raw_hand_for_backfill(
    active_db: Option<&(PathBuf, Arc<std::sync::RwLock<Database>>)>,
    cand: &CloudEvalBackfillCandidate,
) -> Option<(String, String, String)> {
    if let Some((active_path, db_arc)) = active_db {
        if cand.source_hand_uid > 0 && !cand.source_db_path.trim().is_empty() {
            let active_key = normalize_study_db_path_key(active_path);
            let source_key = normalize_study_db_path_key(Path::new(&cand.source_db_path));
            if active_key == source_key {
                if let Ok(db) = db_arc.read() {
                    if let Ok(Some(stored)) = db.get_hand_by_uid(cand.source_hand_uid) {
                        let dedup_ok = cand.dedup_key == 0 || stored.hand.dedup_key == cand.dedup_key;
                        if dedup_ok {
                            if let Some((_ps_id, nick, hh)) =
                                format_hand_as_ps_tournament_utc(&db, &stored, cand.source_hero_pid)
                            {
                                let expected_nick = cand.hero_nick.trim();
                                let is_hero_seat = cand.source_hero_pid > 0
                                    && stored.players.iter().any(|p| {
                                        p.player_id == cand.source_hero_pid
                                            && (p.preflop_flags & pf_flags::IS_HERO) != 0
                                    });
                                let nick_ok = expected_nick.is_empty()
                                    || nick.trim().eq_ignore_ascii_case(expected_nick)
                                    || (expected_nick.eq_ignore_ascii_case("Hero") && is_hero_seat);
                                if nick_ok {
                                    let rm = Room::from_u8(stored.hand.room_id).as_str().to_string();
                                    return Some((hh, nick, rm));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let raw = cand.raw_text.trim();
    if raw.is_empty() {
        return None;
    }
    let (mut canonical, _) = crate::importer::process_hand_chunk(vec![raw.to_string()], true, 1);
    if let Some(ch) = canonical.pop() {
        let rm = Room::from_u8(ch.hand_rec.room_id).as_str().to_string();
        let mut pid_names: HashMap<u64, String> = HashMap::new();
        let mut recs = Vec::with_capacity(ch.players.len());
        let mut hero_pid = 0u64;
        for (i, p) in ch.players.into_iter().enumerate() {
            let pid = (i as u64) + 1;
            let mut r = p.rec;
            r.player_id = pid;
            if !cand.hero_nick.trim().is_empty()
                && p.player_name.eq_ignore_ascii_case(cand.hero_nick.trim())
            {
                hero_pid = pid;
            }
            if hero_pid == 0 && (r.preflop_flags & pf_flags::IS_HERO) != 0 {
                hero_pid = pid;
            }
            pid_names.insert(pid, p.player_name);
            recs.push(r);
        }
        let room_hand_id_num = ch.room_hand_id.trim().parse::<u64>().unwrap_or(0);
        let stored = StoredHand {
            hand: ch.hand_rec,
            events: ch.events,
            players: recs,
            raw_text: ch.raw_text,
            segment_id: 0,
            local_idx: 0,
            room_hand_id_num,
        };
        if let Some((_ps_id, nick, hh)) =
            format_hand_as_ps_tournament_utc_with_names(&stored, hero_pid, |pid| {
                pid_names.get(&pid).cloned()
            })
        {
            return Some((hh, nick, rm));
        }
    }
    if raw.starts_with("PokerStars Hand #") {
        let nick = cand.hero_nick.trim();
        if !nick.is_empty() {
            return Some((
                raw.to_string(),
                nick.to_string(),
                cand.room.trim().to_string(),
            ));
        }
    }
    None
}

fn parse_eval_page_into_cabinet(
    state: &AppState,
    evals_arr: &[serde_json::Value],
) -> ApiResult<(u64, Vec<(BulochkaGlobalEvalRecord, bool)>)> {
    let mut synced = 0u64;
    let mut local_mirrors: Vec<(BulochkaGlobalEvalRecord, bool)> = Vec::new();
    let store = state
        .bulochka_cabinet
        .lock()
        .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
    for item in evals_arr {
        let Some(pay_key) = item
            .get("pay_key")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let hand_id = item
            .get("hand_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let hero = item
            .get("hero")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let room_raw = item
            .get("room")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let played_at_ms = item
            .get("played_at_ms")
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        let reviewed = item
            .get("reviewed")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        let starred = item
            .get("starred")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        let updated_at_ms = item
            .get("updated_at_ms")
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        let payload_missing = item
            .get("payload_missing")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        let raw_hh = item
            .get("hand_history")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();

        let mut dedup_key = 0u64;
        let mut canon_room = room_raw
            .and_then(|r| parse_remote_room(Some(r)))
            .map(|r| r.as_str().to_string())
            .unwrap_or_else(|| room_raw.unwrap_or("").to_string());
        let mut canon_rid = hand_id.clone();
        let mut canon_hero = hero.clone();
        let mut canon_pos = String::new();
        let mut canon_hole = String::new();
        let mut canon_board = String::new();
        let mut canon_ts = if played_at_ms > 0 {
            played_at_ms / 1000
        } else {
            0
        };
        let mut canon_net_bb = 0.0f64;

        if !raw_hh.is_empty() {
            let (mut canonical, _) =
                crate::importer::process_hand_chunk(vec![raw_hh.clone()], true, 1);
            if let Some(ch) = canonical.pop() {
                let rm = Room::from_u8(ch.hand_rec.room_id);
                canon_room = rm.as_str().to_string();
                if !ch.room_hand_id.trim().is_empty() {
                    canon_rid = ch.room_hand_id.clone();
                }
                dedup_key = compute_hand_dedup_key(rm, &canon_rid);
                if ch.hand_rec.timestamp_utc > 0 {
                    canon_ts = ch.hand_rec.timestamp_utc;
                }
                canon_board =
                    join_cards(&ch.hand_rec.boards[..5], ch.hand_rec.board_lens[0] as usize);
                let bb_f = ch.hand_rec.bb_units.max(1) as f64;
                let hero_p = (!canon_hero.is_empty())
                    .then(|| {
                        ch.players
                            .iter()
                            .find(|p| p.player_name.eq_ignore_ascii_case(&canon_hero))
                    })
                    .flatten()
                    .or_else(|| {
                        ch.players
                            .iter()
                            .find(|p| (p.rec.preflop_flags & pf_flags::IS_HERO) != 0)
                    })
                    .or_else(|| ch.players.iter().find(|p| p.rec.hole_len >= 2));
                if let Some(hp) = hero_p {
                    if canon_hero.is_empty() && !hp.player_name.trim().is_empty() {
                        canon_hero = hp.player_name.trim().to_string();
                    }
                    canon_pos = Position::from_u8(canonical_table_position(&ch.hand_rec, &hp.rec))
                        .as_str()
                        .to_string();
                    canon_hole = join_cards(&hp.rec.hole_cards, hp.rec.hole_len as usize);
                    canon_net_bb = (hp.rec.net_units as f64) / bb_f;
                }
            }
        }
        if dedup_key == 0 && !canon_rid.is_empty() {
            if let Some(rm) = parse_remote_room(Some(&canon_room)) {
                dedup_key = compute_hand_dedup_key(rm, &canon_rid);
            }
        }

        let mut existing = store.get_global_eval_by_pay_key(pay_key)?;
        if existing.is_none() && dedup_key != 0 {
            existing = store.find_global_hand_eval_by_dedup(
                dedup_key,
                (!canon_hero.is_empty()).then_some(canon_hero.as_str()),
                true,
            )?;
        }
        if existing.is_none() && !canon_rid.is_empty() {
            existing = store.find_global_eval_by_room_hand_and_hero_scoped(
                &canon_room,
                &canon_rid,
                &canon_hero,
                dedup_key,
            )?;
        }
        if let Some(ref ex) = existing {
            let ex_room = ex.room.trim();
            let cur_room = canon_room.trim();
            let room_conflict = !cur_room.is_empty()
                && !cur_room.eq_ignore_ascii_case("unknown")
                && !ex_room.is_empty()
                && !ex_room.eq_ignore_ascii_case("unknown")
                && !ex_room.eq_ignore_ascii_case(cur_room);
            let dk_conflict = dedup_key != 0 && ex.dedup_key != 0 && ex.dedup_key != dedup_key;
            if room_conflict || dk_conflict {
                existing = None;
            }
        }

        let players_obj = item.get("players").and_then(|x| x.as_object());
        if payload_missing || players_obj.is_none() {
            if let Some(ref ex) = existing {
                let prev_rm = store.get_global_eval_remote_updated_at(&ex.eval_key)?;
                if updated_at_ms > prev_rm {
                    let _ = store.mark_global_hand_eval(
                        &ex.eval_key,
                        Some(reviewed),
                        Some(starred),
                    );
                }
                let _ = store.set_global_eval_pay_key(&ex.eval_key, pay_key, updated_at_ms);
                synced += 1;
            }
            continue;
        }
        let players_obj = players_obj.expect("checked Some");

        let hero_player_val = players_obj
            .get(&canon_hero)
            .or_else(|| {
                players_obj
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&canon_hero))
                    .map(|(_, v)| v)
            })
            .or_else(|| {
                canon_hero
                    .is_empty()
                    .then(|| {
                        players_obj.values().find(|v| {
                            v.get("decisions")
                                .and_then(|d| d.as_array())
                                .is_some_and(|arr| !arr.is_empty())
                        })
                    })
                    .flatten()
            });

        let Some(hero_entry) = hero_player_val else {
            continue;
        };
        if canon_pos.is_empty() {
            if let Some(ps) = hero_entry.get("position").and_then(|x| x.as_str()) {
                canon_pos = ps.trim().to_string();
            }
        }
        if canon_hole.is_empty() {
            if let Some(cards) = hero_entry.get("cards").and_then(|x| x.as_array()) {
                canon_hole = cards
                    .iter()
                    .filter_map(|x| x.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
            }
        }

        let size_lo: Vec<f64> = item
            .get("size_lo")
            .and_then(|x| serde_json::from_value(x.clone()).ok())
            .unwrap_or_default();
        let size_hi: Vec<f64> = item
            .get("size_hi")
            .and_then(|x| serde_json::from_value(x.clone()).ok())
            .unwrap_or_default();
        let mut decisions: Vec<BulochkaDecisionDto> = hero_entry
            .get("decisions")
            .and_then(|x| serde_json::from_value(x.clone()).ok())
            .unwrap_or_default();
        normalize_and_sort_eval_decisions(&mut decisions);

        let item_model_ver = item
            .get("model_ver")
            .and_then(|x| x.as_u64())
            .map(|n| n as u32)
            .unwrap_or(0);
        let ex_payload = existing
            .as_ref()
            .and_then(|ex| serde_json::from_str::<BulochkaEvalPayload>(&ex.payload_json).ok());
        let item_game_format = normalize_bulochka_game_format(
            item.get("game_format")
                .and_then(|x| x.as_str())
                .or_else(|| decisions.first().and_then(|d| d.tournament_type.as_deref())),
        )
        .map(String::from)
        .or_else(|| {
            ex_payload
                .as_ref()
                .and_then(|p| infer_payload_game_format(p).map(String::from))
        });
        let item_is_cash = matches!(item_game_format.as_deref(), Some("cash" | "cash_hu"));
        let mut item_stakes = clean_opt_nonempty_str(item.get("stakes").and_then(|x| x.as_str()))
            .or_else(|| ex_payload.as_ref().and_then(|p| p.stakes.clone()));
        if item_stakes.is_none() && item_is_cash && !raw_hh.is_empty() {
            item_stakes = extract_cash_stakes_from_raw(&raw_hh);
        }
        let mut item_models_order: Vec<String> = item
            .get("models_order")
            .and_then(|x| serde_json::from_value(x.clone()).ok())
            .filter(|v: &Vec<String>| !v.is_empty())
            .or_else(|| {
                ex_payload
                    .as_ref()
                    .filter(|p| !p.models_order.is_empty())
                    .map(|p| p.models_order.clone())
            })
            .unwrap_or_default();
        if item_models_order.is_empty() {
            if let Some(first_d) = decisions.first() {
                item_models_order = first_d.models.iter().map(|m| m.model.clone()).collect();
            }
        }
        let payload = BulochkaEvalPayload {
            hand_id: if !canon_rid.is_empty() {
                canon_rid.clone()
            } else {
                pay_key.to_string()
            },
            hero: clean_opt_nonempty_str(Some(&canon_hero)),
            source: "evaluate".to_string(),
            model_ver: if item_model_ver > 0 {
                item_model_ver
            } else {
                ex_payload.as_ref().map_or(0, |p| p.model_ver)
            },
            game_format: item_game_format,
            stakes: item_stakes,
            models_order: item_models_order,
            flag_key: ex_payload.as_ref().and_then(|p| p.flag_key.clone()),
            flag_keys: ex_payload
                .as_ref()
                .map(|p| p.flag_keys.clone())
                .unwrap_or_default(),
            month: ex_payload.as_ref().and_then(|p| p.month.clone()),
            size_lo,
            size_hi,
            remote_room: room_raw
                .map(String::from)
                .or_else(|| ex_payload.as_ref().and_then(|p| p.remote_room.clone())),
            tournament_id: if item_is_cash {
                None
            } else {
                ex_payload
                    .as_ref()
                    .and_then(|p| clean_tournament_id_str(p.tournament_id.as_deref()))
            },
            tournament_name: if item_is_cash {
                None
            } else {
                ex_payload.as_ref().and_then(|p| p.tournament_name.clone())
            },
            tournament_buyin: if item_is_cash {
                None
            } else {
                ex_payload.and_then(|p| p.tournament_buyin)
            },
            decisions,
        };
        let eval_rec = build_eval_record(0, 0, &payload)?;

        let eval_key = if let Some(ref ex) = existing {
            ex.eval_key.clone()
        } else if dedup_key != 0 || !canon_rid.is_empty() {
            compute_global_eval_key_for_room(dedup_key, &canon_room, &canon_rid, &canon_hero, "", 0, 0)
        } else {
            pay_key.to_string()
        };
        let prev_remote_ms = store.get_global_eval_remote_updated_at(&eval_key)?;

        let local_raw = existing
            .as_ref()
            .map(|e| e.raw_text.clone())
            .unwrap_or_default();
        let final_raw = if !raw_hh.is_empty() {
            raw_hh.clone()
        } else {
            local_raw.clone()
        };
        let updated_secs = if updated_at_ms > 0 {
            updated_at_ms / 1000
        } else {
            now_unix_secs()
        };

        let global_rec = BulochkaGlobalEvalRecord {
            eval_key: eval_key.clone(),
            dedup_key: if dedup_key != 0 {
                dedup_key
            } else {
                existing.as_ref().map_or(0, |e| e.dedup_key)
            },
            room_hand_id: if !canon_rid.is_empty() {
                canon_rid
            } else {
                existing
                    .as_ref()
                    .map(|e| e.room_hand_id.clone())
                    .unwrap_or_default()
            },
            room: if !canon_room.is_empty() {
                canon_room.clone()
            } else {
                existing
                    .as_ref()
                    .map(|e| e.room.clone())
                    .unwrap_or_default()
            },
            hero_nick: if !canon_hero.is_empty() {
                canon_hero.clone()
            } else {
                existing
                    .as_ref()
                    .map(|e| e.hero_nick.clone())
                    .unwrap_or_default()
            },
            position: if !canon_pos.is_empty() {
                canon_pos
            } else {
                existing
                    .as_ref()
                    .map(|e| e.position.clone())
                    .unwrap_or_default()
            },
            hole_cards: if !canon_hole.is_empty() {
                canon_hole
            } else {
                existing
                    .as_ref()
                    .map(|e| e.hole_cards.clone())
                    .unwrap_or_default()
            },
            board_cards: if !canon_board.is_empty() {
                canon_board
            } else {
                existing
                    .as_ref()
                    .map(|e| e.board_cards.clone())
                    .unwrap_or_default()
            },
            timestamp_utc: if canon_ts > 0 {
                canon_ts
            } else {
                existing.as_ref().map_or(0, |e| e.timestamp_utc)
            },
            net_bb: if !raw_hh.is_empty() || existing.is_none() {
                canon_net_bb
            } else {
                existing.as_ref().map_or(0.0, |e| e.net_bb)
            },
            source: "evaluate".to_string(),
            worst_zone: eval_rec.worst_zone,
            primary_topic: eval_rec.primary_topic,
            primary_street: eval_rec.primary_street,
            hero_dec_index: eval_rec.hero_dec_index,
            min_hero_prob: eval_rec.min_hero_prob,
            reviewed,
            starred,
            payload_json: eval_rec.payload_json,
            raw_text: final_raw.clone(),
            source_db_path: existing
                .as_ref()
                .map(|e| e.source_db_path.clone())
                .unwrap_or_default(),
            source_hand_uid: existing.as_ref().map_or(0, |e| e.source_hand_uid),
            source_hero_pid: existing.as_ref().map_or(0, |e| e.source_hero_pid),
            updated_at: updated_secs,
        };
        let overwrite_flags = prev_remote_ms > 0 && updated_at_ms > prev_remote_ms;
        store.upsert_global_hand_eval(&global_rec)?;
        if overwrite_flags {
            let _ = store.mark_global_hand_eval(&eval_key, Some(reviewed), Some(starred));
        }
        let _ = store.set_global_eval_pay_key(&eval_key, pay_key, updated_at_ms);

        local_mirrors.push((global_rec, overwrite_flags));
        synced += 1;
    }
    Ok((synced, local_mirrors))
}

async fn push_study_set_to_cloud(
    state: Arc<AppState>,
    base_url: String,
    api_key: String,
    set_id: String,
    include_hands: bool,
) -> bool {
    if !is_valid_cloud_set_id(&set_id) {
        return false;
    }
    let st_read = state.clone();
    let sid_read = set_id.clone();
    let prep = tokio::task::spawn_blocking(move || -> ApiResult<Option<serde_json::Value>> {
        let store = st_read
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        let Some((rec, _)) = store.get_global_study_set(&sid_read)? else {
            return Ok(None);
        };
        let mut body = serde_json::json!({
            "set_id": rec.set_id,
            "name": rec.name,
            "mode": rec.mode,
            "subject_label": rec.subject_label,
            "focus_street": rec.focus_street,
            "stat_id": rec.stat_id,
            "remote_upload_id": rec.remote_upload_id,
            "status": rec.status,
            "total_hands": rec.total_hands,
            "done_hands": rec.done_hands,
            "cached_hands": rec.cached_hands,
            "failed_hands": rec.failed_hands,
            "charged_hands": rec.charged_hands,
            "error_text": rec.error_text,
        });
        if include_hands {
            let rows = store.list_global_study_set_hands(&sid_read)?;
            let pay_keys_map = store.list_global_eval_pay_keys()?;
            let mut ek_to_pk: HashMap<String, String> = HashMap::with_capacity(pay_keys_map.len());
            for (pk, ek) in pay_keys_map {
                ek_to_pk.entry(ek).or_insert(pk);
            }
            let hands_json: Vec<serde_json::Value> = rows
                .into_iter()
                .take(2_000)
                .map(|h| {
                    let ts_sec = if h.timestamp_utc > 4_102_444_800 {
                        h.timestamp_utc / 1000
                    } else {
                        h.timestamp_utc.max(0)
                    };
                    let pk = ek_to_pk
                        .get(&h.eval_key)
                        .cloned()
                        .unwrap_or_else(|| {
                            if h.eval_key.starts_with("eval:") {
                                h.eval_key.clone()
                            } else {
                                String::new()
                            }
                        });
                    serde_json::json!({
                        "ord": h.ord,
                        "pay_key": pk,
                        "eval_key": h.eval_key,
                        "hand_id": h.room_hand_id,
                        "room": h.room,
                        "hero_nick": h.hero_nick,
                        "position": h.position,
                        "hole_cards": h.hole_cards,
                        "board_cards": h.board_cards,
                        "timestamp_utc": ts_sec,
                        "net_bb": h.net_bb,
                        "status": h.status,
                        "error_text": h.error_text,
                    })
                })
                .collect();
            body["hands"] = serde_json::Value::Array(hands_json);
        }
        Ok(Some(body))
    })
    .await
    .ok()
    .and_then(|r| r.ok())
    .flatten();

    let Some(body) = prep else {
        return false;
    };
    let url = format!("{base_url}/api/v1/cabinet/study-sets");
    let Ok(resp) = state
        .bulochka_http
        .put(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .json(&body)
        .send()
        .await
    else {
        return false;
    };
    let status = resp.status().as_u16();
    if status == 409 {
        // Tombstone exists in cloud (deleted on another PC) — remove locally, NEVER zombie-revive!
        if let Ok(mut m) = state.active_study_cancels.lock() {
            if let Some(flag) = m.remove(&set_id) {
                flag.store(true, Ordering::Relaxed);
            }
        }
        let st_del = state.clone();
        let sid_del = set_id.clone();
        let active_db = active_db_opt(&state);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut store) = st_del.bulochka_cabinet.lock() {
                let _ = store.delete_global_study_set(&sid_del);
            }
            if let Some((_, db_arc)) = active_db {
                if let Ok(db) = db_arc.read() {
                    if !db.is_read_only() {
                        let _ = db.delete_bulochka_study_set(&sid_del);
                    }
                }
            }
        })
        .await;
        return false;
    }
    if !resp.status().is_success() {
        return false;
    }
    if let Ok(v) = resp.json::<serde_json::Value>().await {
        let updated_ms = v
            .get("updated_at_ms")
            .and_then(|x| x.as_i64())
            .unwrap_or_else(|| now_unix_secs() * 1000);
        let st_u = state.clone();
        let sid_u = set_id;
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(store) = st_u.bulochka_cabinet.lock() {
                let _ = store.set_study_set_remote_updated_at(&sid_u, updated_ms);
            }
        })
        .await;
    }
    true
}

pub(crate) async fn sync_cloud_evals_and_study_sets(
    state: &Arc<AppState>,
    base_url: &str,
    api_key: &str,
    active_db: Option<&(PathBuf, Arc<std::sync::RwLock<Database>>)>,
    force: bool,
    hints: Option<RemoteCloudHints>,
) -> ApiResult<CloudSyncResult> {
    let cloud_scope = cabinet_scope_key(base_url, api_key, None);
    let st_init = state.clone();
    let cs_init = cloud_scope.clone();
    let (
        evals_since_ms,
        evals_last_remote_ms,
        local_evals_count,
        evals_migrated_v91,
        sets_since_ms,
        sets_last_remote_ms,
        local_sets_count,
        pending_deletes,
    ) = tokio::task::spawn_blocking(
        move || -> ApiResult<(i64, i64, usize, bool, i64, i64, usize, Vec<String>)> {
            ensure_all_known_study_dbs_migrated(&st_init);
            let store = st_init
                .bulochka_cabinet
                .lock()
                .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
            let es = store
                .get_cloud_sync_value(&cs_init, "evals_since_ms")?
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let elr = store
                .get_cloud_sync_value(&cs_init, "evals_last_remote_updated_at_ms")?
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let le_cnt = store.list_global_single_eval_hands(None, 5)?.len();
            let mig91 = store
                .get_cloud_sync_value(&cs_init, "evals_model_ver_migrated")?
                .is_some_and(|v| v == "91");
            let ss = store
                .get_cloud_sync_value(&cs_init, "study_sets_since_ms")?
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let slr = store
                .get_cloud_sync_value(&cs_init, "study_sets_last_remote_updated_at_ms")?
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let ls_cnt = store.list_global_study_sets(5)?.len();
            let pd_list = store.list_pending_study_set_deletes()?;
            Ok((es, elr, le_cnt, mig91, ss, slr, ls_cnt, pd_list))
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let mut result = CloudSyncResult {
        ok: true,
        ..Default::default()
    };

    // 0. Flush any queued offline study-set deletes before pulling/pushing sets
    let mut flushed_deletes = 0usize;
    for pending_sid in pending_deletes {
        if !is_valid_cloud_set_id(&pending_sid) {
            let st_rm = state.clone();
            let sid_rm = pending_sid.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(store) = st_rm.bulochka_cabinet.lock() {
                    let _ = store.remove_pending_study_set_delete(&sid_rm);
                }
            })
            .await;
            continue;
        }
        let del_url = format!(
            "{base_url}/api/v1/cabinet/study-sets/{}",
            url_encode_query_param(&pending_sid)
        );
        match state
            .bulochka_http
            .delete(&del_url)
            .header("Authorization", format!("Bearer {api_key}"))
            .send()
            .await
        {
            Ok(resp) => {
                let code = resp.status().as_u16();
                if code == 401 || code == 403 {
                    return Err(ApiError::bad_request(
                        "API-ключ отклонён или отозван на bulochka.gg",
                    ));
                }
                if resp.status().is_success() || code == 404 {
                    flushed_deletes += 1;
                    let st_rm = state.clone();
                    let sid_rm = pending_sid.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Ok(store) = st_rm.bulochka_cabinet.lock() {
                            let _ = store.remove_pending_study_set_delete(&sid_rm);
                        }
                    })
                    .await;
                } else {
                    result.ok = false;
                }
            }
            Err(_) => {
                result.ok = false;
            }
        }
    }

    // 1. Pull `/api/v1/cabinet/evals` (run one-time full pull until `evals_model_ver_migrated=91`
    // so all V7->V9.1 recalculated cloud evals refresh inside global and open `.pddb` caches).
    let force_evals = force || !evals_migrated_v91;
    let skip_evals = !force_evals
        && evals_since_ms > 0
        && hints
            .and_then(|h| h.evals_updated_at_ms)
            .is_some_and(|rm| rm <= evals_last_remote_ms)
        && (hints.and_then(|h| h.evals_count).unwrap_or(0) == 0 || local_evals_count > 0);

    if !skip_evals {
        let mut cursor: Option<String> = None;
        let mut evals_all_ok = true;
        let mut max_updated_ms = if force_evals { 0 } else { evals_since_ms };
        for _page in 0..200 {
            let mut url = format!("{base_url}/api/v1/cabinet/evals?limit=50&include_raw=1&include_payload=1");
            if !force_evals && evals_since_ms > 0 {
                url.push_str(&format!("&since={evals_since_ms}"));
            }
            if let Some(ref c) = cursor {
                url.push_str(&format!("&cursor={}", url_encode_query_param(c)));
            }
            let Ok(resp) = state
                .bulochka_http
                .get(&url)
                .header("Authorization", format!("Bearer {api_key}"))
                .header("Accept", "application/json")
                .send()
                .await
            else {
                evals_all_ok = false;
                result.ok = false;
                break;
            };
            let st_code = resp.status().as_u16();
            if st_code == 401 || st_code == 403 {
                return Err(ApiError::bad_request(
                    "API-ключ отклонён или отозван на bulochka.gg",
                ));
            }
            if st_code == 404 {
                evals_all_ok = false;
                break;
            }
            if st_code >= 400 {
                evals_all_ok = false;
                result.ok = false;
                break;
            }
            let Ok(page_json) = resp.json::<serde_json::Value>().await else {
                evals_all_ok = false;
                result.ok = false;
                break;
            };
            if let Some(m) = page_json.get("max_updated_at_ms").and_then(|x| x.as_i64()) {
                max_updated_ms = max_updated_ms.max(m);
            }
            let evals_arr = page_json
                .get("evals")
                .and_then(|x| x.as_array())
                .cloned()
                .unwrap_or_default();
            if !evals_arr.is_empty() {
                let st_p = state.clone();
                let db_p = active_db.cloned();
                let cnt = tokio::task::spawn_blocking(
                    move || -> ApiResult<u64> {
                        let (c, local_mirrors) = parse_eval_page_into_cabinet(&st_p, &evals_arr)?;
                        if let Some((ref db_path_ref, ref db_arc_ref)) = db_p {
                            if !local_mirrors.is_empty() {
                                let active_key = normalize_study_db_path_key(db_path_ref);
                                if let Ok(db) = db_arc_ref.read() {
                                    if !db.is_read_only() {
                                        let dedup_keys: HashSet<u64> = local_mirrors
                                            .iter()
                                            .filter_map(|(g, _)| (g.dedup_key != 0).then_some(g.dedup_key))
                                            .collect();
                                        let mut cand_pids: Vec<u64> = Vec::new();
                                        if !dedup_keys.is_empty() {
                                            let mut seen_nicks: HashSet<String> = HashSet::new();
                                            for (g, _) in &local_mirrors {
                                                let hn = g.hero_nick.trim();
                                                if !hn.is_empty() && seen_nicks.insert(hn.to_ascii_lowercase()) {
                                                    for r in ALL_ROOMS {
                                                        if let Ok(Some(pid)) = db.resolve_player_id(r, hn) {
                                                            cand_pids.push(pid);
                                                        }
                                                    }
                                                }
                                            }
                                            for r in ALL_ROOMS {
                                                if let Ok(Some(pid)) = db.resolve_player_id(r, "Hero") {
                                                    cand_pids.push(pid);
                                                }
                                            }
                                            cand_pids.sort_unstable();
                                            cand_pids.dedup();
                                        }
                                        let mut dk_to_uid = if !cand_pids.is_empty() && !dedup_keys.is_empty() {
                                            db.lookup_hand_uids_by_dedup_keys_for_players(&cand_pids, &dedup_keys)
                                        } else {
                                            HashMap::new()
                                        };
                                        if db.fast_live_hand_count() <= 2_000_000 && !dedup_keys.is_empty() {
                                            let missing_dks: HashSet<u64> = dedup_keys
                                                .iter()
                                                .copied()
                                                .filter(|dk| !dk_to_uid.contains_key(dk))
                                                .collect();
                                            if !missing_dks.is_empty() {
                                                dk_to_uid.extend(db.lookup_hand_uids_by_dedup_keys(&missing_dks)?);
                                            }
                                        }
                                        for (g, overwrite_flags) in local_mirrors {
                                            let hit = if g.source_db_path == active_key
                                                && g.source_hand_uid > 0
                                                && db.get_hand_summary_by_uid(g.source_hand_uid).ok().flatten().is_some()
                                            {
                                                let pid = if g.source_hero_pid > 0 {
                                                    g.source_hero_pid
                                                } else {
                                                    resolve_hero_pid_in_hand(
                                                        &db,
                                                        g.source_hand_uid,
                                                        (!g.hero_nick.trim().is_empty()).then_some(g.hero_nick.as_str()),
                                                        0,
                                                    )
                                                };
                                                Some((g.source_hand_uid, pid))
                                            } else if let Some(&uid) = (g.dedup_key != 0)
                                                .then(|| dk_to_uid.get(&g.dedup_key))
                                                .flatten()
                                            {
                                                let pid = resolve_hero_pid_in_hand(
                                                    &db,
                                                    uid,
                                                    (!g.hero_nick.trim().is_empty()).then_some(g.hero_nick.as_str()),
                                                    0,
                                                );
                                                Some((uid, pid))
                                            } else {
                                                None
                                            };
                                            if let Some((uid, pid)) = hit {
                                                let should_write = match db.get_bulochka_hand_eval(uid, Some(pid)).ok().flatten() {
                                                    None => true,
                                                    Some(cur) => {
                                                        let g_ver = extract_payload_model_ver(&g.payload_json);
                                                        let c_ver = extract_payload_model_ver(&cur.payload_json);
                                                        eval_candidate_beats_current(
                                                            &g.source,
                                                            g_ver,
                                                            g.updated_at,
                                                            &cur.source,
                                                            c_ver,
                                                            cur.updated_at,
                                                        ) || (g.source == cur.source && g_ver >= c_ver && g.updated_at == cur.updated_at)
                                                    }
                                                };
                                                if should_write {
                                                    let lrec = global_eval_to_local_record(&g, uid, pid);
                                                    let _ = db.upsert_bulochka_hand_eval_with_flags(&lrec, overwrite_flags);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Ok(c)
                    },
                )
                .await
                .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
                result.evals_synced += cnt;
            }
            let has_more = page_json
                .get("has_more")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            let next_c = page_json
                .get("next_cursor")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            if !has_more || next_c.is_none() {
                break;
            }
            cursor = next_c;
        }
        if evals_all_ok {
            let st_save = state.clone();
            let cs_save = cloud_scope.clone();
            let new_last_rm = hints
                .and_then(|h| h.evals_updated_at_ms)
                .unwrap_or(max_updated_ms)
                .max(max_updated_ms);
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(store) = st_save.bulochka_cabinet.lock() {
                    let _ = store.set_cloud_sync_value(
                        &cs_save,
                        "evals_model_ver_migrated",
                        "91",
                    );
                    if max_updated_ms > 0 {
                        let _ = store.set_cloud_sync_value(
                            &cs_save,
                            "evals_since_ms",
                            &max_updated_ms.to_string(),
                        );
                        let _ = store.set_cloud_sync_value(
                            &cs_save,
                            "evals_last_remote_updated_at_ms",
                            &new_last_rm.to_string(),
                        );
                    }
                }
            })
            .await;
        }
    }

    // 2. Pull `/api/v1/cabinet/study-sets` (metadata sync ONLY — never push local HHs in background)
    let skip_sets = flushed_deletes == 0
        && !force
        && sets_since_ms > 0
        && hints
            .and_then(|h| h.study_sets_updated_at_ms)
            .is_some_and(|rm| rm <= sets_last_remote_ms)
        && (hints.and_then(|h| h.study_sets_count).unwrap_or(0) == 0 || local_sets_count > 0);

    if !skip_sets {
        let mut cursor: Option<String> = None;
        let mut sets_all_ok = true;
        let mut reached_end = false;
        let mut max_sets_ms = sets_since_ms;
        for _page in 0..5000 {
            let mut url = format!("{base_url}/api/v1/cabinet/study-sets?limit=10&include_hands=1");
            if !force && sets_since_ms > 0 {
                url.push_str(&format!("&since={sets_since_ms}"));
            }
            if let Some(ref c) = cursor {
                url.push_str(&format!("&cursor={}", url_encode_query_param(c)));
            }
            let Ok(resp) = state
                .bulochka_http
                .get(&url)
                .header("Authorization", format!("Bearer {api_key}"))
                .header("Accept", "application/json")
                .send()
                .await
            else {
                sets_all_ok = false;
                result.ok = false;
                break;
            };
            let st_code = resp.status().as_u16();
            if st_code == 401 || st_code == 403 {
                return Err(ApiError::bad_request(
                    "API-ключ отклонён или отозван на bulochka.gg",
                ));
            }
            if st_code == 404 {
                sets_all_ok = false;
                break;
            }
            if st_code >= 400 {
                sets_all_ok = false;
                result.ok = false;
                break;
            }
            let Ok(page_json) = resp.json::<serde_json::Value>().await else {
                sets_all_ok = false;
                result.ok = false;
                break;
            };
            if let Some(m) = page_json.get("max_updated_at_ms").and_then(|x| x.as_i64()) {
                max_sets_ms = max_sets_ms.max(m);
            }
            let sets_arr = page_json
                .get("study_sets")
                .and_then(|x| x.as_array())
                .cloned()
                .unwrap_or_default();
            if !sets_arr.is_empty() {
                let st_p = state.clone();
                let db_p = active_db.cloned();
                let (pulled, deleted_cnt) =
                    tokio::task::spawn_blocking(move || -> ApiResult<(u64, u64)> {
                        let mut pulled = 0u64;
                        let mut deleted_ids: Vec<String> = Vec::new();
                        {
                            let mut store = st_p
                                .bulochka_cabinet
                                .lock()
                                .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
                            let pk_map = store.list_global_eval_pay_keys()?;
                            let pending_del_set: HashSet<String> = store
                                .list_pending_study_set_deletes()
                                .unwrap_or_default()
                                .into_iter()
                                .collect();
                            for s in &sets_arr {
                                let Some(set_id) = s
                                    .get("set_id")
                                    .and_then(|x| x.as_str())
                                    .map(str::trim)
                                    .filter(|id| is_valid_cloud_set_id(id))
                                    .map(String::from)
                                else {
                                    continue;
                                };
                                let is_deleted = s
                                    .get("deleted")
                                    .and_then(|x| x.as_bool())
                                    .unwrap_or(false);
                                if is_deleted {
                                    if let Ok(mut m) = st_p.active_study_cancels.lock() {
                                        if let Some(flag) = m.remove(&set_id) {
                                            flag.store(true, Ordering::Relaxed);
                                        }
                                    }
                                    let _ = store.delete_global_study_set(&set_id)?;
                                    let _ = store.remove_pending_study_set_delete(&set_id);
                                    deleted_ids.push(set_id);
                                    continue;
                                }
                                if pending_del_set.contains(&set_id) {
                                    continue;
                                }
                                let created_ms =
                                    s.get("created_at_ms").and_then(|x| x.as_i64()).unwrap_or(0);
                                let updated_ms =
                                    s.get("updated_at_ms").and_then(|x| x.as_i64()).unwrap_or(0);
                                let rec = BulochkaStudySetRecord {
                                    set_id: set_id.clone(),
                                    name: s
                                        .get("name")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or(&set_id)
                                        .to_string(),
                                    mode: s
                                        .get("mode")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("study_all")
                                        .to_string(),
                                    subject_label: s
                                        .get("subject_label")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                    hero_player_id: 0,
                                    alias_id: None,
                                    focus_street: s
                                        .get("focus_street")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                    stat_id: s
                                        .get("stat_id")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                    remote_upload_id: s
                                        .get("remote_upload_id")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                    status: s
                                        .get("status")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("done")
                                        .to_string(),
                                    total_hands: s
                                        .get("total_hands")
                                        .and_then(|x| x.as_u64())
                                        .unwrap_or(0),
                                    done_hands: s
                                        .get("done_hands")
                                        .and_then(|x| x.as_u64())
                                        .unwrap_or(0),
                                    cached_hands: s
                                        .get("cached_hands")
                                        .and_then(|x| x.as_u64())
                                        .unwrap_or(0),
                                    failed_hands: s
                                        .get("failed_hands")
                                        .and_then(|x| x.as_u64())
                                        .unwrap_or(0),
                                    charged_hands: s
                                        .get("charged_hands")
                                        .and_then(|x| x.as_u64())
                                        .unwrap_or(0),
                                    error_text: s
                                        .get("error_text")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                    created_at: (created_ms / 1000).max(0),
                                    updated_at: (updated_ms / 1000).max(0),
                                };
                                store.upsert_global_study_set(&rec, "")?;
                                let _ =
                                    store.set_study_set_remote_updated_at(&set_id, updated_ms);

                                if let Some(hands_arr) =
                                    s.get("hands").and_then(|x| x.as_array())
                                {
                                    let existing_rows =
                                        store.list_global_study_set_hands(&set_id).unwrap_or_default();
                                    let mut existing_raw_by_ek: HashMap<String, String> =
                                        HashMap::new();
                                    let mut existing_ids_by_ek: HashMap<String, (u64, u64)> =
                                        HashMap::new();
                                    for er in existing_rows {
                                        if !er.raw_text.trim().is_empty() {
                                            existing_raw_by_ek
                                                .insert(er.eval_key.clone(), er.raw_text);
                                        }
                                        if er.hand_uid > 0 {
                                            existing_ids_by_ek.insert(
                                                er.eval_key,
                                                (er.hand_uid, er.hero_player_id),
                                            );
                                        }
                                    }
                                    let mut rows = Vec::with_capacity(hands_arr.len());
                                    for (idx, h) in hands_arr.iter().enumerate() {
                                        let pay_key = h
                                            .get("pay_key")
                                            .and_then(|x| x.as_str())
                                            .unwrap_or("")
                                            .trim();
                                        let remote_ek = h
                                            .get("eval_key")
                                            .and_then(|x| x.as_str())
                                            .unwrap_or("")
                                            .trim();
                                        let hand_id = h
                                            .get("hand_id")
                                            .and_then(|x| x.as_str())
                                            .unwrap_or("")
                                            .trim()
                                            .to_string();
                                        let room = h
                                            .get("room")
                                            .and_then(|x| x.as_str())
                                            .unwrap_or("")
                                            .trim()
                                            .to_string();
                                        let hero_nick = h
                                            .get("hero_nick")
                                            .and_then(|x| x.as_str())
                                            .unwrap_or("")
                                            .trim()
                                            .to_string();
                                        let dk = if !hand_id.is_empty() {
                                            parse_remote_room(Some(&room))
                                                .map(|r| compute_hand_dedup_key(r, &hand_id))
                                                .unwrap_or(0)
                                        } else {
                                            0
                                        };
                                        let resolved_ek = if !pay_key.is_empty() {
                                            pk_map
                                                .get(pay_key)
                                                .cloned()
                                                .unwrap_or_else(|| {
                                                    if !remote_ek.is_empty() {
                                                        remote_ek.to_string()
                                                    } else if dk != 0 {
                                                        compute_global_eval_key(
                                                            dk,
                                                            &hand_id,
                                                            &hero_nick,
                                                            "",
                                                            0,
                                                            0,
                                                        )
                                                    } else {
                                                        pay_key.to_string()
                                                    }
                                                })
                                        } else if !remote_ek.is_empty() {
                                            remote_ek.to_string()
                                        } else {
                                            compute_global_eval_key(
                                                dk,
                                                &hand_id,
                                                &hero_nick,
                                                "",
                                                idx as u64 + 1,
                                                0,
                                            )
                                        };
                                        let existing_raw = existing_raw_by_ek
                                            .get(&resolved_ek)
                                            .cloned()
                                            .or_else(|| {
                                                store
                                                    .get_global_hand_eval(&resolved_ek)
                                                    .ok()
                                                    .flatten()
                                                    .map(|e| e.raw_text)
                                                    .filter(|r| !r.trim().is_empty())
                                            })
                                            .unwrap_or_default();
                                        let (uid_kept, pid_kept) = existing_ids_by_ek
                                            .get(&resolved_ek)
                                            .copied()
                                            .unwrap_or((0, 0));
                                        let ts_raw = h
                                            .get("timestamp_utc")
                                            .and_then(|x| x.as_i64())
                                            .unwrap_or(0);
                                        let ts_sec = if ts_raw > 4_102_444_800 {
                                            ts_raw / 1000
                                        } else {
                                            ts_raw.max(0)
                                        };
                                        rows.push(BulochkaGlobalStudySetHandRecord {
                                            set_id: set_id.clone(),
                                            ord: h
                                                .get("ord")
                                                .and_then(|x| x.as_u64())
                                                .map(|n| n as u32)
                                                .unwrap_or(idx as u32),
                                            eval_key: resolved_ek,
                                            hand_uid: uid_kept,
                                            hero_player_id: pid_kept,
                                            dedup_key: dk,
                                            room_hand_id: hand_id,
                                            room,
                                            hero_nick,
                                            position: h
                                                .get("position")
                                                .and_then(|x| x.as_str())
                                                .unwrap_or("")
                                                .to_string(),
                                            hole_cards: h
                                                .get("hole_cards")
                                                .and_then(|x| x.as_str())
                                                .unwrap_or("")
                                                .to_string(),
                                            board_cards: h
                                                .get("board_cards")
                                                .and_then(|x| x.as_str())
                                                .unwrap_or("")
                                                .to_string(),
                                            timestamp_utc: ts_sec,
                                            net_bb: h
                                                .get("net_bb")
                                                .and_then(|x| x.as_f64())
                                                .unwrap_or(0.0),
                                            raw_text: existing_raw,
                                            status: h
                                                .get("status")
                                                .and_then(|x| x.as_str())
                                                .unwrap_or("done")
                                                .to_string(),
                                            error_text: h
                                                .get("error_text")
                                                .and_then(|x| x.as_str())
                                                .unwrap_or("")
                                                .to_string(),
                                        });
                                    }
                                    store.replace_global_study_set_hands(&set_id, &rows)?;
                                }
                                pulled += 1;
                            }
                        }
                        if !deleted_ids.is_empty() {
                            if let Some((_, db_arc)) = db_p {
                                if let Ok(db) = db_arc.read() {
                                    if !db.is_read_only() {
                                        for sid in &deleted_ids {
                                            let _ = db.delete_bulochka_study_set(sid);
                                        }
                                    }
                                }
                            }
                        }
                        Ok((pulled, deleted_ids.len() as u64))
                    })
                    .await
                    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
                result.study_sets_pulled += pulled;
                result.study_sets_deleted += deleted_cnt;
            }
            let has_more = page_json
                .get("has_more")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            let next_c = page_json
                .get("next_cursor")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            if !has_more || next_c.is_none() {
                reached_end = true;
                break;
            }
            if next_c.as_deref() == cursor.as_deref() {
                sets_all_ok = false;
                result.ok = false;
                break;
            }
            cursor = next_c;
        }
        if !reached_end {
            sets_all_ok = false;
        }
        if sets_all_ok && max_sets_ms > 0 {
            let st_save = state.clone();
            let cs_save = cloud_scope.clone();
            let new_last_rm = hints
                .and_then(|h| h.study_sets_updated_at_ms)
                .unwrap_or(max_sets_ms)
                .max(max_sets_ms);
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(store) = st_save.bulochka_cabinet.lock() {
                    let _ = store.set_cloud_sync_value(
                        &cs_save,
                        "study_sets_since_ms",
                        &max_sets_ms.to_string(),
                    );
                    let _ = store.set_cloud_sync_value(
                        &cs_save,
                        "study_sets_last_remote_updated_at_ms",
                        &new_last_rm.to_string(),
                    );
                }
            })
            .await;
        }
    }

    // 3. Push unsynced or locally-newer study sets to cloud
    let st_list = state.clone();
    let to_push: Vec<(String, bool)> =
        tokio::task::spawn_blocking(move || -> ApiResult<Vec<(String, bool)>> {
            let store = st_list
                .bulochka_cabinet
                .lock()
                .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
            let sets = store.list_global_study_sets(0)?;
            let remote_ts_map = store.list_study_set_remote_timestamps()?;
            let mut out = Vec::new();
            for s in sets {
                if !is_valid_cloud_set_id(&s.set_id) {
                    continue;
                }
                let remote_ms = remote_ts_map.get(&s.set_id).copied().unwrap_or(0);
                if remote_ms == 0 || s.updated_at.saturating_mul(1000) > remote_ms + 2_000 {
                    out.push((s.set_id, remote_ms == 0 || force));
                }
            }
            Ok(out)
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    for (sid, include_hands) in to_push {
        if push_study_set_to_cloud(
            state.clone(),
            base_url.to_string(),
            api_key.to_string(),
            sid,
            include_hands,
        )
        .await
        {
            result.study_sets_pushed += 1;
        }
    }

    Ok(result)
}

struct LoadedStudyHand {
    hero_nick: String,
    hole_cards: String,
    raw_text: String,
    dedup_key: u64,
    room: String,
    room_hand_id: String,
    timestamp_utc: i64,
    source_db_path: String,
    hand_uid: u64,
    hero_player_id: u64,
    eval_meta: Option<BulochkaGlobalEvalRecord>,
    fallback_payload_json: Option<String>,
    fallback_worst_zone: String,
    fallback_primary_topic: String,
    fallback_primary_street: String,
    fallback_hero_dec_index: u32,
    fallback_min_hero_prob: f64,
    fallback_reviewed: bool,
    fallback_starred: bool,
    fallback_updated_at: i64,
}

fn load_global_study_hand_inner(
    state: &AppState,
    eval_key: &str,
    scope_key_opt: Option<&str>,
) -> ApiResult<Option<LoadedStudyHand>> {
    let store = state
        .bulochka_cabinet
        .lock()
        .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
    let eval_opt = store.get_global_hand_eval(eval_key)?;
    let set_hand_opt = store.get_global_study_set_hand_by_eval_key(eval_key)?;
    if eval_opt.is_none() && set_hand_opt.is_none() {
        return Ok(None);
    }

    let hero_nick = eval_opt
        .as_ref()
        .map(|e| e.hero_nick.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            set_hand_opt
                .as_ref()
                .map(|h| h.hero_nick.clone())
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_default();
    let hole_cards = eval_opt
        .as_ref()
        .map(|e| e.hole_cards.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| set_hand_opt.as_ref().map(|h| h.hole_cards.clone()))
        .unwrap_or_default();
    let mut raw_text = eval_opt
        .as_ref()
        .map(|e| e.raw_text.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            set_hand_opt
                .as_ref()
                .map(|h| h.raw_text.clone())
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_default();
    let dedup_key = eval_opt
        .as_ref()
        .map(|e| e.dedup_key)
        .filter(|&k| k != 0)
        .or_else(|| set_hand_opt.as_ref().map(|h| h.dedup_key))
        .unwrap_or(0);
    let room = eval_opt
        .as_ref()
        .map(|e| e.room.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            set_hand_opt
                .as_ref()
                .map(|h| h.room.clone())
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_default();
    let room_hand_id = eval_opt
        .as_ref()
        .map(|e| e.room_hand_id.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| set_hand_opt.as_ref().map(|h| h.room_hand_id.clone()))
        .unwrap_or_default();
    let timestamp_utc = eval_opt
        .as_ref()
        .map(|e| e.timestamp_utc)
        .filter(|&t| t > 0)
        .or_else(|| set_hand_opt.as_ref().map(|h| h.timestamp_utc))
        .unwrap_or(0);
    let source_db_path = eval_opt
        .as_ref()
        .map(|e| e.source_db_path.clone())
        .unwrap_or_default();
    let hand_uid = eval_opt
        .as_ref()
        .map(|e| e.source_hand_uid)
        .filter(|&u| u > 0)
        .or_else(|| set_hand_opt.as_ref().map(|h| h.hand_uid))
        .unwrap_or(0);
    let hero_player_id = eval_opt
        .as_ref()
        .map(|e| e.source_hero_pid)
        .filter(|&p| p > 0)
        .or_else(|| set_hand_opt.as_ref().map(|h| h.hero_player_id))
        .unwrap_or(0);

    let mut cab_fallback: Option<BulochkaCabinetMistakeRecord> = None;
    if eval_opt.is_none() || raw_text.trim().is_empty() {
        if let Some(sk) = scope_key_opt {
            let coach_mode = state
                .bulochka_account_cache
                .lock()
                .ok()
                .and_then(|c| c.as_ref().map(|a| a.coach_mode))
                .unwrap_or(false);
            let hn_opt = (!hero_nick.trim().is_empty()).then_some(hero_nick.as_str());
            let cab_allow_alias =
                (!coach_mode && hn_opt.is_none()) || hero_nick.trim().eq_ignore_ascii_case("Hero");
            let cab_dks = collect_candidate_dedups(
                dedup_key,
                (!room.trim().is_empty()).then_some(room.as_str()),
                (!room_hand_id.trim().is_empty()).then_some(room_hand_id.as_str()),
            );
            let cab_rids: Vec<String> = (!room_hand_id.trim().is_empty())
                .then(|| vec![room_hand_id.clone()])
                .unwrap_or_default();
            if let Ok(Some(cab)) = store.find_cabinet_mistake_for_local_hand(
                sk,
                &cab_dks,
                &cab_rids,
                hn_opt,
                cab_allow_alias,
                &[],
            ) {
                if raw_text.trim().is_empty() && !cab.raw_text.trim().is_empty() {
                    raw_text = cab.raw_text.clone();
                }
                cab_fallback = Some(cab);
            }
        }
    }

    let (fb_pj, fb_wz, fb_pt, fb_ps, fb_idx, fb_prob, fb_rev, fb_star, fb_upd) =
        if let Some(ref e) = eval_opt {
            (
                Some(e.payload_json.clone()),
                e.worst_zone.clone(),
                e.primary_topic.clone(),
                e.primary_street.clone(),
                e.hero_dec_index,
                e.min_hero_prob,
                e.reviewed,
                e.starred,
                e.updated_at,
            )
        } else if let Some(ref cab) = cab_fallback {
            (
                Some(cab.payload_json.clone()),
                cab.worst_zone.clone(),
                cab.primary_topic.clone(),
                cab.primary_street.clone(),
                cab.hero_dec_index,
                cab.min_hero_prob,
                cab.reviewed,
                cab.starred,
                cab.updated_at,
            )
        } else {
            (
                None,
                String::new(),
                String::new(),
                String::new(),
                0,
                1.0,
                false,
                false,
                timestamp_utc,
            )
        };

    Ok(Some(LoadedStudyHand {
        hero_nick,
        hole_cards,
        raw_text,
        dedup_key,
        room,
        room_hand_id,
        timestamp_utc,
        source_db_path,
        hand_uid,
        hero_player_id,
        eval_meta: eval_opt,
        fallback_payload_json: fb_pj,
        fallback_worst_zone: fb_wz,
        fallback_primary_topic: fb_pt,
        fallback_primary_street: fb_ps,
        fallback_hero_dec_index: fb_idx,
        fallback_min_hero_prob: fb_prob,
        fallback_reviewed: fb_rev,
        fallback_starred: fb_star,
        fallback_updated_at: fb_upd,
    }))
}

pub async fn get_study_hand(
    State(state): State<Arc<AppState>>,
    AxumPath(eval_key): AxumPath<String>,
) -> ApiResult<Json<HandDetailResponse>> {
    let scope_key_opt = cabinet_scope_key_from_state(&state, None).ok().flatten();
    let active_db = active_db_opt(&state);
    let state_cl = state.clone();
    let key = eval_key.trim().to_string();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<HandDetailResponse> {
        ensure_all_known_study_dbs_migrated(&state_cl);
        let loaded = load_global_study_hand_inner(&state_cl, &key, scope_key_opt.as_deref())?
            .ok_or_else(|| ApiError::not_found(format!("study hand {key} not found")))?;

        let target_nick = (!loaded.hero_nick.trim().is_empty()).then_some(loaded.hero_nick.as_str());
        if !loaded.raw_text.trim().is_empty() {
            let (mut canonical, _) =
                crate::importer::process_hand_chunk(vec![loaded.raw_text.clone()], true, 1);
            if let Some(mut ch) = canonical.pop() {
                if !loaded.hole_cards.trim().is_empty() {
                    let parsed_hole = pd_model::HoleCards::parse_tokens(&loaded.hole_cards);
                    if parsed_hole.len >= 2 {
                        let hero_idx = target_nick
                            .and_then(|tn| {
                                ch.players
                                    .iter()
                                    .position(|p| p.player_name.eq_ignore_ascii_case(tn))
                            })
                            .or_else(|| {
                                ch.players
                                    .iter()
                                    .position(|p| (p.rec.preflop_flags & pf_flags::IS_HERO) != 0)
                            });
                        if let Some(idx) = hero_idx {
                            if ch.players[idx].rec.hole_len == 0 {
                                ch.players[idx].rec.hole_len = parsed_hole.len;
                                ch.players[idx].rec.hole_cards = parsed_hole.cards.map(|c| c.0);
                                ch.players[idx].rec.preflop_flags |= pf_flags::HAS_HOLE_CARDS;
                            }
                        }
                    }
                }
                let mut detail =
                    crate::handlers_hands::build_hand_detail_from_canonical(&ch, target_nick)?;
                enrich_hand_detail_from_bulochka_payload(
                    &mut detail,
                    loaded.fallback_payload_json.as_deref().unwrap_or(""),
                    &loaded.room,
                    &loaded.room_hand_id,
                );
                return Ok(detail);
            }
        }

        if let Some((active_path, db_arc)) = active_db {
            let active_key = normalize_study_db_path_key(&active_path);
            if let Ok(db) = db_arc.read() {
                let mut uid_hit: Option<u64> = None;
                if active_key == loaded.source_db_path && loaded.hand_uid > 0 {
                    uid_hit = Some(loaded.hand_uid);
                }
                if uid_hit.is_none() && loaded.dedup_key != 0 && db.fast_live_hand_count() <= 2_000_000 {
                    let ks = HashSet::from([loaded.dedup_key]);
                    uid_hit = db
                        .lookup_hand_uids_by_dedup_keys(&ks)?
                        .get(&loaded.dedup_key)
                        .copied();
                }
                if uid_hit.is_none() && !loaded.room_hand_id.trim().is_empty() {
                    if let Ok(Some((uid, _))) =
                        db.lookup_bulochka_sent_hand_by_room_id(None, &loaded.room_hand_id)
                    {
                        uid_hit = Some(uid);
                    }
                }
                if let Some(uid) = uid_hit {
                    if let Ok(Some(stored)) = db.get_hand_by_uid(uid) {
                        let target_pid = target_nick
                            .map(|tn| resolve_hero_pid_in_hand(&db, uid, Some(tn), loaded.hero_player_id))
                            .or((loaded.hero_player_id > 0).then_some(loaded.hero_player_id));
                        let mut detail = crate::handlers_hands::build_hand_detail_from_stored(
                            &db,
                            &stored,
                            target_pid,
                        )?;
                        enrich_hand_detail_from_bulochka_payload(
                            &mut detail,
                            loaded.fallback_payload_json.as_deref().unwrap_or(""),
                            &loaded.room,
                            &loaded.room_hand_id,
                        );
                        return Ok(detail);
                    }
                }
            }
        }

        Err(ApiError::bad_request(
            "Для этой раздачи нет сохранённого текста hand_history",
        ))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn get_study_hand_state(
    State(state): State<Arc<AppState>>,
    AxumPath(eval_key): AxumPath<String>,
) -> ApiResult<Json<BulochkaHandStateResponse>> {
    let scope_key_opt = cabinet_scope_key_from_state(&state, None).ok().flatten();
    let (min_age_minutes, coach_mode) = state
        .bulochka_account_cache
        .lock()
        .ok()
        .and_then(|c| c.as_ref().map(|a| (a.limits.evaluate_min_age_minutes, a.coach_mode)))
        .unwrap_or((DEFAULT_EVAL_MIN_AGE_MINUTES, false));
    let state_cl = state.clone();
    let key = eval_key.trim().to_string();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<BulochkaHandStateResponse> {
        ensure_all_known_study_dbs_migrated(&state_cl);
        ensure_all_known_db_asks_migrated(&state_cl);
        let loaded = load_global_study_hand_inner(&state_cl, &key, scope_key_opt.as_deref())?
            .ok_or_else(|| ApiError::not_found(format!("study hand {key} not found")))?;

        let study_dedups = collect_candidate_dedups(
            loaded.dedup_key,
            (!loaded.room.trim().is_empty()).then_some(loaded.room.as_str()),
            (!loaded.room_hand_id.trim().is_empty()).then_some(loaded.room_hand_id.as_str()),
        );
        let cab_asks = {
            let store = state_cl
                .bulochka_cabinet
                .lock()
                .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
            let study_hn_opt =
                (!loaded.hero_nick.trim().is_empty()).then_some(loaded.hero_nick.as_str());
            let study_allow_alias = (!coach_mode && study_hn_opt.is_none())
                || loaded.hero_nick.trim().eq_ignore_ascii_case("Hero");
            let study_rids: Vec<String> = (!loaded.room_hand_id.trim().is_empty())
                .then(|| vec![loaded.room_hand_id.clone()])
                .unwrap_or_default();
            let matched_cab = if let Some(ref sk) = scope_key_opt {
                store
                    .find_cabinet_mistake_for_local_hand(
                        sk,
                        &study_dedups,
                        &study_rids,
                        study_hn_opt,
                        study_allow_alias,
                        &[],
                    )
                    .ok()
                    .flatten()
                    .map(|c| (sk.clone(), c.remote_hand_id))
            } else {
                None
            };
            store.list_asks_for_hand_strict(
                matched_cab.as_ref().map(|(s, _)| s.as_str()),
                matched_cab.as_ref().map(|(_, r)| r.as_str()),
                Some(&key),
                &study_dedups,
                (!loaded.room_hand_id.trim().is_empty()).then_some(loaded.room_hand_id.as_str()),
                study_hn_opt,
                study_allow_alias,
                &[],
            )?
        };

        let mut payload = loaded
            .fallback_payload_json
            .as_deref()
            .and_then(|pj| serde_json::from_str::<BulochkaEvalPayload>(pj).ok());
        if let Some(ref mut p) = payload {
            normalize_and_sort_eval_decisions(&mut p.decisions);
        }
        let age_minutes = if loaded.timestamp_utc > 0 {
            ((now_unix_secs() - loaded.timestamp_utc) / 60).max(0)
        } else {
            min_age_minutes as i64
        };
        let can_ask = !loaded.raw_text.trim().is_empty();
        let reason = (!can_ask).then(|| "Нет текста раздачи (hand_history)".to_string());
        let eligibility = HandEligibilityDto {
            is_mtt_nlh: true,
            is_supported_nlh: true,
            game_format: payload
                .as_ref()
                .and_then(|p| infer_payload_game_format(p).map(String::from)),
            has_hero_cards: !loaded.hole_cards.trim().is_empty(),
            has_hero_decisions: true,
            hero_player_id: (loaded.hero_player_id > 0).then_some(loaded.hero_player_id),
            hero_nick: (!loaded.hero_nick.trim().is_empty()).then_some(loaded.hero_nick.clone()),
            age_minutes,
            min_age_minutes,
            too_fresh_rta: false,
            can_evaluate: false,
            can_ask,
            reason,
        };
        let eval_meta = loaded
            .fallback_payload_json
            .as_ref()
            .map(|pj| BulochkaHandEvalRecord {
                hand_uid: loaded.hand_uid,
                hero_player_id: loaded.hero_player_id,
                source: loaded
                    .eval_meta
                    .as_ref()
                    .map(|e| e.source.clone())
                    .unwrap_or_else(|| "vychitka".to_string()),
                worst_zone: loaded.fallback_worst_zone,
                primary_topic: loaded.fallback_primary_topic,
                primary_street: loaded.fallback_primary_street,
                hero_dec_index: loaded.fallback_hero_dec_index,
                min_hero_prob: loaded.fallback_min_hero_prob,
                reviewed: loaded.fallback_reviewed,
                starred: loaded.fallback_starred,
                payload_json: pj.clone(),
                updated_at: loaded.fallback_updated_at,
            });
        let asks = cab_asks.into_iter().map(cabinet_ask_to_dto).collect();
        Ok(BulochkaHandStateResponse {
            hand_uid: loaded.hand_uid,
            db_uuid: String::new(),
            eligibility,
            eval: payload,
            eval_meta,
            asks,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn ask_study_hand(
    State(state): State<Arc<AppState>>,
    AxumPath(eval_key): AxumPath<String>,
    Json(req): Json<AskHandRequest>,
) -> ApiResult<Json<BulochkaHandAskRecord>> {
    let local = read_local_config(&state)?;
    let api_key = local
        .api_key
        .ok_or_else(|| ApiError::bad_request("Сначала подключите API-ключ bulochka.gg в Настройках"))?;
    let model = req
        .model
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(normalize_ask_model)
        .unwrap_or_else(|| normalize_ask_model(&local.ask_model));
    let effort = req
        .effort
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| local.ask_effort.clone());
    let lang = req
        .lang
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s == "ru" || s == "en")
        .unwrap_or_else(|| state.ui_language());
    let scope_key_opt = Some(cabinet_scope_key(&local.base_url, &api_key, req.player.as_deref()));
    let user_q = req.question.clone().unwrap_or_default().trim().to_string();
    let is_followup = req
        .thread_id
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty());

    let state_cl = state.clone();
    let key = eval_key.trim().to_string();
    let key_cl = key.clone();
    let user_q_cl = user_q.clone();
    let lang_cl = lang.clone();
    let (hero_nick, dedup_key, room_hand_id, prompt_text) = tokio::task::spawn_blocking(
        move || -> ApiResult<(String, u64, String, String)> {
            ensure_all_known_study_dbs_migrated(&state_cl);
            let loaded = load_global_study_hand_inner(&state_cl, &key_cl, scope_key_opt.as_deref())?
                .ok_or_else(|| ApiError::not_found(format!("study hand {key_cl} not found")))?;
            if is_followup {
                let p = build_ask_prompt(&user_q_cl, &lang_cl, None, req.focus_dec_index, "", true)?;
                return Ok((loaded.hero_nick, loaded.dedup_key, loaded.room_hand_id, p));
            }
            if loaded.raw_text.trim().is_empty() {
                return Err(ApiError::bad_request(
                    "Нет текста раздачи (hand_history) — невозможно отправить Булочке",
                ));
            }
            let cached_eval = loaded
                .fallback_payload_json
                .as_deref()
                .and_then(|pj| serde_json::from_str::<BulochkaEvalPayload>(pj).ok());
            let prompt = build_ask_prompt(
                &user_q_cl,
                &lang_cl,
                cached_eval.as_ref(),
                req.focus_dec_index,
                &loaded.raw_text,
                false,
            )?;
            Ok((loaded.hero_nick, loaded.dedup_key, loaded.room_hand_id, prompt))
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let mut body = serde_json::json!({
        "text": prompt_text,
        "model": model,
        "effort": effort,
        "lang": lang,
    });
    if let Some(ref tid) = req.thread_id {
        if !tid.trim().is_empty() {
            body["thread"] = serde_json::Value::String(tid.trim().to_string());
        }
    }

    let url = format!("{}/api/v1/ask", local.base_url);
    let resp = state
        .bulochka_http
        .post(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .json(&body)
        .send()
        .await
        .map_err(|e| ApiError::internal(format!("bulochka.gg недоступен: {e}")))?;

    let status = resp.status().as_u16();
    if status >= 400 {
        let raw = resp.text().await.unwrap_or_default();
        let friendly = extract_api_error_message(&raw)
            .unwrap_or_else(|| format!("Ошибка bulochka.gg ({status}): {raw}"));
        return Err(ApiError::bad_request(friendly));
    }

    let v: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| ApiError::internal(format!("некорректный ответ /api/v1/ask: {e}")))?;
    let ask_id = v
        .get("id")
        .and_then(|x| x.as_str())
        .ok_or_else(|| ApiError::internal("missing ask id from bulochka.gg"))?
        .to_string();
    let thread_id = v
        .get("thread")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let price_credits = v
        .get("price_credits")
        .and_then(|x| x.as_u64())
        .unwrap_or(1) as u32;
    let now = now_unix_secs();

    let display_prompt = if !req.question.as_deref().unwrap_or("").trim().is_empty() {
        req.question.unwrap_or_default().trim().to_string()
    } else if is_followup {
        prompt_text.clone()
    } else {
        "Разобрать раздачу с Булочкой".to_string()
    };

    let cab_rec = BulochkaCabinetAskRecord {
        ask_id: ask_id.clone(),
        scope_key: GLOBAL_STUDY_ASK_SCOPE.to_string(),
        remote_hand_id: key.clone(),
        eval_key: key,
        dedup_key,
        room_hand_id,
        hero_nick,
        thread_id,
        model,
        effort,
        prompt_text: display_prompt,
        status: "running".to_string(),
        answer_md: String::new(),
        answered_by: String::new(),
        price_credits,
        error_text: String::new(),
        created_at: now,
        updated_at: now,
    };

    let cab_save = cab_rec.clone();
    let state_save = state.clone();
    tokio::task::spawn_blocking(move || -> ApiResult<()> {
        let store = state_save
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        store.upsert_cabinet_ask(&cab_save)?;
        Ok(())
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let dto = cabinet_ask_to_dto(cab_rec.clone());
    let st_bg = state.clone();
    let base_bg = local.base_url.clone();
    let key_bg = api_key.clone();
    let mut bg_dto = dto.clone();
    let mut bg_cab = cab_rec;
    tokio::spawn(async move {
        let poll_url = format!("{base_bg}/api/v1/ask/{ask_id}");
        for _ in 0..360 {
            tokio::time::sleep(Duration::from_secs(4)).await;
            let Ok(r) = st_bg
                .bulochka_http
                .get(&poll_url)
                .header("Authorization", format!("Bearer {key_bg}"))
                .send()
                .await
            else {
                continue;
            };
            if !r.status().is_success() {
                continue;
            }
            let Ok(j) = r.json::<serde_json::Value>().await else {
                continue;
            };
            if !apply_ask_poll_response(&st_bg, &j, &mut bg_dto) {
                continue;
            }
            bg_cab.status = bg_dto.status.clone();
            bg_cab.answer_md = bg_dto.answer_md.clone();
            bg_cab.answered_by = bg_dto.answered_by.clone();
            bg_cab.error_text = bg_dto.error_text.clone();
            bg_cab.updated_at = bg_dto.updated_at;
            let to_save = bg_cab.clone();
            let st_w = st_bg.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(store) = st_w.bulochka_cabinet.lock() {
                    let _ = store.upsert_cabinet_ask(&to_save);
                }
            })
            .await;
            break;
        }
    });

    Ok(Json(dto))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_dec(street: &str, action: &str, dec_idx: Option<u32>, zone: &str, topic: Option<&str>, pot: f64) -> BulochkaDecisionDto {
        BulochkaDecisionDto {
            street: street.to_string(),
            pot_bb: pot,
            to_call_bb: 0.0,
            hero_action: action.to_string(),
            models_consensus: "fold".to_string(),
            zone: zone.to_string(),
            hero_dec_index: dec_idx,
            hero_action_prob_avg: None,
            topic: topic.map(String::from),
            decision: None,
            tournament_type: None,
            bounty: None,
            agree: None,
            allin_eff: None,
            models: Vec::new(),
        }
    }

    #[test]
    fn normalize_decisions_sorts_chronologically_and_deduplicates_indices() {
        // Reproduces exact Vychitka bug: mistake (vs3Bet idx=1) arrived before open (idx=0), plus duplicate flop entry!
        let mut decs = vec![
            mk_dec("preflop", "raise", Some(1), "10-20%", Some("vs3Bet"), 12.5),
            mk_dec("preflop", "raise", Some(0), "ok", None, 2.5),
            mk_dec("flop", "bet", Some(2), "ok", None, 18.0),
            mk_dec("flop", "bet", Some(2), "<10%", Some("3BP"), 18.0),
        ];
        normalize_and_sort_eval_decisions(&mut decs);
        assert_eq!(decs.len(), 3);
        assert_eq!(decs[0].hero_dec_index, Some(0));
        assert_eq!(decs[0].zone, "ok");
        assert_eq!(decs[1].hero_dec_index, Some(1));
        assert_eq!(decs[1].topic.as_deref(), Some("vs3Bet"));
        assert_eq!(decs[2].hero_dec_index, Some(2));
        assert_eq!(decs[2].zone, "<10%");
        assert_eq!(decs[2].topic.as_deref(), Some("3BP"));
    }

    #[test]
    fn hero_raw_text_rename_is_token_safe() {
        let raw = "\
Poker Hand #TM1: Tournament #1, Hold'em No Limit - Level1(50/100) - 2024/01/01 12:00:00
Table 'Heroic9' 6-max Seat #1 is the button
Seat 1: Hero (10,000 in chips)
Seat 2: HeroFan (10,000 in chips)
Seat 3: Hero 123 (10,000 in chips)
Hero: posts small blind 50
Hero 123: posts big blind 100
Dealt to Hero [Ah Kd]
Hero: raises 150 to 200
Hero 123: calls 100
Uncalled bet (100) returned to Hero
Hero collected 200 from pot
Hero 123 collected 50 from pot
Seat 1: Hero (button) collected (200)
Seat 3: Hero 123 (big blind) folded on the Flop";
        let out = crate::handlers_db::replace_hero_in_raw_text(raw, "HeroAlpha");
        assert!(out.contains("Table 'Heroic9'"), "table name must NOT be touched");
        assert!(out.contains("Seat 2: HeroFan (10,000 in chips)"), "prefix-matching nick must NOT be touched");
        assert!(out.contains("Seat 3: Hero 123 (10,000 in chips)"), "composite nick 'Hero 123' must NOT be touched");
        assert!(out.contains("Hero 123: posts big blind 100"), "composite nick action must NOT be touched");
        assert!(out.contains("Hero 123: calls 100"), "composite nick call must NOT be touched");
        assert!(out.contains("Hero 123 collected 50 from pot"), "composite nick collected must NOT be touched");
        assert!(out.contains("Seat 3: Hero 123 (big blind) folded on the Flop"), "composite nick summary must NOT be touched");
        assert!(out.contains("Seat 1: HeroAlpha (10,000 in chips)"));
        assert!(out.contains("Dealt to HeroAlpha [Ah Kd]"));
        assert!(out.contains("HeroAlpha: raises 150 to 200"));
        assert!(out.contains("returned to HeroAlpha"));
        assert!(out.contains("HeroAlpha collected 200 from pot"));
        assert!(out.contains("Seat 1: HeroAlpha (button) collected (200)"));
    }

    #[test]
    fn extract_room_hand_id_handles_all_major_rooms() {
        assert_eq!(
            extract_room_hand_id_from_raw("PokerStars Hand #253412345678: Tournament #12345"),
            Some("253412345678".to_string())
        );
        assert_eq!(
            extract_room_hand_id_from_raw("\u{feff}Poker Hand #TM482910234: Tournament #99"),
            Some("TM482910234".to_string())
        );
        assert_eq!(
            extract_room_hand_id_from_raw("Winamax Poker - Tournament \"Monster\" buyIn: 10€ - HandId: #1234567-12-1712345678 - Holdem"),
            Some("1234567-12-1712345678".to_string())
        );
        assert_eq!(
            extract_room_hand_id_from_raw("Winamax HandId:#998877-1-1700000000"),
            Some("998877-1-1700000000".to_string())
        );
        assert_eq!(
            extract_room_hand_id_from_raw("#Game No : 987654321\n***** 888poker Hand History"),
            Some("987654321".to_string())
        );
        assert_eq!(
            extract_room_hand_id_from_raw("***** Hand History for Game 5544332211 *****"),
            Some("5544332211".to_string())
        );
        assert_eq!(
            extract_room_hand_id_from_raw("GAME #1122334455 Texas Hold'em"),
            Some("1122334455".to_string())
        );
        assert_eq!(
            extract_room_hand_id_from_raw("<session><game gamecode=\"918273645\">"),
            Some("918273645".to_string())
        );
        assert_eq!(
            extract_room_hand_id_from_raw("<session><game gamecode='77665544'>"),
            Some("77665544".to_string())
        );
        assert_eq!(
            extract_room_hand_id_from_raw("==== CGG998877 ====\nROUND #123456:"),
            Some("CGG998877".to_string())
        );
        assert_eq!(
            extract_room_hand_id_from_raw("ClubGG Table\nROUND #88776655: Holdem"),
            Some("88776655".to_string())
        );
        assert_eq!(
            extract_room_hand_id_from_raw("Game Hand #2103456789 - Tournament #444"),
            Some("2103456789".to_string())
        );
        assert_eq!(extract_room_hand_id_from_raw(""), None);
    }

    #[test]
    fn cabinet_day_coverage_protects_analyzed_days_and_allows_fresh_evening_hands() {
        let mut days = BTreeMap::new();
        days.insert("2026-11-27".to_string(), 800);
        days.insert("2026-11-28".to_string(), 450);
        // 2026-11-28 12:00:00 UTC = 15:00:00 MSK
        let last_hand_utc = DateTime::parse_from_rfc3339("2026-11-28T12:00:00Z")
            .unwrap()
            .timestamp();
        let cab = BulochkaCabinetState {
            role: "student".into(),
            target: "german".into(),
            label: "german".into(),
            school_auto_upload: true,
            total_hands: 1250,
            first_day: Some("2026-11-27".into()),
            last_day: Some("2026-11-28".into()),
            last_hand_at_ms: Some(last_hand_utc * 1000),
            days: days.clone(),
            ..Default::default()
        };
        let ts_prev_day = DateTime::parse_from_rfc3339("2026-11-27T18:00:00Z").unwrap().timestamp();
        let ts_same_day_before = DateTime::parse_from_rfc3339("2026-11-28T10:00:00Z").unwrap().timestamp();
        let ts_same_day_after = DateTime::parse_from_rfc3339("2026-11-28T16:00:00Z").unwrap().timestamp();
        let ts_next_day = DateTime::parse_from_rfc3339("2026-11-29T10:00:00Z").unwrap().timestamp();

        assert!(is_hand_covered_by_cabinet(&cab, ts_prev_day, 0, 0, Some(800)), "prior covered school day must be excluded");
        assert!(is_hand_covered_by_cabinet(&cab, ts_same_day_before, 0, 0, Some(450)), "hands before watermark on last_day must be excluded");
        assert!(!is_hand_covered_by_cabinet(&cab, ts_same_day_after, 0, 0, Some(450)), "fresh evening hands after watermark must stay NEW");
        assert!(!is_hand_covered_by_cabinet(&cab, ts_next_day, 0, 0, Some(450)), "uncovered next day must stay NEW");

        // Partial today (MSK) without watermark: once local `db_sent_on_day` accounts for >= cab.days[day],
        // remaining/new hands on that day are eligible.
        let cab_no_wm = BulochkaCabinetState {
            last_hand_at_ms: None,
            days,
            ..cab
        };
        assert!(
            is_hand_covered_by_cabinet(&cab_no_wm, ts_same_day_after, 400, 100, Some(350)),
            "partial school day with fewer locally sent hands than cabinet count stays protected"
        );
        assert!(
            !is_hand_covered_by_cabinet(&cab_no_wm, ts_same_day_after, 1250, 450, Some(50)),
            "when all cabinet hands are already in local db_sent_hands, remaining hands stay NEW"
        );
        assert!(
            !is_hand_covered_by_cabinet(&cab_no_wm, ts_same_day_after, 800, 450, Some(50)),
            "when db_sent_on_day covers cab.days[day], remaining hands stay NEW"
        );
    }

    #[test]
    fn spider_partial_h2n5_uploads_and_personal_partial_days_never_block_unsent_hands() {
        // Scenario A: Spider exact repro — personal trial cabinet, 3 H2N5 batches totaling 564 hands across multiple days,
        // 19,103 unsent hands remaining on those same historical days up to 2026-11-23.
        let mut spider_days = BTreeMap::new();
        spider_days.insert("2026-11-05".to_string(), 140);
        spider_days.insert("2026-11-07".to_string(), 220);
        spider_days.insert("2026-11-23".to_string(), 204);
        let spider_cab = BulochkaCabinetState {
            role: "street".into(),
            target: "SpiderA".into(),
            label: "SpiderA".into(),
            school_auto_upload: false,
            total_hands: 564,
            first_day: Some("2026-11-05".into()),
            last_day: Some("2026-11-23".into()),
            last_hand_at_ms: None,
            days: spider_days.clone(),
            ..Default::default()
        };
        let ts_nov05 = DateTime::parse_from_rfc3339("2026-11-05T15:00:00Z").unwrap().timestamp();
        let ts_nov07 = DateTime::parse_from_rfc3339("2026-11-07T15:00:00Z").unwrap().timestamp();
        let ts_nov23 = DateTime::parse_from_rfc3339("2026-11-23T15:00:00Z").unwrap().timestamp();

        // Even with slight per-day drift (e.g. db_sent_on_day=138 vs cab=140), db_sent_total >= 564 unblocks everything.
        assert!(!is_hand_covered_by_cabinet(&spider_cab, ts_nov05, 564, 138, Some(500)));
        assert!(!is_hand_covered_by_cabinet(&spider_cab, ts_nov07, 564, 219, Some(600)));
        assert!(!is_hand_covered_by_cabinet(&spider_cab, ts_nov23, 564, 200, Some(700)));

        // Scenario B: Personal cabinet where 36 extra external/web spot hands exist on Nov 07 besides db_sent,
        // while local DB still has 950 unsent hands on Nov 07 -> partial batch must NOT block the day!
        let spider_cab_extra = BulochkaCabinetState {
            total_hands: 600,
            ..spider_cab
        };
        assert!(!is_hand_covered_by_cabinet(&spider_cab_extra, ts_nov07, 564, 184, Some(950)));

        // Scenario C: Personal cabinet where entire Nov 07 day (900 hands) was uploaded via web (db_sent=0),
        // local DB has 920 unsent hands -> ~98% >= 80%, so day IS protected as covered.
        let mut full_web_days = BTreeMap::new();
        full_web_days.insert("2026-11-07".to_string(), 900);
        let full_web_cab = BulochkaCabinetState {
            role: "street".into(),
            school_auto_upload: false,
            total_hands: 900,
            days: full_web_days,
            ..Default::default()
        };
        assert!(is_hand_covered_by_cabinet(&full_web_cab, ts_nov07, 0, 0, Some(920)));

        // Scenario D: School auto-upload cabinet (`school_auto_upload = true`) keeps full previous school days protected
        // even after H2N5 uploads 450 hands today.
        let mut school_days = BTreeMap::new();
        school_days.insert("2026-11-27".to_string(), 800);
        school_days.insert("2026-11-28".to_string(), 450);
        let school_cab = BulochkaCabinetState {
            role: "student".into(),
            school_auto_upload: true,
            total_hands: 1250,
            last_day: Some("2026-11-28".into()),
            days: school_days,
            ..Default::default()
        };
        let ts_nov27 = DateTime::parse_from_rfc3339("2026-11-27T15:00:00Z").unwrap().timestamp();
        let ts_nov28 = DateTime::parse_from_rfc3339("2026-11-28T15:00:00Z").unwrap().timestamp();
        assert!(is_hand_covered_by_cabinet(&school_cab, ts_nov27, 450, 0, Some(800)));
        assert!(!is_hand_covered_by_cabinet(&school_cab, ts_nov28, 450, 450, Some(120)));
    }

    #[test]
    fn v5060_cash_blocked_in_format_and_legacy_raw_while_zero_ante_mtt_allowed() {
        let mut h = pd_model::HandRec {
            hand_uid: 1,
            dedup_key: 1,
            timestamp_utc: 1_745_000_000,
            sb_units: 5_000,
            bb_units: 10_000,
            ante_units: 0,
            straddle_units: 0,
            rake_units: 0,
            splash_units: 0,
            event_offset: 0,
            upload_id: 1,
            flags: 0,
            buyin_cents: 1_000,
            bounty_pool_cents: 0,
            event_count: 2,
            tournament_level: 1,
            room_id: Room::PokerStars as u8,
            game_type: GameType::Nlh as u8,
            format: GameFormat::Mtt as u8,
            currency: pd_model::Currency::Chips as u8,
            table_max: 6,
            n_players: 6,
            button_seat: 1,
            num_boards: 1,
            board_lens: [0; 3],
            buyin_currency: 0,
            boards: [0xFF; 15],
            _pad1: 0,
            board_texture_bits: 0,
            raw_entry_idx: 0,
        };
        assert!(is_supported_mtt_nlh_format(&h));

        // 1) Rake, real currency, straddle, cashout/splash/bombpot all rejected
        let mut raked = h;
        raked.rake_units = 100;
        assert!(!is_supported_mtt_nlh_format(&raked));

        let mut eur = h;
        eur.currency = pd_model::Currency::Eur as u8;
        assert!(!is_supported_mtt_nlh_format(&eur));

        let mut straddled = h;
        straddled.flags |= hand_flags::HAS_STRADDLE;
        assert!(!is_supported_mtt_nlh_format(&straddled));

        // 2) Legacy Winamax Cash preflop-fold fingerprint rejected
        let mut wmx_legacy_cash = h;
        wmx_legacy_cash.room_id = Room::Winamax as u8;
        wmx_legacy_cash.buyin_cents = 0;
        wmx_legacy_cash.tournament_level = 0;
        wmx_legacy_cash.bounty_pool_cents = 0;
        wmx_legacy_cash.ante_units = 0;
        assert!(!is_supported_mtt_nlh_format(&wmx_legacy_cash));

        // 3) Legacy `.pddb` Mtt-tagged Winamax ESCAPE / Rake raw_text rejected by is_supported_mtt_nlh_stored,
        //    while genuine 0-ante Level-1 Winamax/PS MTT hands remain ACCEPTED!
        h.room_id = Room::Winamax as u8;
        let stored_escape = StoredHand {
            hand: h,
            events: Vec::new(),
            players: Vec::new(),
            raw_text: "Winamax Poker - ESCAPE \"Nevada\" - HandId: #1-1-1 - Holdem no limit (0.25€/0.50€) - 2026/05/01 12:00:00 UTC\n".into(),
            segment_id: 0,
            local_idx: 0,
            room_hand_id_num: 1,
        };
        assert!(!is_supported_mtt_nlh_stored(&stored_escape));

        let stored_rake = StoredHand {
            raw_text: "Winamax Poker - Table - HandId: #1-1-1 - Holdem no limit (1/2)\n*** SUMMARY ***\nTotal pot 10 | Rake 1.50€\n".into(),
            ..stored_escape.clone()
        };
        assert!(!is_supported_mtt_nlh_stored(&stored_rake));

        let stored_valid_wmx_mtt = StoredHand {
            raw_text: "Winamax Poker - Tournament \"Monster\" buyIn: 9€ + 1€ level: 1 - HandId: #1-1-1 - Holdem no limit (50/100)\n*** SUMMARY ***\nTotal pot 150 | No rake\n".into(),
            ..stored_escape
        };
        assert!(is_supported_mtt_nlh_stored(&stored_valid_wmx_mtt));
    }

    #[test]
    fn v5071_tournament_metadata_extraction_and_enrichment() {
        // 1. `parse_mistake_item_to_eval` extracts tournament.{id, name, buyin} and room
        let item = serde_json::json!({
            "hand_id": "TM482910234",
            "room": "GGPoker",
            "played_at": "2026-11-13 20:36 MSK",
            "tournament": {
                "id": "887766",
                "name": "Bounty Hunters Daily Main $54",
                "buyin": "$25+$25+$4 USD"
            },
            "spot": { "street": "flop", "pot_bb": 6.5, "to_call_bb": 0.0 },
            "zone": "<10%",
            "hero_action": "check",
            "models_consensus": "raise",
            "tournament_type": "mtt",
            "bounty": true,
            "models": []
        });
        let parsed = parse_mistake_item_to_eval(&item, &[], &[]).expect("parsed remote mistake");
        assert_eq!(parsed.room.as_deref(), Some("GGPoker"));
        assert_eq!(parsed.payload.remote_room.as_deref(), Some("GGPoker"));
        assert_eq!(parsed.payload.tournament_id.as_deref(), Some("887766"));
        assert_eq!(
            parsed.payload.tournament_name.as_deref(),
            Some("Bounty Hunters Daily Main $54")
        );
        assert_eq!(parsed.payload.tournament_buyin.as_deref(), Some("$25+$25+$4"));

        // 2. Canonical HandDetail builds accurate metadata for PS PKO, GG PKO, GG Mystery & Freezeout
        let ps_pko_hh = "\
PokerStars Hand #746658986548: Tournament #991122334, $9.72+$9.72+$2.16 USD Hold'em No Limit - Level I (200/400) - 2026/11/13 17:36:00 UTC
Table '991122334 12' 6-max Seat #1 is the button
Seat 1: Hero (24500 in chips, $9.72 bounty)
Seat 2: Villain (24000 in chips, $9.72 bounty)
Hero: posts the ante 50
Villain: posts the ante 50
Hero: posts small blind 200
Villain: posts big blind 400
*** HOLE CARDS ***
Dealt to Hero [Kh Qc]
Hero: folds
Uncalled bet (200) returned to Villain
Villain collected 500 from pot
*** SUMMARY ***
Total pot 500 | Rake 0";
        let (mut ch_ps, _) = crate::importer::process_hand_chunk(vec![ps_pko_hh.into()], true, 1);
        let d_ps = crate::handlers_hands::build_hand_detail_from_canonical(
            &ch_ps.pop().expect("PS PKO hand"),
            Some("Hero"),
        )
        .expect("PS PKO detail");
        assert_eq!(d_ps.room_hand_id.as_deref(), Some("746658986548"));
        assert_eq!(d_ps.tournament_id.as_deref(), Some("991122334"));
        assert_eq!(d_ps.tournament_title, None);
        assert_eq!(d_ps.tournament_buyin_raw.as_deref(), Some("$9.72+$9.72+$2.16"));
        assert_eq!(d_ps.tournament_level, 1);
        assert_eq!(d_ps.format, "pko");
        assert!(d_ps.flags.is_pko);

        let gg_mys_hh = "\
Poker Hand #TM482910999: Tournament #776655, Mystery Bounty Main Event $108 Hold'em No Limit - Level8(500/1000) - 2026/11/13 17:36:00
Table '12' 6-max Seat #1 is the button
Seat 1: Hero (50000 in chips)
Seat 2: Villain (50000 in chips)
Hero: posts the ante 100
Villain: posts the ante 100
Hero: posts small blind 500
Villain: posts big blind 1000
*** HOLE CARDS ***
Dealt to Hero [Ah Kd]
Hero: folds
Uncalled bet (500) returned to Villain
Villain collected 1200 from pot
*** SUMMARY ***
Total pot 1200 | Rake 0";
        let (mut ch_mys, _) = crate::importer::process_hand_chunk(vec![gg_mys_hh.into()], true, 1);
        let d_mys = crate::handlers_hands::build_hand_detail_from_canonical(
            &ch_mys.pop().expect("GG Mystery hand"),
            Some("Hero"),
        )
        .expect("GG Mystery detail");
        assert_eq!(d_mys.room_hand_id.as_deref(), Some("TM482910999"));
        assert_eq!(d_mys.tournament_id.as_deref(), Some("776655"));
        assert_eq!(d_mys.tournament_title.as_deref(), Some("Mystery Bounty Main Event $108"));
        assert_eq!(d_mys.tournament_level, 8);
        assert_eq!(d_mys.format, "mystery_bounty");

        let ps_free_hh = "\
PokerStars Hand #1122334455: Tournament #334455, $10+$1 USD Hold'em No Limit - Level IV (150/300) - 2026/11/13 17:36:00 UTC
Table '334455 1' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 150
Villain: posts big blind 300
*** HOLE CARDS ***
Dealt to Hero [As Ks]
Hero: folds
Uncalled bet (150) returned to Villain
Villain collected 300 from pot
*** SUMMARY ***
Total pot 300 | Rake 0";
        let (mut ch_free, _) = crate::importer::process_hand_chunk(vec![ps_free_hh.into()], true, 1);
        let mut d_free = crate::handlers_hands::build_hand_detail_from_canonical(
            &ch_free.pop().expect("PS Freezeout hand"),
            Some("Hero"),
        )
        .expect("PS Freezeout detail");
        assert_eq!(d_free.tournament_buyin_raw.as_deref(), Some("$10+$1"));
        assert_eq!(d_free.tournament_level, 4);
        assert_eq!(d_free.format, "mtt");

        // 3. `enrich_hand_detail_from_bulochka_payload` upgrades generic converted PS hand with real room + title + Mystery/PKO
        d_free.tournament_buyin_raw = None;
        let payload_json = serde_json::to_string(&parsed.payload).expect("serialize payload");
        enrich_hand_detail_from_bulochka_payload(&mut d_free, &payload_json, "GGPoker", "TM482910234");
        assert_eq!(d_free.room, "ggpoker");
        assert_eq!(d_free.tournament_title.as_deref(), Some("Bounty Hunters Daily Main $54"));
        assert_eq!(d_free.format, "pko");
        assert!(d_free.flags.is_pko);

        let mut d_mys_up = d_free;
        d_mys_up.format = "mtt";
        d_mys_up.flags.is_pko = false;
        d_mys_up.tournament_title = None;
        let mut mys_payload = parsed.payload;
        mys_payload.tournament_name = Some("Mystery Millions $215".into());
        mys_payload.decisions[0].tournament_type = Some("mystery".into());
        let mys_json = serde_json::to_string(&mys_payload).expect("serialize mys payload");
        enrich_hand_detail_from_bulochka_payload(&mut d_mys_up, &mys_json, "", "");
        assert_eq!(d_mys_up.format, "mystery_bounty");
        assert_eq!(d_mys_up.tournament_title.as_deref(), Some("Mystery Millions $215"));
    }

    #[tokio::test]
    async fn v5073_cross_db_cabinet_state_and_badges_match_hero_never_villain() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5073_cross_db_{}_{}",
            std::process::id(),
            now_unix_secs()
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
        let state = crate::state::AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let api_key = "vyk_v5073_cross_db_0123456789abcdef";
        {
            let mut gcfg = state.global_config.lock().unwrap();
            gcfg.set_setting(SETTING_BULOCHKA_API_KEY, api_key).unwrap();
        }
        let scope_key = cabinet_scope_key(DEFAULT_BULOCHKA_BASE_URL, api_key, None);

        // Fresh DB B where `sync-cabinet` was NEVER run (zero local `bulochka_hand_evals` rows!)
        let db_path = dir.join("fresh_db_b.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();
        let ps_hh = "\
PokerStars Hand #8811223344: Tournament #556677, $9.72+$9.72+$2.16 USD Hold'em No Limit - Level I (200/400) - 2026/11/10 15:00:00 UTC
Table '556677 1' 6-max Seat #1 is the button
Seat 1: Hero (20000 in chips, $9.72 bounty)
Seat 2: VillainSeat (20000 in chips, $9.72 bounty)
Hero: posts small blind 200
VillainSeat: posts big blind 400
*** HOLE CARDS ***
Dealt to Hero [Ah Kd]
Hero: raises 500 to 900
VillainSeat: calls 500
*** FLOP *** [As 8d 3c]
VillainSeat: checks
Hero: checks
*** TURN *** [As 8d 3c] [Td]
VillainSeat: checks
Hero: checks
*** RIVER *** [As 8d 3c Td] [2h]
VillainSeat: checks
Hero: checks
*** SHOW DOWN ***
VillainSeat: shows [Js Qd] (high card Ace)
Hero: shows [Ah Kd] (a pair of Aces)
Hero collected 1800 from pot
*** SUMMARY ***
Total pot 1800 | Rake 0
Board [As 8d 3c Td 2h]
Seat 1: Hero (button) (small blind) showed [Ah Kd] and won (1800)
Seat 2: VillainSeat (big blind) showed [Js Qd] and lost";
        let (canonical, quarantined) = crate::importer::process_hand_chunk(vec![ps_hh.into()], true, 1);
        let receipt = {
            let mut db = db_arc.write().unwrap();
            db.ingest_hands("test_cross_db", canonical, quarantined).unwrap()
        };
        let hand_uid = receipt.first_hand_uid.expect("first_hand_uid");
        let (hero_pid, villain_pid, hand_dedup) = {
            let db = db_arc.read().unwrap();
            let stored = db.get_hand_by_uid(hand_uid).unwrap().unwrap();
            let hp = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
            let vp = db.resolve_player_id(Room::PokerStars, "VillainSeat").unwrap().unwrap();
            (hp, vp, stored.hand.dedup_key)
        };
        assert_ne!(hand_dedup, 0);

        // Save cabinet mistake + cabinet Ask in global store under `Hero` (nothing in DB B SQLite!)
        let eval_payload = BulochkaEvalPayload {
            hand_id: "8811223344".into(),
            hero: Some("Hero".into()),
            source: "vychitka".into(),
            model_ver: 0,
            game_format: None,
            stakes: None,
            models_order: Vec::new(),
            remote_room: Some("GGPoker".into()),
            tournament_id: None,
            tournament_name: Some("Bounty Hunters".into()),
            tournament_buyin: None,
            size_lo: vec![31.0],
            size_hi: vec![44.0],
            flag_key: None,
            flag_keys: Vec::new(),
            month: Some("2026-11".into()),
            decisions: vec![BulochkaDecisionDto {
                street: "flop".into(),
                pot_bb: 4.5,
                to_call_bb: 0.0,
                hero_action: "check".into(),
                models_consensus: "bet".into(),
                zone: "<10%".into(),
                hero_dec_index: Some(1),
                hero_action_prob_avg: Some(0.05),
                topic: Some("CBet Flop".into()),
                decision: None,
                tournament_type: Some("pko".into()),
                bounty: None,
                agree: None,
                allin_eff: None,
                models: Vec::new(),
            }],
        };
        let cab_rec = BulochkaCabinetMistakeRecord {
            scope_key: scope_key.clone(),
            remote_hand_id: "8811223344".into(),
            room_hand_id: "8811223344".into(),
            room: "GGPoker".into(),
            hero_nick: "Hero".into(),
            position: "SB".into(),
            hole_cards: "Ah Kd".into(),
            board_cards: "As 8d 3c Td 2h".into(),
            timestamp_utc: 1794322800,
            net_bb: 2.25,
            worst_zone: "<10%".into(),
            primary_topic: "CBet Flop".into(),
            primary_street: "flop".into(),
            hero_dec_index: 1,
            min_hero_prob: 0.05,
            reviewed: false,
            starred: true,
            payload_json: serde_json::to_string(&eval_payload).unwrap(),
            raw_text: ps_hh.into(),
            dedup_key: hand_dedup,
            updated_at: 1_794_322_900,
        };
        let ask_rec = BulochkaCabinetAskRecord {
            ask_id: "ask_cross_1".into(),
            scope_key: scope_key.clone(),
            remote_hand_id: "8811223344".into(),
            eval_key: String::new(),
            dedup_key: hand_dedup,
            room_hand_id: "8811223344".into(),
            hero_nick: "Hero".into(),
            thread_id: "th_1".into(),
            model: "neon".into(),
            effort: "high".into(),
            prompt_text: "Why bet?".into(),
            status: "done".into(),
            answer_md: "Bet small for value.".into(),
            answered_by: "Булочка".into(),
            price_credits: 1,
            error_text: "".into(),
            created_at: 100,
            updated_at: 101,
        };
        {
            let mut store = state.bulochka_cabinet.lock().unwrap();
            store.upsert_cabinet_mistakes(&[cab_rec]).unwrap();
            store.upsert_cabinet_ask(&ask_rec).unwrap();
        }

        // 1. Cross-DB get_hand_bulochka_state returns mistake + ask for Hero, and NONE for VillainSeat
        let Json(hero_state) = get_hand_bulochka_state(
            State(state.clone()),
            AxumPath(hand_uid),
            Query(HandBulochkaQuery {
                target_player_id: Some(hero_pid),
                alias_id: None,
                expected_db_uuid: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(hero_state.eval_meta.as_ref().map(|m| m.worst_zone.as_str()), Some("<10%"));
        assert_eq!(hero_state.eval.as_ref().map(|e| e.source.as_str()), Some("vychitka"));
        assert_eq!(hero_state.asks.len(), 1);
        assert_eq!(hero_state.asks[0].ask_id, "ask_cross_1");

        let Json(villain_state) = get_hand_bulochka_state(
            State(state.clone()),
            AxumPath(hand_uid),
            Query(HandBulochkaQuery {
                target_player_id: Some(villain_pid),
                alias_id: None,
                expected_db_uuid: None,
            }),
        )
        .await
        .unwrap();
        assert!(villain_state.eval_meta.is_none(), "Hero cabinet mistake must NEVER leak to Villain");
        assert!(villain_state.eval.is_none());
        assert!(villain_state.asks.is_empty());

        // 2. Cross-DB /api/bulochka/badges returns badge + has_ask for Hero, and NONE for VillainSeat
        let Json(hero_badges) = get_hand_badges(
            State(state.clone()),
            Json(BadgesRequest {
                hand_uids: vec![hand_uid],
                hero_player_id: Some(hero_pid),
                alias_id: None,
            }),
        )
        .await
        .unwrap();
        let b = hero_badges.badges.get(&hand_uid).expect("Hero cross-DB badge present");
        assert_eq!(b.worst_zone, "<10%");
        assert_eq!(b.primary_topic, "CBet Flop");
        assert!(b.has_ask);
        assert!(b.starred);

        let Json(villain_badges) = get_hand_badges(
            State(state.clone()),
            Json(BadgesRequest {
                hand_uids: vec![hand_uid],
                hero_player_id: Some(villain_pid),
                alias_id: None,
            }),
        )
        .await
        .unwrap();
        assert!(villain_badges.badges.is_empty(), "Villain badge lookup must stay empty");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5078_k33_sync_single_upload_errors_on_download_failure_unless_zero_mistakes() {
        use crate::ServerConfig;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = std::env::temp_dir().join(format!("pd_v5078_k33_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db_dir = dir.join("test.pddb");
        std::fs::create_dir_all(&db_dir).unwrap();
        let _ = Database::open_or_create(&db_dir).unwrap();
        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("cfg.sqlite")).unwrap();
        let (_p, db_arc) = state.set_active_db(&db_dir).unwrap();

        let status_body = std::sync::Arc::new(std::sync::Mutex::new(
            r#"{"status":"done","hands":5,"mistakes":1}"#.to_string(),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body_srv = status_body.clone();
        let srv = tokio::spawn(async move {
            for _ in 0..10 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.contains("/mistakes") {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail".to_string()
                } else {
                    let b = body_srv.lock().unwrap().clone();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        b.len(),
                        b
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let base_url = format!("http://{addr}");

        // 1. mistakes=1 + HTTP 500 -> MUST fail so upload is retried later
        let err = sync_single_upload_inner(&state, &db_arc, &base_url, "k", "r1", None)
            .await
            .expect_err("failed mistakes download with mistakes=1 must return error");
        assert!(err.message.contains("500"), "got: {}", err.message);

        // 2. mistakes=0 (int) -> done cleanly even when /mistakes errors
        *status_body.lock().unwrap() = r#"{"status":"done","hands":5,"mistakes":0}"#.to_string();
        let rec_int = sync_single_upload_inner(&state, &db_arc, &base_url, "k", "r2", None)
            .await
            .expect("mistakes=0 int must finish");
        assert_eq!(rec_int.mistakes_count, 0);

        // 3. mistakes=0.0 (float) -> done cleanly AND mistakes_count=0!
        *status_body.lock().unwrap() = r#"{"status":"done","hands":5,"mistakes":0.0}"#.to_string();
        let rec_flt = sync_single_upload_inner(&state, &db_arc, &base_url, "k", "r3", None)
            .await
            .expect("mistakes=0.0 float must finish cleanly");
        assert_eq!(rec_flt.mistakes_count, 0);

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5082_compact_ps_summary_keeps_valid_structure_and_omits_folded_summary() {
        let dir = std::env::temp_dir().join(format!("pd_v5082_compact_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db_dir = dir.join("test.pddb");
        let mut db = Database::open_or_create(&db_dir).unwrap();

        let raw_sd_and_muck = "\
PokerStars Hand #99100001: Tournament #88100001, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/12/01 12:00:00 UTC [2026/12/01 12:00:00 UTC]
Table '88100001 1' 6-max Seat #1 is the button
Seat 1: BtnFold (5000 in chips)
Seat 2: SbFold (5000 in chips)
Seat 3: HeroWin (5000 in chips)
Seat 4: MuckLose (5000 in chips)
BtnFold: posts the ante 10
SbFold: posts the ante 10
HeroWin: posts the ante 10
MuckLose: posts the ante 10
SbFold: posts small blind 50
HeroWin: posts big blind 100
*** HOLE CARDS ***
Dealt to HeroWin [As Kd]
MuckLose: calls 100
BtnFold: folds
SbFold: folds
HeroWin: raises 200 to 300
MuckLose: calls 200
*** FLOP *** [Ah 7c 2d]
HeroWin: bets 250
MuckLose: calls 250
*** TURN *** [Ah 7c 2d] [9s]
HeroWin: checks
MuckLose: checks
*** RIVER *** [Ah 7c 2d 9s] [4h]
HeroWin: bets 500
MuckLose: calls 500
*** SHOW DOWN ***
HeroWin: shows [As Kd] (a pair of Aces)
MuckLose: mucks hand
HeroWin collected 2190 from pot
*** SUMMARY ***
Total pot 2190 | Rake 0
Board [Ah 7c 2d 9s 4h]
Seat 1: BtnFold (button) folded before Flop (didn't bet)
Seat 2: SbFold (small blind) folded before Flop
Seat 3: HeroWin (big blind) showed [As Kd] and won (2190)
Seat 4: MuckLose mucked [Qh Jh]

PokerStars Hand #99100002: Tournament #88100001, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/12/01 12:02:00 UTC
Table '88100001 1' 6-max Seat #1 is the button
Seat 1: BtnFold (5000 in chips)
Seat 2: SbFold (5000 in chips)
Seat 3: HeroWin (5000 in chips)
Seat 4: ShowLoser (5000 in chips)
SbFold: posts small blind 50
HeroWin: posts big blind 100
*** HOLE CARDS ***
Dealt to HeroWin [Qs Qh]
ShowLoser: raises 200 to 300
BtnFold: folds
SbFold: folds
HeroWin: raises 4700 to 5000 and is all-in
ShowLoser: calls 4700 and is all-in
*** FLOP *** [2c 5d 8h]
*** TURN *** [2c 5d 8h] [Js]
*** RIVER *** [2c 5d 8h Js] [Ac]
*** SHOW DOWN ***
HeroWin: shows [Qs Qh] (a pair of Queens)
ShowLoser: shows [Jc Kd] (a pair of Jacks)
HeroWin collected 10050 from pot
*** SUMMARY ***
Total pot 10050 | Rake 0
Board [2c 5d 8h Js Ac]
";
        let mut canon = Vec::new();
        for (i, chunk) in raw_sd_and_muck.trim().split("\n\n").enumerate() {
            let parsed = pd_parsers::parse_hand_auto(chunk).unwrap();
            canon.push(pd_model::canonicalize_and_verify(parsed, i as u64 + 1, 1).unwrap());
        }
        db.ingest_hands("compact.txt", canon, vec![]).unwrap();
        let pid = db.resolve_player_id(Room::PokerStars, "HeroWin").unwrap().unwrap();

        let h1 = db.get_hand_by_uid(1).unwrap().unwrap();
        let (_, _, hh1) = format_hand_as_ps_tournament_utc(&db, &h1, pid).unwrap();
        let first_line1 = hh1.lines().next().unwrap();
        assert!(first_line1.ends_with(" UTC"), "expected single trailing UTC without brackets: {first_line1}");
        assert!(!first_line1.contains('['), "duplicate [UTC] timestamp must be omitted: {first_line1}");
        assert!(hh1.contains("*** SUMMARY ***"));
        assert!(hh1.contains("Total pot 2190 | Rake 0"));
        assert!(hh1.contains("Board [Ah 7c 2d 9s 4h]"));
        assert!(hh1.contains("Seat 3: HeroWin (big blind) showed [As Kd] and won (2190)"));
        assert!(hh1.contains("Seat 4: MuckLose mucked"), "real showdown mucker must stay in summary:\n{hh1}");
        assert!(!hh1.contains("folded before Flop"), "folded summary line must be omitted:\n{hh1}");
        assert!(!hh1.contains("BtnFold mucked"), "folded player must NEVER be labeled mucked:\n{hh1}");
        assert!(!hh1.contains("SbFold mucked"), "folded player must NEVER be labeled mucked:\n{hh1}");

        let h2 = db.get_hand_by_uid(2).unwrap().unwrap();
        let (_, _, hh2) = format_hand_as_ps_tournament_utc(&db, &h2, pid).unwrap();
        assert!(hh2.contains("Seat 3: HeroWin (big blind) showed [Qs Qh] and won (10050)"), "got:\n{hh2}");
        assert!(
            hh2.contains("Seat 4: ShowLoser showed [Jc Kd] and lost")
                || hh2.contains("Seat 4: ShowLoser showed [Kd Jc] and lost"),
            "got:\n{hh2}"
        );
        assert!(!hh2.contains("folded before Flop"), "got:\n{hh2}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn run_mock_bulochka_upload_quota_scenario(tag: &str, with_cached_balance: bool) {
        use axum::extract::State as AxumState;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::{get, post, put};
        use axum::Router;
        use std::sync::atomic::AtomicUsize;

        const HAND_COUNT: usize = 400;

        #[derive(Clone)]
        struct MockSrvState {
            base_url: String,
            url_calls: Arc<AtomicUsize>,
            last_url_names: Arc<std::sync::Mutex<Vec<String>>>,
            last_put_content_type: Arc<std::sync::Mutex<String>>,
            last_put_body: Arc<std::sync::Mutex<Vec<u8>>>,
            start_calls: Arc<AtomicUsize>,
        }

        let srv_state = MockSrvState {
            base_url: String::new(),
            url_calls: Arc::new(AtomicUsize::new(0)),
            last_url_names: Arc::new(std::sync::Mutex::new(Vec::new())),
            last_put_content_type: Arc::new(std::sync::Mutex::new(String::new())),
            last_put_body: Arc::new(std::sync::Mutex::new(Vec::new())),
            start_calls: Arc::new(AtomicUsize::new(0)),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let mut srv_state = srv_state;
        srv_state.base_url = base_url.clone();
        let url_calls_obs = srv_state.url_calls.clone();
        let url_names_obs = srv_state.last_url_names.clone();
        let put_ct_obs = srv_state.last_put_content_type.clone();
        let put_body_obs = srv_state.last_put_body.clone();
        let start_calls_obs = srv_state.start_calls.clone();

        let app = Router::new()
            .route("/api/v1/cabinet", get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/api/v1/uploads/url",
                post(
                    |AxumState(ms): AxumState<MockSrvState>,
                     axum::Json(payload): axum::Json<serde_json::Value>| async move {
                        ms.url_calls.fetch_add(1, Ordering::SeqCst);
                        let f0 = payload["files"][0].clone();
                        let name = f0["name"].as_str().unwrap_or("").to_string();
                        let size = f0["size"].as_u64().unwrap_or(0) as usize;
                        ms.last_url_names.lock().unwrap().push(name.clone());
                        let is_zip = name.ends_with(".zip");
                        let est = size.div_ceil(if is_zip { 128 } else { 1205 });
                        if est > HAND_COUNT {
                            return (
                                StatusCode::PAYMENT_REQUIRED,
                                axum::Json(serde_json::json!({
                                    "error": {
                                        "code": "no_hands",
                                        "message": format!("Не хватает раздач: в этой загрузке около {est} (оценка по размеру), осталось {HAND_COUNT}.")
                                    }
                                })),
                            )
                                .into_response();
                        }
                        axum::Json(serde_json::json!({
                            "id": "up_quota_ok",
                            "files": [{
                                "name": name,
                                "upload_url": format!("{}/put/up_quota_ok", ms.base_url)
                            }]
                        }))
                        .into_response()
                    },
                ),
            )
            .route(
                "/put/{id}",
                put(
                    |AxumState(ms): AxumState<MockSrvState>,
                     headers: axum::http::HeaderMap,
                     body: axum::body::Bytes| async move {
                        let ct = headers
                            .get(axum::http::header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        *ms.last_put_content_type.lock().unwrap() = ct;
                        *ms.last_put_body.lock().unwrap() = body.to_vec();
                        StatusCode::OK
                    },
                ),
            )
            .route(
                "/api/v1/uploads/{id}/start",
                post(|AxumState(ms): AxumState<MockSrvState>| async move {
                    ms.start_calls.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({ "id": "up_quota_ok", "status": "queued" }))
                }),
            )
            .with_state(srv_state);

        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = std::env::temp_dir().join(format!("pd_v5082_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db_dir = dir.join("test.pddb");
        let mut db = Database::open_or_create(&db_dir).unwrap();

        // Build 400 valid 9-max MTT NLH hands with 8 unique 22-char base62 villain tokens per hand
        // so Deflate-9 stays strictly > 200 B/hand while compact `.txt` stays <= 1600 B/hand.
        const ALPHA: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let mut lcg: u64 = 0x5DEECE66D;
        let mut next_tok = |prefix: &str| -> String {
            let mut out = String::from(prefix);
            for _ in 0..22 {
                lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let ch = ALPHA[((lcg >> 24) as usize) % ALPHA.len()] as char;
                out.push(ch);
            }
            out
        };
        let mut canon = Vec::with_capacity(HAND_COUNT);
        let ranks = ["As Kd", "Ah Kc", "Qs Qd", "Jh Js", "Ac Th", "Ks Qd", "Ts 9s", "8c 8d"];
        for i in 0..HAND_COUNT {
            let hid = 900_000_000u64 + i as u64;
            let tid = 700_000_000u64 + (i as u64);
            let ts = format!(
                "2026/12/01 {:02}:{:02}:{:02}",
                (i / 60) % 24,
                i % 60,
                (i * 7) % 60
            );
            let v1 = next_tok("A");
            let v2 = next_tok("B");
            let v3 = next_tok("C");
            let v4 = next_tok("D");
            let v5 = next_tok("E");
            let v6 = next_tok("F");
            let v7 = next_tok("G");
            let v8 = next_tok("H");
            let cards = ranks[i % ranks.len()];
            let hh = format!(
                "PokerStars Hand #{hid}: Tournament #{tid}, $10+$1 USD Hold'em No Limit - Level III (25/50) - {ts} UTC
Table '{tid} 1' 9-max Seat #1 is the button
Seat 1: QuotaHero ({} in chips)
Seat 2: {v1} ({} in chips)
Seat 3: {v2} ({} in chips)
Seat 4: {v3} ({} in chips)
Seat 5: {v4} ({} in chips)
Seat 6: {v5} ({} in chips)
Seat 7: {v6} ({} in chips)
Seat 8: {v7} ({} in chips)
Seat 9: {v8} ({} in chips)
{v1}: posts small blind 25
{v2}: posts big blind 50
*** HOLE CARDS ***
Dealt to QuotaHero [{cards}]
{v3}: folds
{v4}: folds
{v5}: folds
{v6}: folds
{v7}: folds
{v8}: folds
QuotaHero: raises 75 to 125
{v1}: folds
{v2}: folds
Uncalled bet (75) returned to QuotaHero
QuotaHero collected 125 from pot
*** SUMMARY ***
Total pot 125 | Rake 0
",
                5000 + i * 3,
                4200 + i * 5,
                3100 + i * 7,
                6100 + i * 11,
                2900 + i * 13,
                7400 + i * 17,
                3700 + i * 19,
                5300 + i * 23,
                6800 + i * 29
            );
            let parsed = pd_parsers::parse_hand_auto(&hh).unwrap();
            canon.push(pd_model::canonicalize_and_verify(parsed, i as u64 + 1, 1).unwrap());
        }
        db.ingest_hands("quota.txt", canon, vec![]).unwrap();
        let hero_pid = db.resolve_player_id(Room::PokerStars, "QuotaHero").unwrap().unwrap();
        drop(db);

        let cfg = crate::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("cfg.sqlite")).unwrap();
        {
            let mut store = state.global_config.lock().unwrap();
            let _ = store.set_setting(SETTING_BULOCHKA_API_KEY, "vyk_test_quota_key_0123456789abcdef");
            let _ = store.set_setting(SETTING_BULOCHKA_BASE_URL, &base_url);
        }
        if with_cached_balance {
            *state.bulochka_account_cache.lock().unwrap() = Some(BulochkaAccountDto {
                hands_left: Some(HAND_COUNT as u64),
                hands_held: 0,
                eval_left: Some(0),
                credits_balance: Some(0),
                credits_held: 0,
                coach_mode: false,
                plan: None,
                trial: None,
                ask_models: vec![],
                limits: BulochkaLimitsDto::default(),
                supports_me_endpoint: true,
            });
        }
        let (_p, db_arc) = state.set_active_db(&db_dir).unwrap();

        let (resp, _, _) = execute_vychitka_upload(
            &state,
            &db_arc,
            &db_dir,
            VychitkaSelectionRequest {
                subject: crate::dto::SubjectSpec::Player { player_id: hero_pid },
                filter: None,
                hand_uids: Vec::new(),
                include_already_sent: false,
                max_hands: Some(HAND_COUNT),
                upload_name: Some("Quota Check".into()),
                coach_player_name: None,
            },
        )
        .await
        .expect("upload with .txt budget optimization must succeed");

        assert_eq!(resp.hands_sent_total, HAND_COUNT as u64);
        assert_eq!(start_calls_obs.load(Ordering::SeqCst), 1);

        let names = url_names_obs.lock().unwrap().clone();
        if with_cached_balance {
            assert_eq!(url_calls_obs.load(Ordering::SeqCst), 1, "cached balance must select .txt proactively on first shot: {names:?}");
            assert!(names[0].ends_with(".txt"), "expected .txt request, got {names:?}");
        } else {
            assert_eq!(url_calls_obs.load(Ordering::SeqCst), 2, "uncached upload must hit .zip 402 once then retry .txt: {names:?}");
            assert!(names[0].ends_with(".zip"));
            assert!(names[1].ends_with(".txt"));
        }
        assert_eq!(put_ct_obs.lock().unwrap().as_str(), "text/plain; charset=utf-8");
        let put_text = String::from_utf8(put_body_obs.lock().unwrap().clone()).expect("UTF-8 txt payload");
        assert_eq!(put_text.matches("*** SUMMARY ***").count(), HAND_COUNT);
        assert!(put_text.len().div_ceil(BULOCHKA_EST_TXT_BYTES_PER_HAND) <= HAND_COUNT);

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5082_upload_proactively_uses_txt_when_zip_estimate_exceeds_cached_balance() {
        run_mock_bulochka_upload_quota_scenario("proactive_txt", true).await;
    }

    #[tokio::test]
    async fn v5082_upload_retries_with_txt_on_402_size_estimate_without_cache() {
        run_mock_bulochka_upload_quota_scenario("retry_txt", false).await;
    }

    #[test]
    fn v5082_size_estimate_quota_error_reports_exact_count_and_safe_limit() {
        assert_eq!(bulochka_est_hands(200 * 12006 + 256, true), 12006);
        assert_eq!(bulochka_est_hands(1600 * 8500, false), 8500);
        assert_eq!(bulochka_est_hands(1_537_000, true), 7684);
        assert!(should_prefer_plain_txt(12_000_000, 2_200_000, Some(10_000)));
        assert!(!should_prefer_plain_txt(1_500_000, 160_000, Some(10_000)));
        assert!(should_prefer_plain_txt(100_000_000, 21_000_000, None));

        let msg1 = "Не хватает раздач: в этой загрузке около 12006 (оценка по размеру), осталось 10000.";
        let formatted1 = format_size_estimate_quota_error(msg1, 10_000).expect("must explain size estimate mismatch");
        assert!(formatted1.contains("ровно 10000"), "got: {formatted1}");
        assert!(formatted1.contains("~12006"), "got: {formatted1}");
        assert!(formatted1.contains("остатке 10000"), "got: {formatted1}");
        assert!(formatted1.contains("Отправьте 8304"), "got: {formatted1}");

        let msg2 = "Не хватает раздач: в этой загрузке около 12006 (оценка по размеру), осталось 10000, из них около 500 заняты загрузками в очереди.";
        let formatted2 = format_size_estimate_quota_error(msg2, 9_400).expect("must account for queued held hands");
        assert!(formatted2.contains("остатке 9500"), "got: {formatted2}");
        assert!(formatted2.contains("Отправьте 7412"), "got: {formatted2}");

        // When user's selected count truly exceeds available quota, keep raw server message.
        assert!(format_size_estimate_quota_error(msg1, 10_500).is_none());
        // When estimated need doesn't exceed available, nothing to rewrite.
        let msg3 = "Не хватает раздач: в этой загрузке около 9500 (оценка по размеру), осталось 10000.";
        assert!(format_size_estimate_quota_error(msg3, 9_500).is_none());
    }

    #[tokio::test]
    async fn v5085_ipoker_xml_long_header_room_id_and_tourney_title_buyin() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5085_ipoker_hdr_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let db_dir = dir.join("test.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_dir, true, true).unwrap();

        let xml_mtt = r#"<?xml version="1.0" encoding="utf-8"?>
<session sessioncode="77112233">
  <general>
    <client_version>26.1.0</client_version>
    <mode>real</mode>
    <gametype>Holdem NL</gametype>
    <tablename>Main Event $55</tablename>
    <tournamentcurrency>USD</tournamentcurrency>
    <tournamentname>Main Event $55</tournamentname>
    <tournamentcode>55667788</tournamentcode>
    <place>0</place>
    <buyin>$50+$5</buyin>
    <totalbuyin>$55</totalbuyin>
    <ipoints>0</ipoints>
    <win>0</win>
    <status>0</status>
    <smallblind>100</smallblind>
    <bigblind>200</bigblind>
    <ante>25</ante>
    <startdate>2026-12-01 18:00:00</startdate>
    <currency>USD</currency>
    <nickname>IpokerHero</nickname>
    <bets>0</bets>
    <wins>0</wins>
    <chipsin>10000</chipsin>
    <chipsout>10000</chipsout>
    <extra_line_1>a</extra_line_1>
    <extra_line_2>b</extra_line_2>
    <extra_line_3>c</extra_line_3>
    <extra_line_4>d</extra_line_4>
    <extra_line_5>e</extra_line_5>
    <extra_line_6>f</extra_line_6>
    <extra_line_7>g</extra_line_7>
    <extra_line_8>h</extra_line_8>
    <extra_line_9>i</extra_line_9>
    <extra_line_10>j</extra_line_10>
    <extra_line_11>k</extra_line_11>
    <extra_line_12>l</extra_line_12>
    <extra_line_13>m</extra_line_13>
    <extra_line_14>n</extra_line_14>
  </general>
  <game gamecode="9988776655">
    <general>
      <startdate>2026-12-01 18:05:00</startdate>
      <players>
        <player seat="1" name="IpokerHero" chips="10000" dealer="1" win="0" bet="125" rebuy="0" addon="0" />
        <player seat="2" name="IpokerVil" chips="10000" dealer="0" win="350" bet="225" rebuy="0" addon="0" />
      </players>
    </general>
    <round no="0">
      <action no="1" player="IpokerHero" type="15" sum="25" />
      <action no="2" player="IpokerVil" type="15" sum="25" />
      <action no="3" player="IpokerHero" type="1" sum="100" />
      <action no="4" player="IpokerVil" type="2" sum="200" />
    </round>
    <round no="1">
      <cards type="Pocket" player="IpokerHero">HA SK</cards>
      <cards type="Pocket" player="IpokerVil">X X</cards>
      <action no="5" player="IpokerHero" type="0" sum="0" />
    </round>
  </game>
</session>"#;

        let (canon, quarantined) = crate::importer::process_hand_chunk(vec![xml_mtt.into()], true, 1);
        assert!(quarantined.is_empty(), "expected clean import: {quarantined:?}");
        let receipt = db_arc.write().unwrap().ingest_hands("ipoker_long.xml", canon, quarantined).unwrap();
        let hand_uid = receipt.first_hand_uid.expect("first_hand_uid");
        {
            let db = db_arc.read().unwrap();
            let stored = db.get_hand_by_uid(hand_uid).unwrap().expect("stored hand");
            assert!(stored.raw_text.contains("<tournamentname>Main Event $55</tournamentname>"));
            assert_eq!(
                extract_room_hand_id_from_raw(&stored.raw_text).as_deref(),
                Some("9988776655")
            );
        }

        let Json(detail) = crate::handlers_hands::get_hand(
            State(state.clone()),
            AxumPath(hand_uid),
            Query(crate::handlers_hands::GetHandQuery {
                target_player_id: None,
                alias_id: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(detail.room, "ipoker");
        assert_eq!(detail.format, "mtt");
        assert_eq!(detail.room_hand_id.as_deref(), Some("9988776655"));
        assert_eq!(detail.tournament_id.as_deref(), Some("55667788"));
        assert_eq!(detail.tournament_title.as_deref(), Some("Main Event $55"));
        assert!(
            detail.tournament_buyin_raw.is_some(),
            "expected non-empty tournament_buyin_raw, got None"
        );

        let bare_mtt = r#"<game gamecode="9988776699">
  <general>
    <startdate>2026-12-01 18:10:00</startdate>
    <smallblind>100</smallblind>
    <bigblind>200</bigblind>
    <ante>25</ante>
    <players>
      <player seat="1" name="BareHero" chips="10000" dealer="1" win="0" bet="125" rebuy="0" addon="0" />
      <player seat="2" name="BareVil" chips="10000" dealer="0" win="350" bet="225" rebuy="0" addon="0" />
    </players>
  </general>
  <round no="0">
    <action no="1" player="BareHero" type="15" sum="25" />
    <action no="2" player="BareVil" type="15" sum="25" />
    <action no="3" player="BareHero" type="1" sum="100" />
    <action no="4" player="BareVil" type="2" sum="200" />
  </round>
  <round no="1">
    <cards type="Pocket" player="BareHero">HA DK</cards>
    <cards type="Pocket" player="BareVil">X X</cards>
    <action no="5" player="BareHero" type="0" sum="0" />
  </round>
</game>"#;
        let parsed_bare = pd_parsers::parse_hand_auto(bare_mtt).unwrap();
        assert_eq!(parsed_bare.format, pd_model::GameFormat::Mtt);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5085_v91_global_and_cabinet_eval_override_stale_v7_in_state_and_badges() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5085_v91_ov_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cfg = crate::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let api_key = "vyk_v5085_override_0123456789abcdef";
        {
            let mut gcfg = state.global_config.lock().unwrap();
            gcfg.set_setting(SETTING_BULOCHKA_API_KEY, api_key).unwrap();
        }
        let scope_key = cabinet_scope_key(DEFAULT_BULOCHKA_BASE_URL, api_key, None);
        let db_path = dir.join("ov.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

        let mk_hand = |hid: u64, cards: &str| -> String {
            format!(
                "PokerStars Hand #{hid}: Tournament #776611, $10+$1 USD Hold'em No Limit - Level I (100/200) - 2026/11/15 14:00:00 UTC
Table '776611 1' 6-max Seat #1 is the button
Seat 1: HeroOv (20000 in chips)
Seat 2: VilOv (20000 in chips)
HeroOv: posts small blind 100
VilOv: posts big blind 200
*** HOLE CARDS ***
Dealt to HeroOv [{cards}]
HeroOv: folds
Uncalled bet (100) returned to VilOv
VilOv collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0"
            )
        };
        let (canon, q) = crate::importer::process_hand_chunk(
            vec![mk_hand(91001, "Ah Kd"), mk_hand(91002, "Qc Qd")],
            true,
            1,
        );
        let receipt = db_arc.write().unwrap().ingest_hands("ov.txt", canon, q).unwrap();
        let uid1 = receipt.first_hand_uid.unwrap();
        let uid2 = uid1 + 1;
        let (hero_pid, dedup1, dedup2) = {
            let db = db_arc.read().unwrap();
            let pid = db.resolve_player_id(Room::PokerStars, "HeroOv").unwrap().unwrap();
            let h1 = db.get_hand_by_uid(uid1).unwrap().unwrap();
            let h2 = db.get_hand_by_uid(uid2).unwrap().unwrap();
            (pid, h1.hand.dedup_key, h2.hand.dedup_key)
        };

        let make_payload = |hid: &str, src: &str, ver: u32, zone: &str, topic: &str, agree: Option<bool>| {
            BulochkaEvalPayload {
                hand_id: hid.into(),
                hero: Some("HeroOv".into()),
                source: src.into(),
                model_ver: ver,
                game_format: Some("mtt".into()),
                stakes: None,
                models_order: Vec::new(),
                flag_key: None,
                flag_keys: Vec::new(),
                month: Some("2026-11".into()),
                size_lo: vec![31.0],
                size_hi: vec![44.0],
                remote_room: Some("PokerStars".into()),
                tournament_id: Some("776611".into()),
                tournament_name: None,
                tournament_buyin: None,
                decisions: vec![BulochkaDecisionDto {
                    street: "preflop".into(),
                    pot_bb: 1.5,
                    to_call_bb: 0.5,
                    hero_action: "fold".into(),
                    models_consensus: if zone == "ok" { "fold".into() } else { "raise".into() },
                    zone: zone.into(),
                    hero_dec_index: Some(0),
                    hero_action_prob_avg: Some(if zone == "ok" { 0.85 } else { 0.04 }),
                    topic: Some(topic.into()),
                    decision: None,
                    tournament_type: Some("mtt".into()),
                    bounty: Some(false),
                    agree,
                    allin_eff: Some(ver >= TARGET_BULOCHKA_MODEL_VER),
                    models: Vec::new(),
                }],
            }
        };

        // Hand 1: local `.pddb` has newer timestamp `updated_at = 5000`, but stale V7 (`model_ver = 7`);
        // global store has older timestamp `updated_at = 2000`, but V9.1 (`model_ver = 91`, zone = "ok").
        let v7_p1 = make_payload("91001", "vychitka", 7, "<10%", "OldV7", None);
        let v91_p1 = make_payload("91001", "evaluate", 91, "ok", "NewV91", Some(true));
        {
            let mut rec1 = build_eval_record(uid1, hero_pid, &v7_p1).unwrap();
            rec1.updated_at = 5000;
            let mut rec2 = build_eval_record(uid2, hero_pid, &make_payload("91002", "vychitka", 7, "<10%", "OldCabV7", None)).unwrap();
            rec2.updated_at = 5000;
            let db = db_arc.read().unwrap();
            db.upsert_bulochka_hand_eval(&rec1).unwrap();
            db.upsert_bulochka_hand_eval(&rec2).unwrap();
        }
        {
            let mut store = state.bulochka_cabinet.lock().unwrap();
            store
                .upsert_global_hand_eval(&BulochkaGlobalEvalRecord {
                    eval_key: format!("ek_v91_{dedup1}"),
                    dedup_key: dedup1,
                    room_hand_id: "91001".into(),
                    room: "PokerStars".into(),
                    hero_nick: "HeroOv".into(),
                    position: "SB".into(),
                    hole_cards: "Ah Kd".into(),
                    board_cards: String::new(),
                    timestamp_utc: 1_794_751_200,
                    net_bb: -0.5,
                    source: "evaluate".into(),
                    worst_zone: "ok".into(),
                    primary_topic: "NewV91".into(),
                    primary_street: "preflop".into(),
                    hero_dec_index: 0,
                    min_hero_prob: 0.85,
                    reviewed: false,
                    starred: false,
                    payload_json: serde_json::to_string(&v91_p1).unwrap(),
                    raw_text: String::new(),
                    source_db_path: String::new(),
                    source_hand_uid: uid1,
                    source_hero_pid: hero_pid,
                    updated_at: 2000,
                })
                .unwrap();

            let v91_cab = make_payload("91002", "vychitka", 91, "10-20%", "CabV91", Some(false));
            store
                .upsert_cabinet_mistakes(&[BulochkaCabinetMistakeRecord {
                    scope_key: scope_key.clone(),
                    remote_hand_id: "91002".into(),
                    room_hand_id: "91002".into(),
                    room: "PokerStars".into(),
                    hero_nick: "HeroOv".into(),
                    position: "SB".into(),
                    hole_cards: "Qc Qd".into(),
                    board_cards: String::new(),
                    timestamp_utc: 1_794_751_200,
                    net_bb: -0.5,
                    worst_zone: "10-20%".into(),
                    primary_topic: "CabV91".into(),
                    primary_street: "preflop".into(),
                    hero_dec_index: 0,
                    min_hero_prob: 0.14,
                    reviewed: false,
                    starred: false,
                    payload_json: serde_json::to_string(&v91_cab).unwrap(),
                    raw_text: String::new(),
                    dedup_key: dedup2,
                    updated_at: 2000,
                }])
                .unwrap();
        }

        let Json(st1) = get_hand_bulochka_state(
            State(state.clone()),
            AxumPath(uid1),
            Query(HandBulochkaQuery {
                target_player_id: Some(hero_pid),
                alias_id: None,
                expected_db_uuid: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(st1.eval_meta.as_ref().map(|m| m.primary_topic.as_str()), Some("NewV91"));
        assert_eq!(st1.eval_meta.as_ref().map(|m| m.worst_zone.as_str()), Some("ok"));
        assert_eq!(st1.eval.as_ref().map(|e| e.model_ver), Some(91));

        let Json(st2) = get_hand_bulochka_state(
            State(state.clone()),
            AxumPath(uid2),
            Query(HandBulochkaQuery {
                target_player_id: Some(hero_pid),
                alias_id: None,
                expected_db_uuid: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(st2.eval_meta.as_ref().map(|m| m.primary_topic.as_str()), Some("CabV91"));
        assert_eq!(st2.eval.as_ref().map(|e| e.model_ver), Some(91));

        let Json(badges) = get_hand_badges(
            State(state.clone()),
            Json(BadgesRequest {
                hand_uids: vec![uid1, uid2],
                hero_player_id: Some(hero_pid),
                alias_id: None,
            }),
        )
        .await
        .unwrap();
        let b1 = badges.badges.get(&uid1).expect("badge 1");
        assert_eq!(b1.worst_zone, "ok");
        assert_eq!(b1.primary_topic, "NewV91");
        let b2 = badges.badges.get(&uid2).expect("badge 2");
        assert_eq!(b2.worst_zone, "10-20%");
        assert_eq!(b2.primary_topic, "CabV91");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5085_sync_cabinet_prunes_removed_v7_flag_and_hides_in_state() {
        use axum::routing::get;
        use axum::Router;

        let app = Router::new()
            .route(
                "/api/v1/cabinet",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "role": "street",
                        "target": "PruneHero",
                        "label": "PruneHero",
                        "months": [
                            { "month": "2026-11", "count_10": 0, "count_20": 0, "version_10": "", "version_20": "" }
                        ],
                        "evals_count": 0,
                        "study_sets_count": 0
                    }))
                }),
            )
            .route(
                "/api/v1/cabinet/evals",
                get(|| async { axum::Json(serde_json::json!({ "items": [], "next_cursor": null })) }),
            )
            .route(
                "/api/v1/cabinet/study-sets",
                get(|| async { axum::Json(serde_json::json!({ "items": [] })) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = std::env::temp_dir().join(format!(
            "pd_v5085_prune_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let api_key = "vyk_v5085_prune_0123456789abcdef";
        {
            let mut gcfg = state.global_config.lock().unwrap();
            gcfg.set_setting(SETTING_BULOCHKA_API_KEY, api_key).unwrap();
            gcfg.set_setting(SETTING_BULOCHKA_BASE_URL, &base_url).unwrap();
        }
        let db_dir = dir.join("prune.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_dir, true, true).unwrap();
        let hh = |hid: u64, c: &str| {
            format!(
                "PokerStars Hand #{hid}: Tournament #445566, $10+$1 USD Hold'em No Limit - Level I (100/200) - 2026/11/20 12:00:00 UTC
Table '445566 1' 6-max Seat #1 is the button
Seat 1: PruneHero (20000 in chips)
Seat 2: PruneVil (20000 in chips)
PruneHero: posts small blind 100
PruneVil: posts big blind 200
*** HOLE CARDS ***
Dealt to PruneHero [{c}]
PruneHero: folds
Uncalled bet (100) returned to PruneVil
PruneVil collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0"
            )
        };
        let (canon, q) = crate::importer::process_hand_chunk(vec![hh(92001, "As Kd"), hh(92002, "Ks Qd")], true, 1);
        let receipt = db_arc.write().unwrap().ingest_hands("prune.txt", canon, q).unwrap();
        let uid1 = receipt.first_hand_uid.unwrap();
        let uid2 = uid1 + 1;
        let hero_pid = db_arc
            .read()
            .unwrap()
            .resolve_player_id(Room::PokerStars, "PruneHero")
            .unwrap()
            .unwrap();

        let v7_payload = BulochkaEvalPayload {
            hand_id: "92001".into(),
            hero: Some("PruneHero".into()),
            source: "vychitka".into(),
            model_ver: 0,
            game_format: None,
            stakes: None,
            models_order: Vec::new(),
            flag_key: None,
            flag_keys: Vec::new(),
            month: Some("2026-11".into()),
            size_lo: Vec::new(),
            size_hi: Vec::new(),
            remote_room: Some("PokerStars".into()),
            tournament_id: Some("445566".into()),
            tournament_name: None,
            tournament_buyin: None,
            decisions: vec![BulochkaDecisionDto {
                street: "preflop".into(),
                pot_bb: 1.5,
                to_call_bb: 0.5,
                hero_action: "fold".into(),
                models_consensus: "raise".into(),
                zone: "<10%".into(),
                hero_dec_index: Some(0),
                hero_action_prob_avg: Some(0.03),
                topic: Some("OldV7Flag".into()),
                decision: None,
                tournament_type: Some("mtt".into()),
                bounty: Some(false),
                agree: None,
                allin_eff: None,
                models: Vec::new(),
            }],
        };
        let mut r1 = build_eval_record(uid1, hero_pid, &v7_payload).unwrap();
        r1.updated_at = 1000;
        db_arc.read().unwrap().upsert_bulochka_hand_eval(&r1).unwrap();

        // Seed global cabinet state so `sync_vychitka_cabinet` detects emptied month 2026-11
        let scope_key = cabinet_scope_key(&base_url, api_key, None);
        {
            let store = state.bulochka_cabinet.lock().unwrap();
            let mut prev = BulochkaCabinetState::default();
            prev.supports_cabinet_api = true;
            prev.month_versions.insert("2026-11".into(), "1:v7|0:".into());
            prev.matched_hero_pids.push(hero_pid);
            prev.matched_hero_nicks.push("PruneHero".into());
            let _ = store.save_cabinet_state_json(&scope_key, &serde_json::to_string(&prev).unwrap());
        }

        let _ = sync_vychitka_cabinet(
            State(state.clone()),
            Json(SyncCabinetRequest::default()),
        )
        .await
        .unwrap();

        // Stale V7 row on uid1 was deleted from `.pddb` by `prune_stale_cabinet_hand_evals`
        assert!(db_arc.read().unwrap().get_bulochka_hand_eval(uid1, Some(hero_pid)).unwrap().is_none());
        let Json(st1) = get_hand_bulochka_state(
            State(state.clone()),
            AxumPath(uid1),
            Query(HandBulochkaQuery {
                target_player_id: Some(hero_pid),
                alias_id: None,
                expected_db_uuid: None,
            }),
        )
        .await
        .unwrap();
        assert!(st1.eval.is_none());
        assert!(st1.eval_meta.is_none());

        // Even if an orphaned V7 `.pddb` flag remains directly in `.pddb` with older `updated_at`,
        // `get_hand_bulochka_state` hides it when synced cabinet is newer and has no match.
        let mut r2 = build_eval_record(uid2, hero_pid, &v7_payload).unwrap();
        r2.updated_at = 1000;
        db_arc.read().unwrap().upsert_bulochka_hand_eval(&r2).unwrap();
        let Json(st2) = get_hand_bulochka_state(
            State(state.clone()),
            AxumPath(uid2),
            Query(HandBulochkaQuery {
                target_player_id: Some(hero_pid),
                alias_id: None,
                expected_db_uuid: None,
            }),
        )
        .await
        .unwrap();
        assert!(st2.eval.is_none(), "orphaned V7 flag must be hidden after newer cabinet sync");
        assert!(st2.eval_meta.is_none());

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5085_evaluate_upgrades_v7_sends_starting_stack_and_5xx_falls_back() {
        use axum::extract::State as AxumState;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::post;
        use axum::Router;
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        #[derive(Clone)]
        struct EvalSrv {
            return_500: Arc<AtomicBool>,
            calls: Arc<AtomicUsize>,
            last_req: Arc<std::sync::Mutex<Option<serde_json::Value>>>,
        }
        let srv_state = EvalSrv {
            return_500: Arc::new(AtomicBool::new(true)),
            calls: Arc::new(AtomicUsize::new(0)),
            last_req: Arc::new(std::sync::Mutex::new(None)),
        };
        let app = Router::new()
            .route(
                "/api/v1/hands/evaluate",
                post(
                    |AxumState(st): AxumState<EvalSrv>, axum::Json(body): axum::Json<serde_json::Value>| async move {
                        st.calls.fetch_add(1, Ordering::SeqCst);
                        *st.last_req.lock().unwrap() = Some(body);
                        if st.return_500.load(Ordering::SeqCst) {
                            return (StatusCode::INTERNAL_SERVER_ERROR, "upstream oops").into_response();
                        }
                        axum::Json(serde_json::json!({
                            "hand_id": "93002",
                            "model_ver": 91,
                            "charged": 1,
                            "hands_left": 99,
                            "eval_left": 10,
                            "size_lo": [0.25, 0.45],
                            "size_hi": [0.38, 0.65],
                            "decisions": [{
                                "street": "flop",
                                "pot_bb": 5.5,
                                "to_call_bb": 0.0,
                                "hero_action": "check",
                                "models_consensus": "raise",
                                "zone": "ok",
                                "hero_dec_index": 0,
                                "hero_action_prob_avg": 0.32,
                                "topic": "CBet",
                                "tournament_type": "mtt",
                                "bounty": false,
                                "agree": false,
                                "allinEff": true,
                                "models": [
                                    { "model": "Glum", "fold": 0.0, "check": 0.45, "call": 0.0, "raise": 0.40, "allin": 0.15, "bins": null },
                                    { "model": "Arkadij-2y", "fold": 0.0, "check": 0.25, "call": 0.0, "raise": 0.55, "allin": 0.20, "bins": null },
                                    { "model": "TylerRM", "fold": 0.0, "check": 0.25, "call": 0.0, "raise": 0.50, "allin": 0.25, "bins": null }
                                ]
                            }]
                        }))
                        .into_response()
                    },
                ),
            )
            .with_state(srv_state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = std::env::temp_dir().join(format!(
            "pd_v5085_eval_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let api_key = "vyk_v5085_eval_0123456789abcdef";
        {
            let mut gcfg = state.global_config.lock().unwrap();
            gcfg.set_setting(SETTING_BULOCHKA_API_KEY, api_key).unwrap();
            gcfg.set_setting(SETTING_BULOCHKA_BASE_URL, &base_url).unwrap();
        }
        let db_dir = dir.join("eval.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_dir, true, true).unwrap();

        let h1_l1 = "\
PokerStars Hand #93001: Tournament #887766, $10+$1 USD Hold'em No Limit - Level I (100/200) - 2026/11/25 18:00:00 UTC
Table '887766 1' 6-max Seat #1 is the button
Seat 1: EvalHero (20000 in chips)
Seat 2: EvalVil (20000 in chips)
EvalHero: posts small blind 100
EvalVil: posts big blind 200
*** HOLE CARDS ***
Dealt to EvalHero [As Kh]
EvalHero: folds
Uncalled bet (100) returned to EvalVil
EvalVil collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0";
        let h2_l8 = "\
PokerStars Hand #93002: Tournament #887766, $10+$1 USD Hold'em No Limit - Level VIII (500/1000) - 2026/11/25 19:00:00 UTC
Table '887766 1' 6-max Seat #1 is the button
Seat 1: EvalHero (14500 in chips)
Seat 2: EvalVil (25500 in chips)
EvalHero: posts small blind 500
EvalVil: posts big blind 1000
*** HOLE CARDS ***
Dealt to EvalHero [Ah Qc]
EvalHero: raises 1200 to 2200
EvalVil: calls 1200
*** FLOP *** [Js 7d 2c]
EvalVil: checks
EvalHero: checks
*** TURN *** [Js 7d 2c] [9s]
EvalVil: checks
EvalHero: checks
*** RIVER *** [Js 7d 2c 9s] [4h]
EvalVil: checks
EvalHero: checks
*** SHOW DOWN ***
EvalVil: shows [Kd 8d] (high card King)
EvalHero: shows [Ah Qc] (high card Ace)
EvalHero collected 4400 from pot
*** SUMMARY ***
Total pot 4400 | Rake 0";
        let (canon, q) = crate::importer::process_hand_chunk(vec![h1_l1.into(), h2_l8.into()], true, 1);
        let receipt = db_arc.write().unwrap().ingest_hands("eval.txt", canon, q).unwrap();
        let uid2 = receipt.first_hand_uid.unwrap() + 1;
        let hero_pid = db_arc
            .read()
            .unwrap()
            .resolve_player_id(Room::PokerStars, "EvalHero")
            .unwrap()
            .unwrap();

        // Seed fresh (`evaluated_at = now`) V7 `evaluate` record in `.pddb`.
        let v7_eval = BulochkaEvalPayload {
            hand_id: "93002".into(),
            hero: Some("EvalHero".into()),
            source: "evaluate".into(),
            model_ver: 7,
            game_format: None,
            stakes: None,
            models_order: Vec::new(),
            flag_key: None,
            flag_keys: Vec::new(),
            month: None,
            size_lo: Vec::new(),
            size_hi: Vec::new(),
            remote_room: Some("PokerStars".into()),
            tournament_id: Some("887766".into()),
            tournament_name: None,
            tournament_buyin: None,
            decisions: vec![BulochkaDecisionDto {
                street: "flop".into(),
                pot_bb: 5.5,
                to_call_bb: 0.0,
                hero_action: "check".into(),
                models_consensus: "raise".into(),
                zone: "ok".into(),
                hero_dec_index: Some(0),
                hero_action_prob_avg: Some(0.30),
                topic: Some("OldV7Eval".into()),
                decision: None,
                tournament_type: Some("mtt".into()),
                bounty: Some(false),
                agree: None,
                allin_eff: None,
                models: Vec::new(),
            }],
        };
        let rec_v7 = build_eval_record(uid2, hero_pid, &v7_eval).unwrap();
        db_arc.read().unwrap().upsert_bulochka_hand_eval(&rec_v7).unwrap();

        // 1. Even with `force=false` and recent `evaluated_at`, V7 triggers upgrade -> sends starting_stack=20000 -> HTTP 500 falls back cleanly
        let Ok(fb) = evaluate_hand_remote_and_save(
            &state,
            &db_arc,
            &base_url,
            api_key,
            uid2,
            Some(hero_pid),
            None,
            false,
        )
        .await
        else {
            panic!("5xx must fall back to stale V7");
        };
        assert!(fb.cached_locally);
        assert_eq!(fb.charged, 0);
        assert_eq!(fb.eval.model_ver, 7);
        assert_eq!(srv_state.calls.load(Ordering::SeqCst), 1);
        let req1 = srv_state.last_req.lock().unwrap().clone().unwrap();
        assert_eq!(req1["starting_stack"].as_u64(), Some(20_000));

        // 2. When server returns 200 V9.1, local cache upgrades cleanly and preserves `agree` + `allin_eff`
        srv_state.return_500.store(false, Ordering::SeqCst);
        let Ok(up) = evaluate_hand_remote_and_save(
            &state,
            &db_arc,
            &base_url,
            api_key,
            uid2,
            Some(hero_pid),
            None,
            false,
        )
        .await
        else {
            panic!("V9.1 upgrade succeeds");
        };
        assert!(!up.cached_locally);
        assert_eq!(up.charged, 1);
        assert_eq!(up.eval.model_ver, 91);
        assert_eq!(up.eval.decisions[0].agree, Some(false));
        assert_eq!(up.eval.decisions[0].allin_eff, Some(true));
        assert_eq!(srv_state.calls.load(Ordering::SeqCst), 2);

        // 3. Repeat call with `force=false` now serves V9.1 from local cache without hitting HTTP
        let Ok(cached) = evaluate_hand_remote_and_save(
            &state,
            &db_arc,
            &base_url,
            api_key,
            uid2,
            Some(hero_pid),
            None,
            false,
        )
        .await
        else {
            panic!("V9.1 cached response");
        };
        assert!(cached.cached_locally);
        assert_eq!(cached.eval.model_ver, 91);
        assert_eq!(srv_state.calls.load(Ordering::SeqCst), 2);

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5085_est_hands_200_1600_and_ask_split_consensus_prompt() {
        assert_eq!(bulochka_est_hands(200 * 1000 + 256, true), 1000);
        assert_eq!(bulochka_est_hands(200 * 1000 + 257, true), 1001);
        assert_eq!(bulochka_est_hands(1600 * 1000, false), 1000);
        assert_eq!(bulochka_est_hands(1600 * 1000 + 1, false), 1001);

        let split_eval = BulochkaEvalPayload {
            hand_id: "94001".into(),
            hero: None,
            source: "vychitka".into(),
            model_ver: 91,
            game_format: None,
            stakes: None,
            models_order: Vec::new(),
            flag_key: None,
            flag_keys: Vec::new(),
            month: None,
            size_lo: Vec::new(),
            size_hi: Vec::new(),
            remote_room: None,
            tournament_id: None,
            tournament_name: None,
            tournament_buyin: None,
            decisions: vec![BulochkaDecisionDto {
                street: "flop".into(),
                pot_bb: 8.0,
                to_call_bb: 2.5,
                hero_action: "fold".into(),
                models_consensus: "allin".into(),
                zone: "<10%".into(),
                hero_dec_index: Some(0),
                hero_action_prob_avg: Some(0.03),
                topic: Some("vs CBet".into()),
                decision: None,
                tournament_type: Some("mtt".into()),
                bounty: Some(false),
                agree: Some(false),
                allin_eff: Some(true),
                models: vec![
                    BulochkaModelVoteDto {
                        model: "Glum".into(),
                        fold: 0.05,
                        check: 0.0,
                        call: 0.10,
                        raise: 0.65,
                        allin: 0.20,
                        raise_size_pot: None,
                        bins: None,
                    },
                    BulochkaModelVoteDto {
                        model: "Arkadij-2y".into(),
                        fold: 0.04,
                        check: 0.0,
                        call: 0.06,
                        raise: 0.20,
                        allin: 0.70,
                        raise_size_pot: None,
                        bins: None,
                    },
                    BulochkaModelVoteDto {
                        model: "TylerRM".into(),
                        fold: 0.02,
                        check: 0.0,
                        call: 0.10,
                        raise: 0.20,
                        allin: 0.68,
                        raise_size_pot: None,
                        bins: None,
                    },
                ],
            }],
        };

        let ru = build_ask_prompt("почему тут не пас?", "ru", Some(&split_eval), Some(0), "RAW_HH", false).unwrap();
        assert!(ru.contains("Все три модели против этого хода"), "ru={ru}");
        assert!(ru.contains("Glum: рейз 65 %"), "ru={ru}");
        assert!(ru.contains("Arkadij-2y: олл-ин 70 %"), "ru={ru}");
        assert!(ru.contains("TylerRM: олл-ин 68 %"), "ru={ru}");

        let en = build_ask_prompt("why not fold?", "en", Some(&split_eval), Some(0), "RAW_HH", false).unwrap();
        assert!(en.contains("All three models are against this move"), "en={en}");
        assert!(en.contains("Glum: raise 65 %"), "en={en}");
        assert!(en.contains("Arkadij-2y: all-in 70 %"), "en={en}");
        assert!(en.contains("TylerRM: all-in 68 %"), "en={en}");
    }

    #[test]
    fn v5086_cash_and_hu_ps_export_filters_sitout_and_keeps_fractional_blinds() {
        let cash6_raw = "\
PokerStars Hand #2500001001: Hold'em No Limit ($0.50/$1 USD) - 2026/12/01 12:00:00 ET
Table 'Ctesiphon II' 6-max Seat #1 is the button
Seat 1: HeroCash ($100 in chips)
Seat 2: SitOutReg ($100 in chips) is sitting out
Seat 3: SbCash ($100 in chips)
Seat 4: BbCash ($100 in chips)
Seat 5: CoCash ($100 in chips)
SbCash: posts small blind $0.50
BbCash: posts big blind $1
*** HOLE CARDS ***
Dealt to HeroCash [As Kd]
CoCash: folds
HeroCash: raises $1.50 to $2.50
SbCash: folds
BbCash: calls $1.50
*** FLOP *** [Ah 7c 2d]
BbCash: checks
HeroCash: bets $1.80
BbCash: folds
Uncalled bet ($1.80) returned to HeroCash
HeroCash collected $5.25 from pot
HeroCash: doesn't show hand
*** SUMMARY ***
Total pot $5.50 | Rake $0.25
Board [Ah 7c 2d]
Seat 1: HeroCash (button) collected ($5.25)
Seat 2: SitOutReg folded before Flop (didn't bet)
Seat 3: SbCash (small blind) folded before Flop
Seat 4: BbCash (big blind) folded on the Flop
Seat 5: CoCash folded before Flop (didn't bet)";

        let (mut canonical, quarantined) =
            crate::importer::process_hand_chunk(vec![cash6_raw.to_string()], true, 1);
        assert!(quarantined.is_empty(), "q={quarantined:?}");
        let ch = canonical.pop().expect("parsed 6max cash");
        let mut names = HashMap::new();
        let mut recs = Vec::new();
        let mut hero_pid = 0u64;
        for (i, p) in ch.players.into_iter().enumerate() {
            let pid = (i as u64) + 1;
            let mut r = p.rec;
            r.player_id = pid;
            if p.player_name == "HeroCash" {
                hero_pid = pid;
            }
            names.insert(pid, p.player_name);
            recs.push(r);
        }
        assert!(recs.len() >= 4, "recs={}", recs.len());
        let stored6 = StoredHand {
            hand: ch.hand_rec,
            events: ch.events,
            players: recs,
            raw_text: cash6_raw.to_string(),
            segment_id: 0,
            local_idx: 0,
            room_hand_id_num: 2500001001,
        };
        assert_eq!(classify_bulochka_stored(&stored6), Some(BulochkaDiscipline::Cash));
        let (ps_id, nick, hh6) =
            format_hand_as_ps_tournament_utc_with_names(&stored6, hero_pid, |pid| names.get(&pid).cloned())
                .expect("export cash6");
        assert_eq!(ps_id, "2500001001");
        assert_eq!(nick, "HeroCash");
        assert!(hh6.contains("Hold'em No Limit ($0.50/$1 USD)"), "hh6={hh6}");
        assert!(!hh6.contains("Tournament #"), "hh6={hh6}");
        assert!(!hh6.contains("Level"), "hh6={hh6}");
        assert!(!hh6.contains("SitOutReg"), "sitout leaked into hh6={hh6}");
        assert!(hh6.contains("posts small blind $0.50"), "hh6={hh6}");
        assert!(hh6.contains("posts big blind $1"), "hh6={hh6}");

        // HU Cash $5/$10 with EV Cashout allowed
        let hu_raw = "\
PokerStars Hand #2500002002: Hold'em No Limit ($5/$10 USD) - 2026/12/01 12:15:00 ET
Table 'HeadsUp II' 2-max Seat #1 is the button
Seat 1: HeroHU ($1000 in chips)
Seat 2: OppHU ($1000 in chips)
HeroHU: posts small blind $5
OppHU: posts big blind $10
*** HOLE CARDS ***
Dealt to HeroHU [As Ah]
HeroHU: raises $15 to $25
OppHU: calls $15
*** FLOP *** [Qs Jd Tc]
OppHU: checks
HeroHU: bets $100
OppHU: raises $875 to $975 and is all-in
HeroHU: calls $875 and is all-in
*** TURN *** [Qs Jd Tc] [2h]
*** RIVER *** [Qs Jd Tc 2h] [3d]
*** SHOW DOWN ***
OppHU: shows [Ks Kd] (a pair of Kings)
HeroHU: shows [As Ah] (a pair of Aces)
HeroHU cashed out the hand for $1600 | Cash Out Fee $16
*** SUMMARY ***
Total pot $2000 | Rake $2
Board [Qs Jd Tc 2h 3d]
Seat 1: HeroHU (button) (small blind) showed [As Ah] and won ($1998) with a pair of Aces (pot not awarded as player cashed out)
Seat 2: OppHU (big blind) showed [Ks Kd] and lost with a pair of Kings";
        let (mut can_hu, q_hu) = crate::importer::process_hand_chunk(vec![hu_raw.to_string()], true, 1);
        assert!(q_hu.is_empty(), "q_hu={q_hu:?}");
        let ch_hu = can_hu.pop().expect("parsed hu");
        let mut names_hu = HashMap::new();
        let mut recs_hu = Vec::new();
        let mut hero_hu_pid = 0u64;
        for (i, p) in ch_hu.players.into_iter().enumerate() {
            let pid = (i as u64) + 1;
            let mut r = p.rec;
            r.player_id = pid;
            if p.player_name == "HeroHU" {
                hero_hu_pid = pid;
            }
            names_hu.insert(pid, p.player_name);
            recs_hu.push(r);
        }
        let stored_hu = StoredHand {
            hand: ch_hu.hand_rec,
            events: ch_hu.events,
            players: recs_hu,
            raw_text: hu_raw.to_string(),
            segment_id: 0,
            local_idx: 0,
            room_hand_id_num: 2500002002,
        };
        assert_eq!(classify_bulochka_stored(&stored_hu), Some(BulochkaDiscipline::CashHu));
        let (_, _, hh_hu) =
            format_hand_as_ps_tournament_utc_with_names(&stored_hu, hero_hu_pid, |pid| {
                names_hu.get(&pid).cloned()
            })
            .expect("export hu cash");
        assert!(hh_hu.contains("Hold'em No Limit ($5/$10 USD)"), "hh_hu={hh_hu}");
        assert!(!hh_hu.contains("Tournament #"), "hh_hu={hh_hu}");

        // Strict cash rejections
        let mut ante_cash = stored6.clone();
        ante_cash.hand.ante_units = 10_000;
        assert_eq!(classify_bulochka_stored(&ante_cash), None);
        assert!(unsupported_bulochka_hand_reason(&ante_cash).contains("анте"));

        let mut straddle_cash = stored6.clone();
        straddle_cash.hand.flags |= hand_flags::HAS_STRADDLE;
        assert_eq!(classify_bulochka_stored(&straddle_cash), None);
        assert!(unsupported_bulochka_hand_reason(&straddle_cash).contains("страддлом"));

        let mut rit_cash = stored6.clone();
        rit_cash.hand.flags |= hand_flags::HAS_RIT;
        assert_eq!(classify_bulochka_stored(&rit_cash), None);
        assert!(unsupported_bulochka_hand_reason(&rit_cash).contains("Run It Twice"));

        let mut fullring_cash = stored6.clone();
        fullring_cash.hand.n_players = 8;
        assert_eq!(classify_bulochka_stored(&fullring_cash), None);
        assert!(unsupported_bulochka_hand_reason(&fullring_cash).contains("2–6max"));

        let mut plo_cash = stored6.clone();
        plo_cash.hand.game_type = GameType::Plo4 as u8;
        assert_eq!(classify_bulochka_stored(&plo_cash), None);

        let mut dead_post_cash = stored6.clone();
        let mut ev_dead = dead_post_cash.events[0];
        ev_dead.action = ActionKind::PostDead as u8;
        dead_post_cash.events.push(ev_dead);
        assert_eq!(classify_bulochka_stored(&dead_post_cash), None);
    }

    #[tokio::test]
    async fn v5086_cash_mistake_parsing_ask_prompt_and_evaluate_no_starting_stack() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5086_cash_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let db_dir = dir.join("v5086_cash.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_dir, true, true).unwrap();

        // 1. Parse /mistakes JSON for Cash 6-max & Cash HU
        let item_cash6 = serde_json::json!({
            "hand_id": "2500001001",
            "game_format": "cash",
            "stakes": "$0.50/$1",
            "models_order": ["Arbiter", "Gambit", "Verdict"],
            "tournament_type": "cash",
            "bounty": false,
            "tournament": { "id": "0", "name": "Cash $0.50/$1", "buyin": "$0.50/$1" },
            "spot": { "street": "preflop", "pot_bb": 1.5, "to_call_bb": 1.0 },
            "zone": "<10%",
            "hero_action": "fold",
            "models_consensus": "raise",
            "hero_action_prob_avg": 0.04,
            "hero_dec_index": 0,
            "room": "PokerStars",
            "nick": "HeroCash",
            "model_ver": 91,
            "models": [
                { "model": "Arbiter", "fold": 0.04, "check": 0.0, "call": 0.16, "raise": 0.80, "allin": 0.0 },
                { "model": "Gambit", "fold": 0.05, "check": 0.0, "call": 0.15, "raise": 0.80, "allin": 0.0 },
                { "model": "Verdict", "fold": 0.03, "check": 0.0, "call": 0.17, "raise": 0.80, "allin": 0.0 }
            ]
        });
        let p6 = parse_mistake_item_to_eval(&item_cash6, &[], &[]).expect("parse cash6");
        assert_eq!(p6.payload.game_format.as_deref(), Some("cash"));
        assert_eq!(p6.payload.stakes.as_deref(), Some("$0.50/$1"));
        assert_eq!(p6.payload.models_order, vec!["Arbiter", "Gambit", "Verdict"]);
        assert!(p6.payload.tournament_id.is_none());
        assert!(p6.payload.tournament_name.is_none());
        assert!(p6.payload.tournament_buyin.is_none());

        let item_hu = serde_json::json!({
            "hand_id": "2500002002",
            "game_format": "cash_hu",
            "stakes": "$5/$10",
            "models_order": ["Scalpel"],
            "tournament_type": "cash_hu",
            "bounty": false,
            "tournament": { "id": "0" },
            "spot": { "street": "preflop", "pot_bb": 1.5, "to_call_bb": 0.5 },
            "zone": "<10%",
            "hero_action": "fold",
            "models_consensus": "raise",
            "hero_action_prob_avg": 0.04,
            "hero_dec_index": 0,
            "room": "PokerStars",
            "nick": "HeroHU",
            "model_ver": 91,
            "models": [
                { "model": "Scalpel", "fold": 0.04, "check": 0.0, "call": 0.16, "raise": 0.80, "allin": 0.0 }
            ]
        });
        let phu = parse_mistake_item_to_eval(&item_hu, &[], &[]).expect("parse cash hu");
        assert_eq!(phu.payload.game_format.as_deref(), Some("cash_hu"));
        assert_eq!(phu.payload.stakes.as_deref(), Some("$5/$10"));
        assert_eq!(phu.payload.models_order, vec!["Scalpel"]);
        assert!(phu.payload.tournament_id.is_none());

        // Fallback format inference (Scalpel / Katana / legacy Kruassan -> cash_hu; 3-6max -> cash)
        let mk_fallback_ev = |names: &[&str]| {
            let mut ev = phu.payload.clone();
            ev.game_format = None;
            ev.stakes = Some("$5/$10".to_string());
            ev.models_order = names.iter().map(|s| (*s).to_string()).collect();
            if let Some(d) = ev.decisions.first_mut() {
                d.tournament_type = None;
                d.models = names
                    .iter()
                    .map(|name| BulochkaModelVoteDto {
                        model: (*name).to_string(),
                        fold: 0.04,
                        check: 0.0,
                        call: 0.16,
                        raise: 0.80,
                        allin: 0.0,
                        raise_size_pot: None,
                        bins: None,
                    })
                    .collect();
            }
            ev
        };
        assert_eq!(infer_payload_game_format(&mk_fallback_ev(&["Scalpel"])), Some("cash_hu"));
        assert_eq!(infer_payload_game_format(&mk_fallback_ev(&["Scalpel", "Katana"])), Some("cash_hu"));
        assert_eq!(infer_payload_game_format(&mk_fallback_ev(&["Kruassan"])), Some("cash_hu"));
        assert_eq!(infer_payload_game_format(&mk_fallback_ev(&["Arbiter", "Gambit", "Verdict"])), Some("cash"));

        // 2. Single-model Ask prompt + default Cash prompt
        let ru_hu = build_ask_prompt("", "ru", Some(&phu.payload), Some(0), "PokerStars Hand #2500002002: Hold'em No Limit ($5/$10 USD)", false).unwrap();
        assert!(ru_hu.contains("Модель Scalpel за рейз (80%)"), "ru_hu={ru_hu}");
        assert!(ru_hu.contains("Разбери эту кеш-раздачу:"), "ru_hu={ru_hu}");
        assert!(!ru_hu.contains("Все три модели"), "ru_hu={ru_hu}");

        let en_hu = build_ask_prompt("", "en", Some(&phu.payload), Some(0), "PokerStars Hand #2500002002: Hold'em No Limit ($5/$10 USD)", false).unwrap();
        assert!(en_hu.contains("Model Scalpel prefers raise (80%)"), "en_hu={en_hu}");
        assert!(en_hu.contains("Analyze this cash hand,"), "en_hu={en_hu}");
        assert_eq!(
            clean_cloud_ask_display_prompt("Вычитка: preflop, мой ход — fold.\nРазбери эту кеш-раздачу: где ключевое решение?\n\nPokerStars Hand #2500002002"),
            "Разобрать раздачу с Булочкой"
        );

        // 3. 422 Cash error code messages
        assert!(
            extract_api_error_message(r#"{"error":{"code":"cash_ante_unsupported","message":"ante"}}"#)
                .unwrap()
                .contains("анте")
        );
        assert!(
            extract_api_error_message(r#"{"error":{"code":"cash_straddle_unsupported","message":"straddle"}}"#)
                .unwrap()
                .contains("страддлом")
        );
        assert!(
            extract_api_error_message(r#"{"error":{"code":"cash_rit_unsupported","message":"rit"}}"#)
                .unwrap()
                .contains("Run It Twice")
        );
        assert!(
            extract_api_error_message(r#"{"error":{"code":"cash_fullring_unsupported","message":"9max"}}"#)
                .unwrap()
                .contains("2–6 активных игроков")
        );

        // 4. Live mock `/api/v1/hands/evaluate` on Cash HU hand: sends NO `starting_stack`, saves `game_format` + `stakes` + `models_order`
        let hu_old_raw = "\
PokerStars Hand #2500003003: Hold'em No Limit ($5/$10 USD) - 2025/05/01 12:15:00 UTC
Table 'HU Test' 2-max Seat #1 is the button
Seat 1: HeroHU ($1000 in chips)
Seat 2: OppHU ($1000 in chips)
HeroHU: posts small blind $5
OppHU: posts big blind $10
*** HOLE CARDS ***
Dealt to HeroHU [Ah Kh]
HeroHU: raises $15 to $25
OppHU: folds
Uncalled bet ($15) returned to HeroHU
HeroHU collected $20 from pot
*** SUMMARY ***
Total pot $20 | Rake 0
Board []
Seat 1: HeroHU (button) (small blind) collected ($20)
Seat 2: OppHU (big blind) folded before Flop";
        let (canonical, q) = crate::importer::process_hand_chunk(vec![hu_old_raw.to_string()], true, 1);
        let receipt = db_arc.write().unwrap().ingest_hands("hu.txt", canonical, q).unwrap();
        let hand_uid = receipt.first_hand_uid.unwrap();
        let hero_pid = db_arc
            .read()
            .unwrap()
            .resolve_player_id(Room::PokerStars, "HeroHU")
            .unwrap()
            .unwrap();

        let captured: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let cap_cl = captured.clone();
        let mock_app = axum::Router::new().route(
            "/api/v1/hands/evaluate",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let cap_in = cap_cl.clone();
                async move {
                    cap_in.lock().unwrap().push(body);
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "hand_id": "2500003003",
                            "model_ver": 91,
                            "game_format": "cash_hu",
                            "stakes": "$5/$10",
                            "models_order": ["Scalpel"],
                            "charged": 1,
                            "hands_left": 99,
                            "size_lo": [20.0],
                            "size_hi": [150.0],
                            "decisions": [{
                                "street": "preflop",
                                "pot_bb": 1.5,
                                "to_call_bb": 0.5,
                                "hero_action": "raise",
                                "models_consensus": "raise",
                                "zone": "ok",
                                "hero_dec_index": 0,
                                "hero_action_prob_avg": 0.96,
                                "topic": "Open",
                                "tournament_type": "cash_hu",
                                "bounty": false,
                                "models": [
                                    { "model": "Scalpel", "fold": 0.01, "check": 0.0, "call": 0.03, "raise": 0.96, "allin": 0.0 }
                                ]
                            }]
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });

        let eval_resp = evaluate_hand_remote_and_save(
            &state,
            &db_arc,
            &format!("http://{addr}"),
            "k_test",
            hand_uid,
            None,
            None,
            false,
        )
        .await
        .ok()
        .expect("cash hu evaluate ok");

        let sent = captured.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].get("starting_stack").is_none(), "cash must not send starting_stack: {:?}", sent[0]);
        let hh_sent = sent[0]["hand_history"].as_str().unwrap();
        assert!(hh_sent.contains("Hold'em No Limit ($5/$10 USD)"), "hh_sent={hh_sent}");
        assert!(!hh_sent.contains("Tournament #"), "hh_sent={hh_sent}");
        assert_eq!(eval_resp.eval.game_format.as_deref(), Some("cash_hu"));
        assert_eq!(eval_resp.eval.stakes.as_deref(), Some("$5/$10"));
        assert_eq!(eval_resp.eval.models_order, vec!["Scalpel"]);

        // 5. Vychitka preview counts MTT + Cash together and exposes eligible_mtt_hands & eligible_cash_hands
        let sel = VychitkaSelectionRequest {
            subject: SubjectSpec::Player { player_id: hero_pid },
            filter: None,
            hand_uids: vec![hand_uid],
            include_already_sent: true,
            max_hands: None,
            upload_name: None,
            coach_player_name: None,
        };
        let (prev, chosen) = {
            let db = db_arc.read().unwrap();
            scan_vychitka_candidates(&state, &db, &sel, true, &|| false).unwrap()
        };
        assert_eq!(prev.eligible_mtt_nlh, 1);
        assert_eq!(prev.eligible_cash_hands, 1);
        assert_eq!(prev.eligible_mtt_hands, 0);
        assert_eq!(chosen.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5089_56839_hero_beats_earlier_showdown_villain_across_none_unseated_and_alias() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5089_56839_{}_{}",
            std::process::id(),
            now_unix_secs()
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
        let state = crate::state::AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let db_path = dir.join("test_56839.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

        // Seat 3 (CO) shows [Kh Ks] at showdown BEFORE Seat 5 (Hero [Th Jc])!
        // Reproduces #56839 where villain `e6ce65cc` had hole_len=2 and sat before `Hero`.
        let hh_56839 = "\
PokerStars Hand #2500056839: Tournament #2200056839, $20+$20+$4 USD Hold'em No Limit - Level III (150/300) - 2025/05/01 02:16:14 UTC
Table '2200056839 1' 6-max Seat #4 is the button
Seat 1: b78500df (47635 in chips)
Seat 2: 67c3a5af (55239 in chips)
Seat 3: e6ce65cc (40808 in chips)
Seat 4: bbc88577 (39785 in chips)
Seat 5: Hero (44118 in chips)
Seat 6: 22f2f7bb (30337 in chips)
b78500df: posts the ante 45
67c3a5af: posts the ante 45
e6ce65cc: posts the ante 45
bbc88577: posts the ante 45
Hero: posts the ante 45
22f2f7bb: posts the ante 45
Hero: posts small blind 150
22f2f7bb: posts big blind 300
*** HOLE CARDS ***
Dealt to Hero [Th Jc]
b78500df: folds
67c3a5af: folds
e6ce65cc: raises 390 to 690
bbc88577: folds
Hero: calls 540
22f2f7bb: calls 390
*** FLOP *** [8s Qd 9c]
Hero: bets 855
22f2f7bb: calls 855
e6ce65cc: calls 855
*** TURN *** [8s Qd 9c] [9h]
Hero: bets 3240
22f2f7bb: calls 3240
e6ce65cc: calls 3240
*** RIVER *** [8s Qd 9c 9h] [Kd]
Hero: checks
22f2f7bb: checks
e6ce65cc: bets 35978 and is all-in
Hero: calls 35978
22f2f7bb: folds
*** SHOW DOWN ***
e6ce65cc: shows [Kh Ks] (a full house, Kings full of Nines)
Hero: shows [Th Jc] (a pair of Nines)
e6ce65cc collected 86581 from pot
*** SUMMARY ***
Total pot 86581 | Rake 0
Board [8s Qd 9c 9h Kd]
Seat 1: b78500df folded before Flop (didn't bet)
Seat 2: 67c3a5af folded before Flop (didn't bet)
Seat 3: e6ce65cc showed [Kh Ks] and won (86581)
Seat 4: bbc88577 (button) folded before Flop (didn't bet)
Seat 5: Hero (small blind) showed [Th Jc] and lost
Seat 6: 22f2f7bb (big blind) folded on the River";

        let hh_other = "\
PokerStars Hand #2500056899: Tournament #2200056899, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2025/05/01 03:00:00 UTC
Table '2200056899 1' 6-max Seat #1 is the button
Seat 1: GarryKane (10000 in chips)
Seat 2: OppOther (10000 in chips)
GarryKane: posts small blind 50
OppOther: posts big blind 100
*** HOLE CARDS ***
Dealt to GarryKane [As Kd]
GarryKane: raises 150 to 250
OppOther: folds
Uncalled bet (150) returned to GarryKane
GarryKane collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
Board []
Seat 1: GarryKane (button) (small blind) collected (200)
Seat 2: OppOther (big blind) folded before Flop";

        let (c1, q1) = crate::importer::process_hand_chunk(vec![hh_56839.into(), hh_other.into()], true, 1);
        let receipt = db_arc.write().unwrap().ingest_hands("56839.txt", c1, q1).unwrap();
        let hand_uid = receipt.first_hand_uid.expect("first_hand_uid");

        let (hero_pid, villain_pid, garry_pid, alias_id) = {
            let mut db = db_arc.write().unwrap();
            let stored = db.get_hand_by_uid(hand_uid).unwrap().unwrap();
            let hp = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
            let vp = db.resolve_player_id(Room::PokerStars, "e6ce65cc").unwrap().unwrap();
            let gp = db.resolve_player_id(Room::PokerStars, "GarryKane").unwrap().unwrap();
            let vp_rec = stored.players.iter().find(|p| p.player_id == vp).unwrap();
            let hp_rec = stored.players.iter().find(|p| p.player_id == hp).unwrap();
            assert_eq!(vp_rec.hole_len, 2);
            assert_eq!(vp_rec.preflop_flags & pf_flags::IS_HERO, 0);
            assert_eq!(hp_rec.hole_len, 2);
            assert_ne!(hp_rec.preflop_flags & pf_flags::IS_HERO, 0);
            let alias = db
                .create_alias("HeroMultiRoom", &serde_json::json!([gp, hp]).to_string())
                .unwrap();
            (hp, vp, gp, alias.alias_id)
        };
        assert_ne!(hero_pid, villain_pid);
        assert_ne!(garry_pid, hero_pid);

        {
            let db = db_arc.read().unwrap();
            let stored = db.get_hand_by_uid(hand_uid).unwrap().unwrap();
            // 1. target_player_id = None -> Hero (never earlier showdown villain e6ce65cc)
            let elig_none = compute_hand_eligibility(&db, &stored, None, 120);
            assert_eq!(elig_none.hero_player_id, Some(hero_pid));
            assert_eq!(elig_none.hero_nick.as_deref(), Some("Hero"));
            assert!(elig_none.can_evaluate);

            // 2. Unseated target_player_id (garry_pid) without alias -> resolves None -> Hero
            let resolved_unseated =
                resolve_target_player_for_hand(&state, &db, &stored, Some(garry_pid), None);
            assert_eq!(resolved_unseated, None);
            let elig_unseated = compute_hand_eligibility(&db, &stored, resolved_unseated, 120);
            assert_eq!(elig_unseated.hero_player_id, Some(hero_pid));
            assert_eq!(elig_unseated.hero_nick.as_deref(), Some("Hero"));

            // 3. Unseated target_player_id + multi-room alias -> resolves Hero
            let resolved_alias =
                resolve_target_player_for_hand(&state, &db, &stored, Some(garry_pid), Some(alias_id));
            assert_eq!(resolved_alias, Some(hero_pid));
            let (_, hn, ps_hh) = format_hand_as_ps_tournament_utc(&db, &stored, hero_pid).unwrap();
            assert_eq!(hn, "Hero");
            assert!(ps_hh.contains("Dealt to Hero [Th Jc]"), "ps_hh={ps_hh}");
            assert!(!ps_hh.contains("Dealt to e6ce65cc"), "ps_hh={ps_hh}");
        }

        let eval_bodies: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let ask_bodies: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let eval_cl = eval_bodies.clone();
        let ask_cl = ask_bodies.clone();
        let mock_app = axum::Router::new()
            .route(
                "/api/v1/hands/evaluate",
                axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let cap = eval_cl.clone();
                    async move {
                        cap.lock().unwrap().push(body);
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "hand_id": "2500056839",
                                "model_ver": 91,
                                "game_format": "mtt",
                                "models_order": ["Glum", "Arkadij-2y", "TylerRM"],
                                "charged": 20,
                                "hands_left": 9980,
                                "size_lo": [20.0],
                                "size_hi": [50.0],
                                "decisions": [{
                                    "street": "flop",
                                    "pot_bb": 7.8,
                                    "to_call_bb": 0.0,
                                    "hero_action": "bet",
                                    "models_consensus": "bet",
                                    "zone": "ok",
                                    "hero_dec_index": 1,
                                    "hero_action_prob_avg": 0.65,
                                    "models": [
                                        { "model": "Glum", "fold": 0.0, "check": 0.35, "call": 0.0, "raise": 0.65, "allin": 0.0 }
                                    ]
                                }]
                            })),
                        )
                    }
                }),
            )
            .route(
                "/api/v1/ask",
                axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let cap = ask_cl.clone();
                    async move {
                        cap.lock().unwrap().push(body);
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "id": "ask_56839_test",
                                "thread": "thr_56839_test",
                                "price_credits": 1
                            })),
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });

        {
            let mut gcfg = state.global_config.lock().unwrap();
            gcfg.set_setting(SETTING_BULOCHKA_API_KEY, "vyk_v5089_56839_key").unwrap();
            gcfg.set_setting(SETTING_BULOCHKA_BASE_URL, &base_url).unwrap();
        }

        let eval_res = evaluate_hand_remote_and_save(
            &state,
            &db_arc,
            &base_url,
            "vyk_v5089_56839_key",
            hand_uid,
            Some(garry_pid),
            Some(alias_id),
            false,
        )
        .await
        .ok()
        .expect("evaluate #56839");
        assert_eq!(eval_res.eval.hero.as_deref(), Some("Hero"));
        {
            let ev_sent = eval_bodies.lock().unwrap();
            assert_eq!(ev_sent.len(), 1);
            assert_eq!(ev_sent[0]["nick"].as_str(), Some("Hero"));
            let hh_sent = ev_sent[0]["hand_history"].as_str().unwrap();
            assert!(hh_sent.contains("Dealt to Hero [Th Jc]"), "hh_sent={hh_sent}");
            assert!(!hh_sent.contains("Dealt to e6ce65cc"), "hh_sent={hh_sent}");
        }

        let _ask_res = ask_bulochka_for_hand(
            State(state.clone()),
            AxumPath(hand_uid),
            Json(AskHandRequest {
                target_player_id: Some(garry_pid),
                alias_id: Some(alias_id),
                question: Some("Check Hero line".into()),
                model: Some("neon".into()),
                effort: None,
                lang: Some("ru".into()),
                thread_id: None,
                focus_dec_index: Some(1),
                player: None,
                expected_db_uuid: Some(db_arc.read().unwrap().db_uuid().to_string()),
            }),
        )
        .await
        .unwrap();
        {
            let ask_sent = ask_bodies.lock().unwrap();
            assert_eq!(ask_sent.len(), 1);
            let txt = ask_sent[0]["text"].as_str().unwrap();
            assert!(txt.contains("Dealt to Hero [Th Jc]"), "txt={txt}");
            assert!(!txt.contains("Dealt to e6ce65cc"), "txt={txt}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5089_59294_poisoned_caches_rejected_while_legit_hero_alias_preserved() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5089_59294_{}_{}",
            std::process::id(),
            now_unix_secs()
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
        let state = crate::state::AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let db_path = dir.join("test_59294.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

        // Seat 1 (3a3c1deb, BTN) opens & shows [9c 2d], Seat 2 (Hero, SB) holds [Kh 7h].
        let hh_59294 = "\
PokerStars Hand #2500059294: Tournament #2200059294, $30+$3 USD Hold'em No Limit - Level X (250/500) - 2025/05/01 01:44:45 UTC
Table '2200059294 1' 6-max Seat #1 is the button
Seat 1: 3a3c1deb (16632 in chips)
Seat 2: Hero (15632 in chips)
Seat 3: aa9ab7fe (21101 in chips)
3a3c1deb: posts the ante 60
Hero: posts the ante 60
aa9ab7fe: posts the ante 60
Hero: posts small blind 250
aa9ab7fe: posts big blind 500
*** HOLE CARDS ***
Dealt to Hero [Kh 7h]
3a3c1deb: raises 500 to 1000
Hero: calls 750
aa9ab7fe: folds
*** FLOP *** [Jc Td Ts]
Hero: checks
3a3c1deb: bets 945
Hero: calls 945
*** TURN *** [Jc Td Ts] [Qc]
Hero: checks
3a3c1deb: bets 1565
Hero: calls 1565
*** RIVER *** [Jc Td Ts Qc] [As]
Hero: bets 4335
3a3c1deb: raises 8727 to 13062 and is all-in
Hero: calls 7727 and is all-in
Uncalled bet (1000) returned to 3a3c1deb
*** SHOW DOWN ***
3a3c1deb: shows [9c 2d] (a pair of Tens)
Hero: shows [Kh 7h] (a straight, Ten to Ace)
Hero collected 31824 from pot
*** SUMMARY ***
Total pot 31824 | Rake 0
Board [Jc Td Ts Qc As]
Seat 1: 3a3c1deb (button) showed [9c 2d] and lost
Seat 2: Hero (small blind) showed [Kh 7h] and won (31824)
Seat 3: aa9ab7fe (big blind) folded before Flop";

        let (c1, q1) = crate::importer::process_hand_chunk(vec![hh_59294.into()], true, 1);
        assert!(q1.is_empty(), "59294 quarantined: {q1:?}");
        let receipt = db_arc.write().unwrap().ingest_hands("59294.txt", c1, q1).unwrap();
        let hand_uid = receipt.first_hand_uid.expect("first_hand_uid");

        let (hero_pid, villain_pid, hand_dedup) = {
            let db = db_arc.read().unwrap();
            let stored = db.get_hand_by_uid(hand_uid).unwrap().unwrap();
            let hp = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
            let vp = db.resolve_player_id(Room::PokerStars, "3a3c1deb").unwrap().unwrap();
            (hp, vp, stored.hand.dedup_key)
        };
        assert_ne!(hand_dedup, 0);

        let eval_bodies: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let eval_cl = eval_bodies.clone();
        let mock_app = axum::Router::new().route(
            "/api/v1/hands/evaluate",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let cap = eval_cl.clone();
                async move {
                    cap.lock().unwrap().push(body);
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "hand_id": "2500059294",
                            "model_ver": 91,
                            "game_format": "mtt",
                            "models_order": ["Glum", "Arkadij-2y", "TylerRM"],
                            "charged": 20,
                            "hands_left": 9960,
                            "size_lo": [20.0],
                            "size_hi": [50.0],
                            "decisions": [{
                                "street": "preflop",
                                "pot_bb": 2.86,
                                "to_call_bb": 1.5,
                                "hero_action": "call",
                                "models_consensus": "call",
                                "zone": "ok",
                                "hero_dec_index": 0,
                                "hero_action_prob_avg": 0.72,
                                "models": [
                                    { "model": "Glum", "fold": 0.1, "check": 0.0, "call": 0.72, "raise": 0.18, "allin": 0.0 }
                                ]
                            }]
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });

        let api_key = "vyk_v5089_59294_key";
        {
            let mut gcfg = state.global_config.lock().unwrap();
            gcfg.set_setting(SETTING_BULOCHKA_API_KEY, api_key).unwrap();
            gcfg.set_setting(SETTING_BULOCHKA_BASE_URL, &base_url).unwrap();
        }
        let scope_key = cabinet_scope_key(&base_url, api_key, None);

        let poison_payload = BulochkaEvalPayload {
            hand_id: "2500059294".into(),
            hero: Some("3a3c1deb".into()),
            source: "evaluate".into(),
            model_ver: TARGET_BULOCHKA_MODEL_VER,
            game_format: Some("mtt".into()),
            stakes: None,
            models_order: vec!["Glum".into()],
            flag_key: None,
            flag_keys: Vec::new(),
            month: Some("2025-05".into()),
            size_lo: vec![1.0],
            size_hi: vec![1.5],
            remote_room: Some("GGPoker".into()),
            tournament_id: None,
            tournament_name: None,
            tournament_buyin: None,
            decisions: vec![BulochkaDecisionDto {
                street: "preflop".into(),
                pot_bb: 2.22,
                to_call_bb: 0.0,
                hero_action: "raise".into(),
                models_consensus: "raise".into(),
                zone: "<10%".into(),
                hero_dec_index: Some(0),
                hero_action_prob_avg: Some(0.05),
                topic: Some("UO".into()),
                decision: None,
                tournament_type: Some("mtt".into()),
                bounty: Some(false),
                agree: None,
                allin_eff: None,
                models: vec![BulochkaModelVoteDto {
                    model: "Glum".into(),
                    fold: 0.01,
                    check: 0.0,
                    call: 0.0,
                    raise: 0.99,
                    allin: 0.0,
                    raise_size_pot: Some(0.9),
                    bins: None,
                }],
            }],
        };
        let poison_json = serde_json::to_string(&poison_payload).unwrap();

        // Seed poisoned rows across local (villain_pid FIRST, verify isolation, then legacy hero_player_id=0), global, & cabinet caches!
        {
            let db = db_arc.read().unwrap();
            db.upsert_bulochka_hand_eval(&pd_storage::BulochkaHandEvalRecord {
                hand_uid,
                hero_player_id: villain_pid,
                source: "evaluate".into(),
                worst_zone: "<10%".into(),
                primary_topic: "UO".into(),
                primary_street: "preflop".into(),
                hero_dec_index: 0,
                min_hero_prob: 0.05,
                reviewed: false,
                starred: false,
                payload_json: poison_json.clone(),
                updated_at: 2_000_000_000,
            })
            .unwrap();
            assert!(db.get_bulochka_hand_eval(hand_uid, Some(villain_pid)).unwrap().is_some());
            assert!(
                db.get_bulochka_hand_eval(hand_uid, Some(hero_pid)).unwrap().is_none(),
                "get_bulochka_hand_eval for hero_pid must ignore non-zero villain_pid"
            );
            let eval_map_before = db
                .get_bulochka_hand_evals_for_uids(&[hand_uid], Some(&[hero_pid]))
                .unwrap();
            assert!(
                !eval_map_before.contains_key(&hand_uid),
                "get_bulochka_hand_evals_for_uids must ignore villain_pid"
            );
            db.upsert_bulochka_hand_eval(&pd_storage::BulochkaHandEvalRecord {
                hand_uid,
                hero_player_id: 0,
                source: "evaluate".into(),
                worst_zone: "<10%".into(),
                primary_topic: "UO".into(),
                primary_street: "preflop".into(),
                hero_dec_index: 0,
                min_hero_prob: 0.05,
                reviewed: false,
                starred: false,
                payload_json: poison_json.clone(),
                updated_at: 2_000_000_000,
            })
            .unwrap();
            let batch = db
                .get_bulochka_badges_with_meta_for_hands_players(&[hand_uid], Some(&[hero_pid]))
                .unwrap();
            assert!(
                batch.iter().all(|r| r.badge.hero_player_id != villain_pid),
                "villain badge must not match hero_pid"
            );
            let eval_map_legacy = db
                .get_bulochka_hand_evals_for_uids(&[hand_uid], Some(&[hero_pid]))
                .unwrap();
            assert!(
                eval_map_legacy
                    .get(&hand_uid)
                    .is_none_or(|r| r.hero_player_id == 0),
                "get_bulochka_hand_evals_for_uids may only fall back to hero_player_id=0, never villain_pid"
            );
        }
        {
            let mut store = state.bulochka_cabinet.lock().unwrap();
            store
                .upsert_global_hand_eval(&pd_storage::BulochkaGlobalEvalRecord {
                    eval_key: format!("dk:{hand_dedup:016x}:hn:3a3c1deb"),
                    dedup_key: hand_dedup,
                    room_hand_id: "2500059294".into(),
                    room: "GGPoker".into(),
                    hero_nick: "3a3c1deb".into(),
                    position: "BTN".into(),
                    hole_cards: "Tc Qh".into(),
                    board_cards: "Jc Td Ts Qc As".into(),
                    timestamp_utc: 1_700_000_000,
                    net_bb: 0.0,
                    source: "evaluate".into(),
                    worst_zone: "<10%".into(),
                    primary_topic: "UO".into(),
                    primary_street: "preflop".into(),
                    hero_dec_index: 0,
                    min_hero_prob: 0.05,
                    reviewed: false,
                    starred: false,
                    payload_json: poison_json.clone(),
                    raw_text: String::new(),
                    source_db_path: dir.display().to_string(),
                    source_hand_uid: hand_uid,
                    source_hero_pid: villain_pid,
                    updated_at: 2_000_000_000,
                })
                .unwrap();
            store
                .upsert_cabinet_mistakes(&[pd_storage::BulochkaCabinetMistakeRecord {
                    scope_key: scope_key.clone(),
                    remote_hand_id: "cab_59294_poison".into(),
                    room_hand_id: "2500059294".into(),
                    room: "GGPoker".into(),
                    hero_nick: "3a3c1deb".into(),
                    position: "BTN".into(),
                    hole_cards: "Tc Qh".into(),
                    board_cards: "Jc Td Ts Qc As".into(),
                    timestamp_utc: 1_700_000_000,
                    net_bb: 0.0,
                    worst_zone: "<10%".into(),
                    primary_topic: "UO".into(),
                    primary_street: "preflop".into(),
                    hero_dec_index: 0,
                    min_hero_prob: 0.05,
                    reviewed: false,
                    starred: false,
                    payload_json: poison_json.clone(),
                    raw_text: String::new(),
                    dedup_key: hand_dedup,
                    updated_at: 2_000_000_000,
                }])
                .unwrap();
        }

        // State & badges for Hero MUST reject ALL 4 poisoned rows!
        let Json(st_clean) = get_hand_bulochka_state(
            State(state.clone()),
            AxumPath(hand_uid),
            Query(HandBulochkaQuery {
                target_player_id: None,
                alias_id: None,
                expected_db_uuid: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(st_clean.eligibility.hero_nick.as_deref(), Some("Hero"));
        assert!(st_clean.eval.is_none(), "poisoned caches leaked eval: {:?}", st_clean.eval);

        let Json(badges_resp) = get_hand_badges(
            State(state.clone()),
            Json(BadgesRequest {
                hand_uids: vec![hand_uid],
                hero_player_id: Some(hero_pid),
                alias_id: None,
            }),
        )
        .await
        .unwrap();
        assert!(
            !badges_resp.badges.contains_key(&hand_uid),
            "poisoned villain badge leaked to Hero: {:?}",
            badges_resp.badges
        );

        // Now verify legitimate cross-DB Hero alias (`GarryKane`, NOT seated at this table!) STILL hits!
        let mut garry_payload = poison_payload.clone();
        garry_payload.hero = Some("GarryKane".into());
        garry_payload.decisions[0].hero_action = "call".into();
        let garry_json = serde_json::to_string(&garry_payload).unwrap();
        {
            let store = state.bulochka_cabinet.lock().unwrap();
            store
                .upsert_global_hand_eval(&pd_storage::BulochkaGlobalEvalRecord {
                    eval_key: format!("dk:{hand_dedup:016x}:hn:garrykane"),
                    dedup_key: hand_dedup,
                    room_hand_id: "2500059294".into(),
                    room: "PokerStars".into(),
                    hero_nick: "GarryKane".into(),
                    position: "SB".into(),
                    hole_cards: "Kh 7h".into(),
                    board_cards: "Jc Td Ts Qc As".into(),
                    timestamp_utc: 1_700_000_000,
                    net_bb: 0.0,
                    source: "evaluate".into(),
                    worst_zone: "ok".into(),
                    primary_topic: "Call".into(),
                    primary_street: "preflop".into(),
                    hero_dec_index: 0,
                    min_hero_prob: 0.72,
                    reviewed: false,
                    starred: false,
                    payload_json: garry_json,
                    raw_text: String::new(),
                    source_db_path: dir.display().to_string(),
                    source_hand_uid: hand_uid,
                    source_hero_pid: hero_pid,
                    updated_at: 2_000_000_005,
                })
                .unwrap();
        }
        let Json(st_garry) = get_hand_bulochka_state(
            State(state.clone()),
            AxumPath(hand_uid),
            Query(HandBulochkaQuery {
                target_player_id: None,
                alias_id: None,
                expected_db_uuid: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            st_garry.eval.as_ref().and_then(|e| e.hero.as_deref()),
            Some("GarryKane")
        );

        // Force re-evaluate bypasses caches and hits remote with Hero
        let eval_res = evaluate_hand_remote_and_save(
            &state,
            &db_arc,
            &base_url,
            api_key,
            hand_uid,
            Some(hero_pid),
            None,
            true,
        )
        .await
        .ok()
        .expect("force re-evaluate #59294");
        assert_eq!(eval_res.eval.hero.as_deref(), Some("Hero"));
        let sent = eval_bodies.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["nick"].as_str(), Some("Hero"));
        assert!(sent[0]["hand_history"].as_str().unwrap().contains("Dealt to Hero [Kh 7h]"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5089_is_hero_without_cards_never_swaps_to_showdown_villain() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5089_nocards_{}_{}",
            std::process::id(),
            now_unix_secs()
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
        let state = crate::state::AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let db_path = dir.join("test_nocards.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

        let hh = "\
PokerStars Hand #2500059999: Tournament #2200059999, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2025/05/01 04:00:00 UTC
Table '2200059999 1' 6-max Seat #1 is the button
Seat 1: VillainShow (10000 in chips)
Seat 2: HeroNoCards (10000 in chips)
HeroNoCards: posts small blind 50
VillainShow: posts big blind 100
*** HOLE CARDS ***
Dealt to HeroNoCards [As Kd]
VillainShow: raises 150 to 250
HeroNoCards: calls 200
*** FLOP *** [2c 7d 9h]
HeroNoCards: checks
VillainShow: bets 250
HeroNoCards: calls 250
*** SHOW DOWN ***
VillainShow: shows [Qh Qc] (a pair of Queens)
HeroNoCards: mucks hand
VillainShow collected 1000 from pot
*** SUMMARY ***
Total pot 1000 | Rake 0
Board [2c 7d 9h]
Seat 1: VillainShow (button) showed [Qh Qc] and won (1000)
Seat 2: HeroNoCards (small blind) mucked [As Kd]";

        let (c1, q1) = crate::importer::process_hand_chunk(vec![hh.into()], true, 1);
        let receipt = db_arc.write().unwrap().ingest_hands("nocards.txt", c1, q1).unwrap();
        let hand_uid = receipt.first_hand_uid.expect("first_hand_uid");

        let db = db_arc.read().unwrap();
        let hero_pid = db.resolve_player_id(Room::PokerStars, "HeroNoCards").unwrap().unwrap();
        let mut stored = db.get_hand_by_uid(hand_uid).unwrap().unwrap();
        for p in &mut stored.players {
            if p.player_id == hero_pid {
                p.preflop_flags |= pf_flags::IS_HERO;
                p.hole_len = 0;
            }
        }
        let picked = select_bulochka_hero_rec(&stored.players, None, None, None, |_| None, false)
            .expect("hero picked");
        assert_eq!(picked.player_id, hero_pid);
        let elig = compute_hand_eligibility(&db, &stored, None, 120);
        assert_eq!(elig.hero_player_id, Some(hero_pid));
        assert_eq!(elig.hero_nick.as_deref(), Some("HeroNoCards"));
        assert!(!elig.has_hero_cards);
        assert!(!elig.can_evaluate);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5089_get_hand_and_open_hand_window_preserve_alias_id() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5089_alias_hand_{}_{}",
            std::process::id(),
            now_unix_secs()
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
        let state = crate::state::AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let db_path = dir.join("test_alias_hand.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

        let hh_gg = "\
PokerStars Hand #2500060001: Tournament #2200060001, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2025/05/01 05:00:00 UTC
Table '2200060001 1' 6-max Seat #1 is the button
Seat 1: VillAlias (10000 in chips)
Seat 2: HeroGG (10000 in chips)
VillAlias: posts small blind 50
HeroGG: posts big blind 100
*** HOLE CARDS ***
Dealt to HeroGG [Ac Kc]
VillAlias: calls 50
HeroGG: checks
*** SHOW DOWN ***
VillAlias: shows [Qd Qh] (a pair of Queens)
HeroGG: shows [Ac Kc] (high card Ace)
VillAlias collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
Board []
Seat 1: VillAlias (button) (small blind) showed [Qd Qh] and won (200)
Seat 2: HeroGG (big blind) showed [Ac Kc] and lost";
        let hh_wmx = "\
PokerStars Hand #2500060002: Tournament #2200060002, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2025/05/01 05:10:00 UTC
Table '2200060002 1' 6-max Seat #1 is the button
Seat 1: HeroWMX (10000 in chips)
Seat 2: OppWMX (10000 in chips)
HeroWMX: posts small blind 50
OppWMX: posts big blind 100
*** HOLE CARDS ***
Dealt to HeroWMX [Ah Ad]
HeroWMX: raises 150 to 250
OppWMX: folds
Uncalled bet (150) returned to HeroWMX
HeroWMX collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
Board []
Seat 1: HeroWMX (button) (small blind) collected (200)
Seat 2: OppWMX (big blind) folded before Flop";

        let (c1, q1) = crate::importer::process_hand_chunk(vec![hh_gg.into(), hh_wmx.into()], true, 1);
        let receipt = db_arc.write().unwrap().ingest_hands("alias_hand.txt", c1, q1).unwrap();
        let hand_uid = receipt.first_hand_uid.expect("first_hand_uid");

        let (hero_gg_pid, hero_wmx_pid, alias_id) = {
            let mut db = db_arc.write().unwrap();
            let p1 = db.resolve_player_id(Room::PokerStars, "HeroGG").unwrap().unwrap();
            let p2 = db.resolve_player_id(Room::PokerStars, "HeroWMX").unwrap().unwrap();
            let al = db
                .create_alias("MultiRoomAlias", &serde_json::json!([p2, p1]).to_string())
                .unwrap();
            (p1, p2, al.alias_id)
        };

        // Pass unseated `hero_wmx_pid` + `alias_id`: get_hand MUST resolve & mark `HeroGG` seat as `is_target`!
        let Json(detail) = crate::handlers_hands::get_hand(
            State(state.clone()),
            AxumPath(hand_uid),
            Query(crate::handlers_hands::GetHandQuery {
                target_player_id: Some(hero_wmx_pid),
                alias_id: Some(alias_id),
            }),
        )
        .await
        .unwrap();
        let target_seats: Vec<&str> = detail
            .seats
            .iter()
            .filter(|s| s.is_target)
            .map(|s| s.player_name.as_str())
            .collect();
        assert_eq!(target_seats, vec!["HeroGG"]);
        assert_eq!(
            detail.seats.iter().find(|s| s.player_name == "HeroGG").unwrap().player_id,
            hero_gg_pid
        );

        let Json(win_resp) = crate::handlers_hands::open_hand_window(
            State(state.clone()),
            Json(crate::handlers_hands::OpenHandWindowApiRequest {
                hand_uid,
                target_player_id: Some(hero_wmx_pid),
                alias_id: Some(alias_id),
                hand_list: vec![hand_uid],
                hand_targets: vec![],
                hand_aliases: vec![],
                mode: Some("plain".into()),
                unit: Some("bb".into()),
                mask: false,
                title: None,
                db_path: None,
                db_uuid: None,
            }),
        )
        .await
        .unwrap();
        assert!(win_resp.ok);
        assert!(
            win_resp.query.contains(&format!("&alias_id={alias_id}")),
            "query={}",
            win_resp.query
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5089_round2_eval_preview_study_set_and_badges_alias_cache_vs_poisoned() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5089_round2_alias_cache_{}",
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
        let state =
            crate::state::AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let api_key = "vyk_v5089_round2_key_0123456789abcdef";
        {
            let mut gcfg = state.global_config.lock().unwrap();
            gcfg.set_setting(SETTING_BULOCHKA_API_KEY, api_key).unwrap();
            gcfg.set_setting(SETTING_BULOCHKA_BASE_URL, "http://127.0.0.1:9")
                .unwrap();
        }
        *state.bulochka_account_cache.lock().unwrap() = Some(BulochkaAccountDto {
            hands_left: Some(1000),
            hands_held: 0,
            eval_left: None,
            credits_balance: Some(10),
            credits_held: 0,
            coach_mode: false,
            plan: None,
            trial: None,
            ask_models: Vec::new(),
            limits: BulochkaLimitsDto::default(),
            supports_me_endpoint: true,
        });

        let db_path = dir.join("test_59294_a.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

        let hh_59294 = "PokerStars Hand #2500059294: Tournament #2200059294, $30+$3 USD Hold'em No Limit - Level X (250/500) - 2025/05/01 01:44:45 UTC\nTable '2200059294 1' 6-max Seat #1 is the button\nSeat 1: 3a3c1deb (16632 in chips)\nSeat 2: Hero (15636 in chips)\n3a3c1deb: posts the ante 60\nHero: posts the ante 60\n3a3c1deb: posts small blind 250\nHero: posts big blind 500\n*** HOLE CARDS ***\nDealt to Hero [Kh 7h]\n3a3c1deb: raises 500 to 1000\nHero: calls 500\n*** FLOP *** [Jh Ts Th]\nHero: checks\n3a3c1deb: bets 945\nHero: calls 945\n*** SHOW DOWN ***\n3a3c1deb: shows [Tc Qh] (three of a kind, Tens)\nHero: shows [Kh 7h] (a pair of Tens)\n3a3c1deb collected 4010 from pot\n*** SUMMARY ***\nTotal pot 4010 | Rake 0\nBoard [Jh Ts Th]\nSeat 1: 3a3c1deb (button) (small blind) showed [Tc Qh] and won (4010)\nSeat 2: Hero (big blind) showed [Kh 7h] and lost";
        let (c1, q1) = crate::importer::process_hand_chunk(vec![hh_59294.into()], true, 1);
        let rc = db_arc.write().unwrap().ingest_hands("59294.txt", c1, q1).unwrap();
        let hand_uid = rc.first_hand_uid.unwrap();
        let (dedup_key, hero_pid) = {
            let db = db_arc.read().unwrap();
            let (h, _) = db.get_hand_summary_by_uid(hand_uid).unwrap().unwrap();
            let pid = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
            (h.dedup_key, pid)
        };
        let scope_key = cabinet_scope_key("http://127.0.0.1:9", api_key, None);

        // 1. Insert poisoned empty-hero & opponent rows across global_hand_evals & cabinet_mistakes
        // (both valid BulochkaEvalPayload AND partial JSON missing optional array fields).
        let poison_payload = serde_json::json!({
            "hand_id": "2500059294",
            "hero": "3a3c1deb",
            "source": "evaluate",
            "model_ver": TARGET_BULOCHKA_MODEL_VER,
            "decisions": [{
                "street": "preflop",
                "pot_bb": 2.86,
                "to_call_bb": 0.0,
                "hero_action": "raise",
                "models_consensus": "raise",
                "zone": "<10%",
                "hero_dec_index": 0,
                "hero_action_prob_avg": 0.05,
                "models": []
            }]
        })
        .to_string();
        let partial_poison_payload = r#"{"hand_id":"2500059294","hero":"3a3c1deb","source":"evaluate","model_ver":91,"decisions":[{"street":"preflop"}]}"#.to_string();
        {
            let mut store = state.bulochka_cabinet.lock().unwrap();
            for (ek, hn, pj) in [
                ("dk:poison:empty", "", poison_payload.clone()),
                ("dk:poison:villain", "3a3c1deb", poison_payload.clone()),
                ("dk:poison:partial", "", partial_poison_payload),
            ] {
                store
                    .upsert_global_hand_eval(&BulochkaGlobalEvalRecord {
                        eval_key: ek.into(),
                        dedup_key,
                        room_hand_id: "2500059294".into(),
                        room: "PokerStars".into(),
                        hero_nick: hn.into(),
                        position: "BTN".into(),
                        hole_cards: "Tc Qh".into(),
                        board_cards: "Jh Ts Th".into(),
                        timestamp_utc: 1746063885,
                        net_bb: 2.0,
                        source: "evaluate".into(),
                        worst_zone: "<10%".into(),
                        primary_topic: "poison".into(),
                        primary_street: "preflop".into(),
                        hero_dec_index: 0,
                        min_hero_prob: 0.05,
                        reviewed: false,
                        starred: false,
                        payload_json: pj,
                        raw_text: String::new(),
                        source_db_path: "poison.pddb".into(),
                        source_hand_uid: 1,
                        source_hero_pid: 1,
                        updated_at: 2000,
                    })
                    .unwrap();
            }
            store
                .upsert_cabinet_mistakes(&[BulochkaCabinetMistakeRecord {
                    scope_key: scope_key.clone(),
                    remote_hand_id: "rem_poison_59294".into(),
                    room_hand_id: "2500059294".into(),
                    room: "PokerStars".into(),
                    hero_nick: String::new(),
                    position: "BTN".into(),
                    hole_cards: "Tc Qh".into(),
                    board_cards: "Jh Ts Th".into(),
                    timestamp_utc: 1746063885,
                    net_bb: 2.0,
                    worst_zone: "<10%".into(),
                    primary_topic: "poison".into(),
                    primary_street: "preflop".into(),
                    hero_dec_index: 0,
                    min_hero_prob: 0.05,
                    reviewed: false,
                    starred: false,
                    payload_json: poison_payload.clone(),
                    raw_text: String::new(),
                    dedup_key,
                    updated_at: 2000,
                }])
                .unwrap();
        }

        // Also insert a legacy `hero_player_id = 0` poisoned local eval row (auditor P2-1):
        // preview_study_set & start_study_set must NOT treat it as cached for Hero!
        db_arc
            .read()
            .unwrap()
            .upsert_bulochka_hand_eval(&pd_storage::BulochkaHandEvalRecord {
                hand_uid,
                hero_player_id: 0,
                source: "evaluate".into(),
                worst_zone: "<10%".into(),
                primary_topic: "poison".into(),
                primary_street: "preflop".into(),
                hero_dec_index: 0,
                min_hero_prob: 0.05,
                reviewed: false,
                starred: false,
                payload_json: poison_payload.clone(),
                updated_at: 2000,
            })
            .unwrap();

        // Before clean alias cache: preview sees 0 cached (must evaluate 1), badges must NOT leak poisoned row!
        let Json(prev_before) = preview_study_set(
            State(state.clone()),
            Json(StudySetPreviewRequest {
                subject: SubjectSpec::Player { player_id: hero_pid },
                filter: None,
                hand_uids: vec![hand_uid],
                focus_street: None,
                stat_id: None,
                coach_player_name: None,
                include_already_sent: true,
                max_hands: Some(10),
            }),
        )
        .await
        .unwrap();
        assert_eq!(prev_before.cached_eval_hands, 0);
        assert_eq!(prev_before.to_evaluate_hands, 1);

        let Json(badges_before) = get_hand_badges(
            State(state.clone()),
            Json(BadgesRequest {
                hand_uids: vec![hand_uid],
                hero_player_id: Some(hero_pid),
                alias_id: None,
            }),
        )
        .await
        .unwrap();
        assert!(
            !badges_before.badges.contains_key(&hand_uid),
            "poisoned payload_hero='3a3c1deb' must not leak badge to Hero"
        );

        // 2. Insert legitimate cross-DB alias eval (`GarryKane`, not seated at this table).
        let garry_payload = serde_json::json!({
            "hand_id": "2500059294",
            "hero": "GarryKane",
            "source": "evaluate",
            "model_ver": TARGET_BULOCHKA_MODEL_VER,
            "decisions": [{
                "street": "preflop",
                "pot_bb": 2.86,
                "to_call_bb": 0.5,
                "hero_action": "call",
                "models_consensus": "call",
                "zone": "<10%",
                "hero_dec_index": 0,
                "hero_action_prob_avg": 0.72,
                "models": []
            }]
        })
        .to_string();
        {
            let store = state.bulochka_cabinet.lock().unwrap();
            store
                .upsert_global_hand_eval(&BulochkaGlobalEvalRecord {
                    eval_key: "dk:clean:garrykane".into(),
                    dedup_key,
                    room_hand_id: "2500059294".into(),
                    room: "PokerStars".into(),
                    hero_nick: "GarryKane".into(),
                    position: "BB".into(),
                    hole_cards: "Kh 7h".into(),
                    board_cards: "Jh Ts Th".into(),
                    timestamp_utc: 1746063885,
                    net_bb: -2.0,
                    source: "evaluate".into(),
                    worst_zone: "<10%".into(),
                    primary_topic: "BB Defense".into(),
                    primary_street: "preflop".into(),
                    hero_dec_index: 0,
                    min_hero_prob: 0.72,
                    reviewed: false,
                    starred: false,
                    payload_json: garry_payload,
                    raw_text: String::new(),
                    source_db_path: "ps.pddb".into(),
                    source_hand_uid: 7,
                    source_hero_pid: 7,
                    updated_at: 1500,
                })
                .unwrap();
        }

        // Now preview_study_set, get_hand_badges, start_study_set, and evaluate_hand_remote_and_save MUST hit GarryKane!
        let Json(prev_after) = preview_study_set(
            State(state.clone()),
            Json(StudySetPreviewRequest {
                subject: SubjectSpec::Player { player_id: hero_pid },
                filter: None,
                hand_uids: vec![hand_uid],
                focus_street: None,
                stat_id: None,
                coach_player_name: None,
                include_already_sent: true,
                max_hands: Some(10),
            }),
        )
        .await
        .unwrap();
        assert_eq!(prev_after.cached_eval_hands, 1);
        assert_eq!(prev_after.to_evaluate_hands, 0);
        assert_eq!(prev_after.study_all_cost_hands, 0);

        let Json(badges_after) = get_hand_badges(
            State(state.clone()),
            Json(BadgesRequest {
                hand_uids: vec![hand_uid],
                hero_player_id: Some(hero_pid),
                alias_id: None,
            }),
        )
        .await
        .unwrap();
        let b = badges_after.badges.get(&hand_uid).expect("GarryKane badge hit");
        assert_eq!(b.primary_topic, "BB Defense");

        let Json(started) = start_study_set(
            State(state.clone()),
            Json(StartStudySetRequest {
                name: Some("qa_cache".into()),
                mode: "study_all".into(),
                subject: SubjectSpec::Player { player_id: hero_pid },
                filter: None,
                hand_uids: vec![hand_uid],
                focus_street: None,
                stat_id: None,
                coach_player_name: None,
                include_already_sent: true,
                max_hands: Some(10),
                folder: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(started.set.total_hands, 1);
        assert_eq!(started.set.cached_hands, 1);
        assert_eq!(started.set.charged_hands, 0);

        // Verify evaluate_hand_remote_and_save on a fresh 2nd DB with zero local evals hits global cache (charged=0, no HTTP).
        let db_path_2 = dir.join("test_59294_b.pddb");
        let (_p2, db_arc_2) = state.open_or_create_db(&db_path_2, true, true).unwrap();
        let (c2, q2) = crate::importer::process_hand_chunk(vec![hh_59294.into()], true, 1);
        let rc2 = db_arc_2.write().unwrap().ingest_hands("59294_b.txt", c2, q2).unwrap();
        let hand_uid_2 = rc2.first_hand_uid.unwrap();
        let hero_pid_2 = db_arc_2
            .read()
            .unwrap()
            .resolve_player_id(Room::PokerStars, "Hero")
            .unwrap()
            .unwrap();
        let eval_resp = match evaluate_hand_remote_and_save(
            &state,
            &db_arc_2,
            "http://127.0.0.1:9",
            api_key,
            hand_uid_2,
            Some(hero_pid_2),
            None,
            false,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => panic!("must hit GarryKane global cache without HTTP call: {}", e.api.message),
        };
        assert_eq!(eval_resp.charged, 0);
        assert_eq!(eval_resp.eval.hero.as_deref(), Some("GarryKane"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5089_round2_batch_hand_summaries_preserves_alias_id() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5089_round2_summaries_alias_{}",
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
        let state =
            crate::state::AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let db_path = dir.join("test_summaries_alias.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

        let hh_gg = "PokerStars Hand #2500060002: Tournament #2200060002, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2025/05/01 05:00:00 UTC\nTable '2200060002 1' 6-max Seat #1 is the button\nSeat 1: VillAlias (10000 in chips)\nSeat 2: HeroGG (10000 in chips)\nVillAlias: posts small blind 50\nHeroGG: posts big blind 100\n*** HOLE CARDS ***\nDealt to HeroGG [Th Jc]\nVillAlias: raises 150 to 250\nHeroGG: calls 150\n*** SHOW DOWN ***\nVillAlias: shows [Kd Kc] (a pair of Kings)\nHeroGG: shows [Th Jc] (high card King)\nVillAlias collected 500 from pot\n*** SUMMARY ***\nTotal pot 500 | Rake 0\nSeat 1: VillAlias (button) (small blind) showed [Kd Kc] and won (500)\nSeat 2: HeroGG (big blind) showed [Th Jc] and lost";
        let hh_wmx = "PokerStars Hand #2500060003: Tournament #2200060003, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2025/05/01 06:00:00 UTC\nTable '2200060003 1' 6-max Seat #1 is the button\nSeat 1: HeroWMX (10000 in chips)\nSeat 2: OppWMX (10000 in chips)\nHeroWMX: posts small blind 50\nOppWMX: posts big blind 100\n*** HOLE CARDS ***\nDealt to HeroWMX [As Kd]\nHeroWMX: raises 150 to 250\nOppWMX: folds\nUncalled bet (150) returned to HeroWMX\nHeroWMX collected 200 from pot\n*** SUMMARY ***\nTotal pot 200 | Rake 0\nSeat 1: HeroWMX (button) (small blind) collected (200)\nSeat 2: OppWMX (big blind) folded before Flop";
        let (c1, q1) = crate::importer::process_hand_chunk(vec![hh_gg.into(), hh_wmx.into()], true, 1);
        let rc = db_arc.write().unwrap().ingest_hands("sa.txt", c1, q1).unwrap();
        let hand_uid = rc.first_hand_uid.unwrap();

        let (hero_wmx_pid, alias_id) = {
            let mut db = db_arc.write().unwrap();
            let p1 = db.resolve_player_id(Room::PokerStars, "HeroGG").unwrap().unwrap();
            let p2 = db.resolve_player_id(Room::PokerStars, "HeroWMX").unwrap().unwrap();
            let al = db
                .create_alias("MultiAliasSum", &serde_json::json!([p2, p1]).to_string())
                .unwrap();
            (p2, al.alias_id)
        };

        let Json(res) = crate::handlers_hands::batch_hand_summaries(
            State(state.clone()),
            Json(crate::handlers_hands::HandSummariesRequest {
                hand_uids: vec![hand_uid],
                target_player_id: Some(hero_wmx_pid),
                alias_id: Some(alias_id),
            }),
        )
        .await
        .unwrap();
        assert_eq!(res.items.len(), 1);
        assert_eq!(res.items[0].player_name, "HeroGG");
        assert_eq!(res.items[0].hole_cards, vec!["Th", "Jc"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5091_study_eval_version_hero_backfill_and_remote_mistakes_isolation() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5091_bulochka_iso_{}",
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
        let state =
            crate::state::AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();

        // 1. pick_best_local_study_eval: reject V7, reject wrong hero/literal "Hero" without allow_alias, accept legacy pid=0 exact nick at V9.1
        let mk_eval = |pid: u64, updated: i64, ver: u32, hero: &str| BulochkaHandEvalRecord {
            hand_uid: 1,
            hero_player_id: pid,
            source: "evaluate".into(),
            worst_zone: "ok".into(),
            primary_topic: "".into(),
            primary_street: "preflop".into(),
            hero_dec_index: 0,
            min_hero_prob: 0.7,
            reviewed: false,
            starred: false,
            payload_json: serde_json::json!({
                "hand_id": "1001",
                "hero": hero,
                "source": "evaluate",
                "model_ver": ver,
                "decisions": []
            })
            .to_string(),
            updated_at: updated,
        };
        let stale_v7 = mk_eval(10, 9_000, 7, "Alpha");
        let wrong_opp = mk_eval(0, 8_000, TARGET_BULOCHKA_MODEL_VER, "Villain");
        let lit_hero = mk_eval(0, 8_500, TARGET_BULOCHKA_MODEL_VER, "Hero");
        let valid_legacy = mk_eval(0, 7_000, TARGET_BULOCHKA_MODEL_VER, "Alpha");
        let study_evals = [stale_v7, wrong_opp, lit_hero, valid_legacy];
        let picked = pick_best_local_study_eval(
            &study_evals,
            10,
            Some("Alpha"),
            false,
            &["Villain".to_string()],
        )
        .expect("exact legacy hero_player_id=0 V9.1 must match");
        assert_eq!(picked.updated_at, 7_000);

        // 2. format_raw_hand_for_backfill strict isolation by source_db_path, dedup_key, hero_nick
        let db_a_path = dir.join("db_a.pddb");
        let (_pa, db_a) = state.open_or_create_db(&db_a_path, true, true).unwrap();
        let hh = "PokerStars Hand #2500090001: Hold'em No Limit ($0.50/$1.00 USD) - 2025/05/01 05:00:00 UTC\nTable 'T1' 6-max Seat #1 is the button\nSeat 1: Alpha ($100 in chips)\nSeat 2: Bravo ($100 in chips)\nAlpha: posts small blind $0.50\nBravo: posts big blind $1.00\n*** HOLE CARDS ***\nDealt to Alpha [As Kd]\nAlpha: raises $2.00 to $2.50\nBravo: folds\nUncalled bet ($1.50) returned to Alpha\nAlpha collected $2.00 from pot\n*** SUMMARY ***\nTotal pot $2.00 | Rake $0";
        let (c1, q1) = crate::importer::process_hand_chunk(vec![hh.into()], true, 1);
        let rc = db_a.write().unwrap().ingest_hands("a.txt", c1, q1).unwrap();
        let uid = rc.first_hand_uid.unwrap();
        let (dedup_key, alpha_pid) = {
            let db = db_a.read().unwrap();
            let (h, _) = db.get_hand_summary_by_uid(uid).unwrap().unwrap();
            let pid = db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap();
            (h.dedup_key, pid)
        };

        let db_b_path = dir.join("db_b.pddb");
        let (_pb, db_b) = state.open_or_create_db(&db_b_path, true, true).unwrap();
        let active_a = (db_a_path.clone(), db_a.clone());
        let active_b = (db_b_path.clone(), db_b.clone());

        let base_cand = CloudEvalBackfillCandidate {
            eval_key: "ek1".into(),
            dedup_key,
            hero_nick: "Alpha".into(),
            room: "PokerStars".into(),
            raw_text: String::new(),
            source_db_path: db_a_path.display().to_string(),
            source_hand_uid: uid,
            source_hero_pid: alpha_pid,
        };
        assert!(format_raw_hand_for_backfill(Some(&active_b), &base_cand).is_none());
        let wrong_dedup = CloudEvalBackfillCandidate {
            dedup_key: dedup_key ^ 0xFFFF,
            ..base_cand.clone()
        };
        assert!(format_raw_hand_for_backfill(Some(&active_a), &wrong_dedup).is_none());
        let wrong_nick = CloudEvalBackfillCandidate {
            hero_nick: "SomebodyElse".into(),
            ..base_cand.clone()
        };
        assert!(format_raw_hand_for_backfill(Some(&active_a), &wrong_nick).is_none());
        assert!(format_raw_hand_for_backfill(Some(&active_a), &base_cand).is_some());

        // 3. persist_remote_mistakes_into_db must NOT blindly match raw hid.parse::<u64>() == hand_uid!
        let mut by_hid = HashMap::new();
        let mut payload: BulochkaEvalPayload = serde_json::from_value(serde_json::json!({
            "hand_id": uid.to_string(),
            "hero": "Alpha",
            "source": "vychitka",
            "model_ver": TARGET_BULOCHKA_MODEL_VER,
            "decisions": []
        }))
        .unwrap();
        payload.hand_id = uid.to_string();
        by_hid.insert(
            uid.to_string(),
            ParsedRemoteMistake {
                hand_id: uid.to_string(),
                room: Some("PokerStars".into()),
                hero_nick: Some("Alpha".into()),
                done: false,
                starred: false,
                hand_history: None,
                payload,
            },
        );
        let db_read = db_a.read().unwrap();
        let (saved, _, _, _) =
            persist_remote_mistakes_into_db(&db_read, &by_hid, alpha_pid, "src_test").unwrap();
        assert_eq!(saved, 0, "must not blindly match unsent numeric hand_uid strings");

        drop(db_read);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5092_wave2_bulochka_hero_isolation_backfill_cash_and_dto_mp1() {
        // 1. `local_eval_payload_matches_hero_for_row` perspective guards
        assert!(local_eval_payload_matches_hero_for_row(
            "{}",
            42,
            Some("Villain"),
            false,
            &[],
        ));
        assert!(!local_eval_payload_matches_hero_for_row(
            "{}",
            0,
            Some("Villain"),
            false,
            &[],
        ));
        assert!(!local_eval_payload_matches_hero_for_row(
            r#"{"hero":"Hero","decisions":[]}"#,
            42,
            Some("Villain"),
            false,
            &["Hero".into()],
        ));
        assert!(local_eval_payload_matches_hero_for_row(
            r#"{"hero":"Hero","decisions":[]}"#,
            7,
            Some("TylerRM"),
            true,
            &["Villain".into()],
        ));

        // 2. `format_raw_hand_for_backfill` must accept PokerStars Cash raw text as well as MTT
        let cash_ps_raw = "\
PokerStars Hand #99001122:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 UTC
Table 'CashBackfill' 6-max Seat #1 is the button
Seat 1: Hero ($100 in chips)
Seat 2: Opp ($100 in chips)";
        let cash_cand = CloudEvalBackfillCandidate {
            eval_key: "ek_cash".into(),
            dedup_key: 123,
            hero_nick: "Hero".into(),
            room: "PokerStars".into(),
            raw_text: cash_ps_raw.into(),
            source_db_path: String::new(),
            source_hand_uid: 0,
            source_hero_pid: 0,
        };
        assert!(
            format_raw_hand_for_backfill(None, &cash_cand).is_some(),
            "PS Cash raw text must qualify for raw-text backfill"
        );

        // 3. `AskPresenceSet::matches_hand_strict` blocks anonymous cloud asks from Villain perspective
        let mut ap = pd_storage::AskPresenceSet::default();
        let anon_dk = pd_model::compute_hand_dedup_key(pd_model::Room::PokerStars, "555666777");
        ap.dedup_keys.insert(anon_dk);
        assert!(ap.matches_hand_strict(
            None,
            None,
            &[anon_dk],
            None,
            Some("TylerRM"),
            true,
            &[],
        ));
        assert!(!ap.matches_hand_strict(
            None,
            None,
            &[anon_dk],
            None,
            Some("Villain"),
            false,
            &[],
        ));

        // 4. `dto::parse_position` maps `MP1 -> LJ` and `MP2 -> HJ`
        assert_eq!(crate::dto::parse_position("MP1").unwrap(), pd_model::Position::Lj);
        assert_eq!(crate::dto::parse_position("MP2").unwrap(), pd_model::Position::Hj);
    }

    #[test]
    fn v5105_vychitka_upload_preserves_native_rooms_titles_and_fallbacks() {
        let dir = std::env::temp_dir().join(format!(
            "pd_vychitka_rooms_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("rooms.pddb");
        let mut db = Database::open_or_create(&db_path).expect("open db");

        // Real-room MTT & Cash hand histories (same player `HeroMix` / `<nickname>HeroMix</nickname>`)
        let wmx_mtt = "\
Winamax Poker - Tournament \"APOLLO KO €50\" buyIn: 45€ + 5€ level: 3 - HandId: #5313753531683963052-97-1797377727 - Holdem no limit (100/200) - 2026/12/15 18:10:00 UTC
Table: 'APOLLO KO €50(380319998)#02' 6-max (real money) Seat #1 is the button
Seat 1: HeroMix (10000)
Seat 2: WmxVillain (10000)
*** ANTE/BLINDS ***
HeroMix posts small blind 100
WmxVillain posts big blind 200
*** PRE-FLOP ***
Dealt to HeroMix [Ah Kd]
HeroMix raises 200 to 400
WmxVillain folds
*** SUMMARY ***
Total pot 600 | No rake
Seat 1: HeroMix (small blind) collected 600";

        let wmx_cash = "\
Winamax Poker - CashGame - HandId: #5313753531683963053-1-1797377800 - Holdem no limit (0.50€/1€) - 2026/12/15 18:12:00 UTC
Table: 'WmxCashTbl' 6-max (real money) Seat #1 is the button
Seat 1: HeroMix (100€)
Seat 2: WmxVillain (100€)
*** ANTE/BLINDS ***
HeroMix posts small blind 0.50€
WmxVillain posts big blind 1€
*** PRE-FLOP ***
Dealt to HeroMix [Qs Qd]
HeroMix raises 1.50€ to 2.50€
WmxVillain folds
*** SUMMARY ***
Total pot 3.50€ | No rake
Seat 1: HeroMix (small blind) collected 3.50€";

        let gg_mtt = "\
Poker Hand #TM482910234: Tournament #19887766, Bounty Hunters $54 Hold'em No Limit - Level3(100/200) - 2026/12/15 18:14:00
Table '42' 6-max Seat #1 is the button
Seat 1: HeroMix (10,000 in chips)
Seat 2: GgOpp (10,000 in chips)
HeroMix: posts small blind 100
GgOpp: posts big blind 200
*** HOLE CARDS ***
Dealt to HeroMix [Ac Kc]
HeroMix: raises 200 to 400
GgOpp: folds
Uncalled bet (200) returned to HeroMix
HeroMix collected 400 from pot
*** SUMMARY ***
Total pot 400 | Rake 0
Seat 1: HeroMix (button) (small blind) collected (400)";

        let ip_xml_mtt = r#"<?xml version="1.0" encoding="utf-8"?>
<root>
<general>
  <nickname>HeroMix</nickname>
  <tournamentcode>77441122</tournamentcode>
  <tournamentname>BHS|€25 Mystery Main</tournamentname>
  <buyin>€11.25 + €11.25 + €2.50</buyin>
  <tablesize>6</tablesize>
  <currency>EUR</currency>
</general>
<game gamecode="9911223344">
  <general>
    <startdate>2026-12-15 18:16:00</startdate>
    <smallblind>100</smallblind>
    <bigblind>200</bigblind>
    <players>
      <player seat="1" name="HeroMix" chips="10000" dealer="1" win="400" bet="400"/>
      <player seat="2" name="IpOpp" chips="10000" dealer="0" win="0" bet="200"/>
    </players>
  </general>
  <round no="0">
    <action no="1" player="HeroMix" type="1" sum="100"/>
    <action no="2" player="IpOpp" type="2" sum="200"/>
  </round>
  <round no="1">
    <cards type="Pocket" player="HeroMix">HA DK</cards>
    <cards type="Pocket" player="IpOpp">X X</cards>
    <action no="3" player="HeroMix" type="23" sum="400"/>
    <action no="4" player="IpOpp" type="0" sum="0"/>
  </round>
</game>
</root>"#;

        let e888_mtt = "\
***** Hand History for Game 6655443322 *****
100/200 Blinds No Limit Holdem - *** 15 12 2026 18:18:00
Tournament #88112233 $10 + $1 - Table #7 6 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: HeroMix ( 10,000 )
Seat 2: Opp888 ( 10,000 )
HeroMix posts small blind [100]
Opp888 posts big blind [200]
** Dealing down cards **
Dealt to HeroMix [Ad, Ks]
HeroMix raises [400]
Opp888 folds
** Summary **
HeroMix collected [400]";

        let wpn_mtt = "\
Game Hand #2233445566 - Tournament #55667788 - Holdem(No Limit) - Level 2 (100/200) - 2026/12/15 18:20:00 UTC
Table 'WPN Turbo' 6-max Seat #1 is the button
Seat 1: HeroMix (10000)
Seat 2: WpnOpp (10000)
HeroMix posts the small blind 100
WpnOpp posts the big blind 200
*** HOLE CARDS ***
Dealt to HeroMix [Qh Qs]
HeroMix raises 200 to 400
WpnOpp folds
Uncalled bet (200) returned to HeroMix
HeroMix collected 400 from pot
*** SUMMARY ***
Total pot 400 | Rake 0
Seat 1: HeroMix (button) (small blind) collected 400";

        let cp2026_mtt = "\
CoinPoker Hand #4455667788: NLH (100/200) 2026/12/15 18:22:00 UTC
Tournament 'Coin PKO €100' '33445566' 6-max Seat #1 is the button
Seat 1: HeroMix (10000 in chips)
Seat 2: CpOpp (10000 in chips)
HeroMix: posts small blind 100
CpOpp: posts big blind 200
*** HOLE CARDS ***
Dealt to HeroMix [Jh Jd]
HeroMix: raises 200 to 400
CpOpp: folds
HeroMix: RETURN 200
HeroMix collected 400 from pot
*** SUMMARY ***
Total pot 400 | Rake 0";

        let ps_mtt = "\
PokerStars Hand #2599887766: Tournament #11229988, $10+$1 USD Hold'em No Limit - Level II (100/200) - 2026/12/15 18:24:00 ET
Table '11229988 12' 6-max Seat #1 is the button
Seat 1: HeroMix (10000 in chips)
Seat 2: PsOpp (10000 in chips)
HeroMix: posts small blind 100
PsOpp: posts big blind 200
*** HOLE CARDS ***
Dealt to HeroMix [Th Td]
HeroMix: raises 200 to 400
PsOpp: folds
Uncalled bet (200) returned to HeroMix
HeroMix collected 400 from pot
*** SUMMARY ***
Total pot 400 | Rake 0";

        // Opponent-study hand from GG where `HeroMix` was NOT `Dealt to` (`Dealt to StudyOpp` instead) -> must use FallbackH2nMtt with `GG Network Hand #` & `Dealt to HeroMix`!
        let gg_opp_mtt = "\
Poker Hand #TM482910999: Tournament #19887767, Bounty Hunters $21 Hold'em No Limit - Level1(50/100) - 2026/12/15 18:26:00
Table '9' 6-max Seat #1 is the button
Seat 1: StudyOpp (10,000 in chips)
Seat 2: HeroMix (10,000 in chips)
StudyOpp: posts small blind 50
HeroMix: posts big blind 100
*** HOLE CARDS ***
Dealt to StudyOpp [7s 2d]
StudyOpp: calls 50
HeroMix: raises 200 to 300
StudyOpp: calls 200
*** FLOP *** [As Kd Qh]
HeroMix: bets 200
StudyOpp: folds
Uncalled bet (200) returned to HeroMix
*** SHOW DOWN ***
HeroMix: shows [Ac Ad]
HeroMix collected 600 from pot
*** SUMMARY ***
Total pot 600 | Rake 0";

        // Opponent-study Winamax hand (Dealt to StudyOpp, HeroMix shows at showdown) -> must route
        // to FallbackH2nMtt with `Winamax Hand #<tour>-<seq>-<ts>` thanks to `-` in ps_id check.
        let wmx_opp_mtt = "\
Winamax Poker - Tournament \"WINAMAX SERIES €100\" buyIn: 90€ + 10€ level: 4 - HandId: #5313753531683963099-12-1797377900 - Holdem no limit (150/300) - 2026/12/15 18:28:00 UTC
Table: 'WINAMAX SERIES €100(380320111)#01' 6-max (real money) Seat #1 is the button
Seat 1: StudyOpp (10000)
Seat 2: HeroMix (10000)
*** ANTE/BLINDS ***
StudyOpp posts small blind 150
HeroMix posts big blind 300
*** PRE-FLOP ***
Dealt to StudyOpp [8c 3d]
StudyOpp calls 150
HeroMix raises 450 to 750
StudyOpp calls 450
*** FLOP *** [As Kd 9h]
HeroMix bets 600
StudyOpp folds
HeroMix shows [Ah Ac]
HeroMix collected 1500 from pot
*** SUMMARY ***
Total pot 1500 | No rake
Seat 2: HeroMix (big blind) collected 1500";

        // PartyPoker cash hand -> routes to FallbackCash with `PartyPoker Hand #<id>:`
        let pp_cash = "\
***** Hand History For Game 223344556677 *****
$0.50/$1 USD NL Texas Hold'em - Tue Jan 16 14:10:06 EST 2024
Table Badwater (Real Money) -- Seat 1 is the button
Total number of players : 2/6
Seat 1: HeroMix ($100 USD)
Seat 2: PpOpp ($100 USD)
HeroMix posts small blind [$0.50 USD].
PpOpp posts big blind [$1 USD].
** Dealing down cards **
Dealt to HeroMix [ Ah, Kh ]
HeroMix raises [$2 USD] to [$2.50 USD]
PpOpp calls [$1.50 USD].
** Dealing Flop ** : [ Ad, 7c, 2s ]
PpOpp checks
HeroMix bets [$3 USD].
PpOpp folds
** Summary **
Main Pot: $5 | Rake $0
Board: [ Ad, 7c, 2s ]
HeroMix balance $102.50, bet $5.50, collected $5, net -$0.50 [ Ah, Kh ] [ a pair of aces -- Ah,Ad,Kh,7c,2s ]
PpOpp balance $97.50, bet $2.50, lost $2.50";

        let raws = vec![
            wmx_mtt.to_string(),
            wmx_cash.to_string(),
            gg_mtt.to_string(),
            ip_xml_mtt.to_string(),
            e888_mtt.to_string(),
            wpn_mtt.to_string(),
            cp2026_mtt.to_string(),
            ps_mtt.to_string(),
            gg_opp_mtt.to_string(),
            wmx_opp_mtt.to_string(),
            pp_cash.to_string(),
        ];
        let (canon, quar) = crate::importer::process_hand_chunk(raws, true, 1);
        assert!(quar.is_empty(), "quar={quar:?}");
        db.ingest_hands("mixed_rooms.txt", canon, quar).expect("ingest");

        let mut items = Vec::new();
        let mut by_uid = HashMap::new();
        for uid in 1..=11u64 {
            let stored = db.get_hand_by_uid(uid).unwrap().unwrap();
            let room = Room::from_u8(stored.hand.room_id);
            let pid = db.resolve_player_id(room, "HeroMix").unwrap().unwrap();
            let (bucket, room_id, tkey, ps_id, hh) =
                format_hand_for_vychitka_upload(&db, &stored, pid).expect("format upload");
            by_uid.insert(uid, (bucket, ps_id.clone(), hh.clone()));
            items.push((bucket, room_id, tkey, (uid, pid, ps_id), hh));
        }

        // Verify each room stays native / room-tagged rather than flattened into `PokerStars Hand #`
        assert_eq!(by_uid[&1].0, VychitkaUploadBucket::RawWinamax);
        assert!(by_uid[&1].2.starts_with("Winamax Poker - Tournament"));
        assert_eq!(by_uid[&1].1, "5313753531683963052-97-1797377727");

        assert_eq!(by_uid[&2].0, VychitkaUploadBucket::RawWinamax);
        assert!(by_uid[&2].2.starts_with("Winamax Poker - CashGame"));

        assert_eq!(by_uid[&3].0, VychitkaUploadBucket::RawGgPoker);
        assert!(by_uid[&3].2.starts_with("Poker Hand #TM482910234"));
        assert_eq!(by_uid[&3].1, "482910234");

        assert_eq!(by_uid[&4].0, VychitkaUploadBucket::RawIpokerXmlRoot);
        assert!(by_uid[&4].2.starts_with("<root>"));
        assert!(by_uid[&4].2.contains("<tournamentname>BHS|€25 Mystery Main</tournamentname>"));

        assert_eq!(by_uid[&5].0, VychitkaUploadBucket::Raw888);
        assert!(by_uid[&5].2.starts_with("***** 888poker Hand History for Game 6655443322"));

        assert_eq!(by_uid[&6].0, VychitkaUploadBucket::RawWpn);
        assert!(by_uid[&6].2.starts_with("Game Hand #2233445566"));

        assert_eq!(by_uid[&7].0, VychitkaUploadBucket::FallbackH2nMtt);
        assert!(
            by_uid[&7].2.starts_with("CoinPoker Hand #4455667788:"),
            "cp2026 fallback head mismatch:\n{}",
            by_uid[&7].2
        );

        assert_eq!(by_uid[&8].0, VychitkaUploadBucket::RawPokerStars);
        assert!(by_uid[&8].2.starts_with("PokerStars Hand #2599887766"));

        assert_eq!(by_uid[&9].0, VychitkaUploadBucket::FallbackH2nMtt);
        assert!(
            by_uid[&9].2.starts_with("GG Network Hand #482910999:"),
            "gg opp head mismatch:\n{}",
            by_uid[&9].2
        );
        assert!(by_uid[&9].2.contains("Dealt to HeroMix [Ac Ad]"));
        assert!(
            by_uid[&9].2.contains("Bounty Hunters $21"),
            "gg opp title mismatch:\n{}",
            by_uid[&9].2
        );

        assert_eq!(by_uid[&10].0, VychitkaUploadBucket::FallbackH2nMtt);
        assert_eq!(by_uid[&10].1, "5313753531683963099-12-1797377900");
        assert!(
            by_uid[&10].2.starts_with("Winamax Hand #5313753531683963099-12-1797377900:"),
            "wmx opp head mismatch:\n{}",
            by_uid[&10].2
        );
        assert!(by_uid[&10].2.contains("Dealt to HeroMix [Ah Ac]"));

        assert_eq!(by_uid[&11].0, VychitkaUploadBucket::FallbackCash);
        assert!(
            by_uid[&11].2.starts_with("PartyPoker Hand #223344556677:"),
            "pp cash head mismatch:\n{}",
            by_uid[&11].2
        );

        let chunks = build_vychitka_upload_chunks("MultiRoom", items).expect("build zip");
        assert_eq!(chunks.len(), 1);
        assert!(
            chunks[0].single_txt_bytes.is_empty(),
            "multi-bucket upload must NOT force plain txt upload"
        );
        if let Ok(zip_out) = std::env::var("PD_TEST_VYCHITKA_ZIP_OUT") {
            let zp = Path::new(&zip_out);
            if let Some(parent) = zp.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(zp, &chunks[0].zip_bytes).unwrap();
        }
        let mut zr = zip::ZipArchive::new(std::io::Cursor::new(&chunks[0].zip_bytes)).unwrap();
        let mut names: Vec<String> = (0..zr.len())
            .map(|i| zr.by_index(i).unwrap().name().unwrap().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "h2n5_part_1_888.txt",
                "h2n5_part_1_coinpoker_fallback_h2n.txt",
                "h2n5_part_1_ggpoker.txt",
                "h2n5_part_1_ggpoker_fallback_h2n.txt",
                "h2n5_part_1_ipoker_root.xml",
                "h2n5_part_1_partypoker_fallback_cash.txt",
                "h2n5_part_1_pokerstars.txt",
                "h2n5_part_1_winamax.txt",
                "h2n5_part_1_winamax_fallback_h2n.txt",
                "h2n5_part_1_wpn.txt",
            ]
        );
        if let Ok(dump_dir) = std::env::var("PD_TEST_VYCHITKA_DUMP_DIR") {
            let dump = Path::new(&dump_dir);
            let _ = std::fs::remove_dir_all(dump);
            std::fs::create_dir_all(dump).unwrap();
            for i in 0..zr.len() {
                let mut f = zr.by_index(i).unwrap();
                let mut buf = Vec::new();
                std::io::Read::read_to_end(&mut f, &mut buf).unwrap();
                std::fs::write(dump.join(&*f.name().unwrap()), buf).unwrap();
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5105_vychitka_all_17_room_prefixes_and_eur_bounty() {
        for id in 0..=Room::MAX_VALID_ID {
            let r = Room::from_u8(id);
            match r {
                Room::Unknown | Room::PokerStars => {
                    assert_eq!(vychitka_h2n_mtt_room_prefix(r), None);
                    assert_eq!(vychitka_cash_room_header_prefix(r), None);
                }
                _ => {
                    let mtt = vychitka_h2n_mtt_room_prefix(r)
                        .unwrap_or_else(|| panic!("missing MTT Vychitka prefix for {r:?}"));
                    let cash = vychitka_cash_room_header_prefix(r)
                        .unwrap_or_else(|| panic!("missing Cash Vychitka prefix for {r:?}"));
                    assert!(!mtt.is_empty());
                    assert!(cash.ends_with(' '), "Cash prefix for {r:?} must end with space: {cash:?}");
                }
            }
        }
        assert_eq!(vychitka_h2n_mtt_room_prefix(Room::PartyPoker), Some("PartyPoker"));
        assert_eq!(vychitka_cash_room_header_prefix(Room::PartyPoker), Some("PartyPoker "));
        assert_eq!(vychitka_h2n_mtt_room_prefix(Room::WptGlobal), Some("WPT Global"));
        assert_eq!(vychitka_cash_room_header_prefix(Room::WptGlobal), Some("WPT Global "));

        // Verify EUR PKO fallback text emits `€<amount> bounty` instead of hardcoded `$`
        let dir = std::env::temp_dir().join(format!(
            "pd_vychitka_eur_bounty_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("eur_bounty.pddb");
        let mut db = Database::open_or_create(&db_path).expect("open db");
        let eur_pko_raw = "\
Winamax Poker - Tournament \"APOLLO KO €50\" buyIn: 22.50€ + 22.50€ + 5€ level: 3 - HandId: #5313753531683963111-3-1797378000 - Holdem no limit (100/200) - 2026/12/15 18:30:00 UTC
Table: 'APOLLO KO €50(380319998)#03' 6-max (real money) Seat #1 is the button
Seat 1: HeroEur (10000, €22.50 bounty)
Seat 2: OppEur (10000, €22.50 bounty)
*** ANTE/BLINDS ***
HeroEur posts small blind 100
OppEur posts big blind 200
*** PRE-FLOP ***
Dealt to HeroEur [Ah Kd]
HeroEur raises 200 to 400
OppEur folds
*** SUMMARY ***
Total pot 600 | No rake
Seat 1: HeroEur (small blind) collected 600";
        let (canon, quar) = crate::importer::process_hand_chunk(vec![eur_pko_raw.into()], true, 1);
        assert!(quar.is_empty(), "quar={quar:?}");
        db.ingest_hands("eur_bounty.txt", canon, quar).expect("ingest");
        let mut stored = db.get_hand_by_uid(1).unwrap().unwrap();
        // Ensure explicit seat bounty units trigger the Seat bounty formatting branch
        if stored.players.iter().all(|p| p.bounty_units == 0) {
            let b_u = pd_model::parse_units("22.50").unwrap();
            for p in &mut stored.players {
                p.bounty_units = b_u;
            }
        }
        stored.hand.buyin_currency = pd_model::Currency::Eur as u8;
        let pid = db.resolve_player_id(Room::Winamax, "HeroEur").unwrap().unwrap();
        let (_id, _nick, ps_out) =
            format_hand_as_ps_tournament_utc(&db, &stored, pid).expect("format EUR bounty");
        assert!(
            ps_out.contains("€22.50 bounty"),
            "EUR PKO bounty must render € symbol instead of $:\n{ps_out}"
        );
        assert!(
            !ps_out.contains("$22.50 bounty"),
            "EUR PKO bounty must NOT render $:\n{ps_out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5124_cash_other_currency_export_preserves_symbol_and_iso() {
        let dir = std::env::temp_dir().join(format!(
            "pd_vychitka_uah_cash_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("uah_cash.pddb");
        let mut db = Database::open_or_create(&db_path).expect("open db");
        let uah_raw = "\
AutopilotPoker Hand #8800000000000002:  Hold'em No Limit (₴5.00/₴10.00 UAH) - 2026/12/26 19:01:24 ET
Table 'Autopilot-UAH-1000' 6-max Seat #1 is the button
Seat 1: HeroUah (₴1000.00 in chips)
Seat 2: OppUah (₴1000.00 in chips)
HeroUah: posts small blind ₴5.00
OppUah: posts big blind ₴10.00
*** HOLE CARDS ***
Dealt to HeroUah [As Kd]
HeroUah: folds
Uncalled bet (₴5.00) returned to OppUah
OppUah collected ₴10.00 from pot
*** SUMMARY ***
Total pot ₴10.00 | Rake ₴0.00";
        let (canon, quar) = crate::importer::process_hand_chunk(vec![uah_raw.into()], true, 1);
        assert!(quar.is_empty(), "quar={quar:?}");
        db.ingest_hands("uah_cash.txt", canon, quar).expect("ingest");
        let stored = db.get_hand_by_uid(1).unwrap().unwrap();
        let pid = db.resolve_player_id(Room::AutopilotPoker, "HeroUah").unwrap().unwrap();
        let (_id, _nick, ps_out) =
            format_hand_as_ps_tournament_utc(&db, &stored, pid).expect("format UAH cash");
        assert!(
            ps_out.contains("(₴5/₴10 UAH)"),
            "UAH cash export must preserve real currency and ISO:\n{ps_out}"
        );
        assert!(
            !ps_out.contains("($5/$10 USD)") && !ps_out.contains("($5.00/$10.00 USD)"),
            "UAH cash export must NOT downgrade to USD:\n{ps_out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5105_r15_p1_13_14_15_vychitka_edge_compat_and_collision_isolation() {
        let dir = std::env::temp_dir().join(format!(
            "pd_vychitka_r15_edge_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("r15_edge.pddb");
        let mut db = Database::open_or_create(&db_path).expect("open db");

        // R15-P1-13: CoinPoker Hold'em No Limit cash WITHOUT `-` before date + GG cash WITHOUT `-` before date
        let cp_nodash_cash = "\
CoinPoker Hand #991308001: Hold'em No Limit (₮0.50/₮1.00) 2026/11/10 10:25:00 GMT
Table 'NoDashCp' 6-max Seat #1 is the button
Seat 1: HeroEdge (₮100.00 in chips)
Seat 2: OppCp (₮100.00 in chips)
HeroEdge: posts small blind ₮0.50
OppCp: posts big blind ₮1.00
*** HOLE CARDS ***
Dealt to HeroEdge [As Ks]
HeroEdge: raises ₮1.50 to ₮2.50
OppCp: folds
Uncalled bet (₮1.50) returned to HeroEdge
HeroEdge collected ₮2.00 from pot
*** SUMMARY ***
Total pot ₮2.00 | Rake ₮0.00";

        let gg_nodash_cash = "\
Poker Hand #HD991308002: Hold'em No Limit ($0.50/$1.00) 2026/11/10 10:26:00
Table 'NoDashGg' 6-max Seat #1 is the button
Seat 1: HeroEdge ($100.00 in chips)
Seat 2: OppGg ($100.00 in chips)
HeroEdge: posts small blind $0.50
OppGg: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroEdge [Ah Kh]
HeroEdge: raises $1.50 to $2.50
OppGg: folds
Uncalled bet ($1.50) returned to HeroEdge
HeroEdge collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0.00";

        // R15-P1-14: iPoker XML with currency symbols (`€`), round-0 pocket cards, single-quoted attrs, or extra `<game>` attr
        let ip_eur_xml = "\
<?xml version=\"1.0\" encoding=\"utf-8\"?>
<session sessioncode=\"99151401\">
<general><gametype>Holdem NL €0.50/€1</gametype><tablename>EurXml</tablename><tablecurrency>EUR</tablecurrency><smallblind>€0.50</smallblind><bigblind>€1.00</bigblind><nickname>HeroEdge</nickname></general>
<game gamecode=\"99151401\">
<general><startdate>2026-11-10 10:27:00</startdate><players>
<player seat=\"1\" name=\"HeroEdge\" chips=\"€100.00\" dealer=\"1\" win=\"€2.00\" bet=\"€2.50\" />
<player seat=\"2\" name=\"OppIp1\" chips=\"€100.00\" dealer=\"0\" win=\"€0.00\" bet=\"€1.00\" />
</players></general>
<round no=\"0\">
<action no=\"1\" player=\"HeroEdge\" type=\"1\" sum=\"€0.50\" />
<action no=\"2\" player=\"OppIp1\" type=\"2\" sum=\"€1.00\" />
</round>
<round no=\"1\"><cards type=\"Pocket\" player=\"HeroEdge\">As Ks</cards>
<action no=\"3\" player=\"HeroEdge\" type=\"23\" sum=\"€2.50\" />
<action no=\"4\" player=\"OppIp1\" type=\"0\" sum=\"€0.00\" />
</round>
</game></session>";

        let ip_r0_xml = "\
<?xml version=\"1.0\" encoding=\"utf-8\"?>
<root><general><gametype>Holdem NL 0.50/1</gametype><tablename>R0Xml</tablename><tablecurrency>EUR</tablecurrency><smallblind>0.50</smallblind><bigblind>1.00</bigblind><nickname>HeroEdge</nickname></general>
<game gamecode=\"99151402\" gametype=\"Holdem NL\">
<general><startdate>2026-11-10 10:28:00</startdate><players>
<player seat=\"1\" name=\"HeroEdge\" chips=\"100.00\" dealer=\"1\" win=\"2.00\" bet=\"2.50\" />
<player seat=\"2\" name=\"OppIp2\" chips=\"100.00\" dealer=\"0\" win=\"0.00\" bet=\"1.00\" />
</players></general>
<round no=\"0\"><cards type=\"Pocket\" player=\"HeroEdge\">Qd Qc</cards>
<action no=\"1\" player=\"HeroEdge\" type=\"1\" sum=\"0.50\" />
<action no=\"2\" player=\"OppIp2\" type=\"2\" sum=\"1.00\" />
</round>
<round no=\"1\">
<action no=\"3\" player=\"HeroEdge\" type=\"23\" sum=\"2.50\" />
<action no=\"4\" player=\"OppIp2\" type=\"0\" sum=\"0.00\" />
</round>
</game></session>";

        // R15-P1-15: Identical hand IDs & identical tournament IDs across iPoker vs PartyPoker (Cash & MTT)
        let pp_mtt_col = "\
***** Hand History For Game 77766655 *****
100/200 Tourney Texas Holdem Game Table (NL) (Tournament #33445566) (Buyin $10 + $1) - Tue Jan 16 14:15:00 EST 2024
Table (33445566) Table #1 (Real Money) -- Seat 1 is the button
Total number of players : 2/6
Seat 1: HeroEdge (10000)
Seat 2: OppPpM (10000)
HeroEdge posts small blind (100)
OppPpM posts big blind (200)
** Dealing down cards **
Dealt to HeroEdge [ Jc, Jd ]
HeroEdge raises (300)
OppPpM folds
** Summary **
Main Pot: 500
HeroEdge balance 10300, collected 500 [ Jc, Jd ]
OppPpM balance 9800, lost 200";

        let ip_mtt_col = "\
IPoker Hand #77766655: Tournament #33445566, $10+$1 USD Hold'em No Limit - Level 1 (100/200) - 2024/01/16 14:16:00 UTC
Table '33445566 1' 6-max Seat #1 is the button
Seat 1: HeroEdge (10000 in chips)
Seat 2: OppIpM (10000 in chips)
HeroEdge: posts small blind 100
OppIpM: posts big blind 200
*** HOLE CARDS ***
Dealt to HeroEdge [Tc Ts]
HeroEdge: raises 200 to 400
OppIpM: folds
Uncalled bet (200) returned to HeroEdge
HeroEdge collected 400 from pot
*** SUMMARY ***
Total pot 400 | Rake 0";

        let chico_mtt_col = "\
Chico Hand #77766655: Tournament #33445566, $10+$1 USD Hold'em No Limit - Level 1 (100/200) - 2024/01/16 14:17:00 UTC
Table '33445566 1' 6-max Seat #1 is the button
Seat 1: HeroEdge (10000 in chips)
Seat 2: OppChcM (10000 in chips)
HeroEdge: posts small blind 100
OppChcM: posts big blind 200
*** HOLE CARDS ***
Dealt to HeroEdge [7c 7d]
HeroEdge: raises 200 to 400
OppChcM: folds
Uncalled bet (200) returned to HeroEdge
HeroEdge collected 400 from pot
*** SUMMARY ***
Total pot 400 | Rake 0";

        let pp_cash_col = "\
***** Hand History For Game 88877766 *****
$0.50/$1 USD NL Texas Hold'em - Tue Jan 16 14:20:00 EST 2024
Table CollisionCash (Real Money) -- Seat 1 is the button
Total number of players : 2/6
Seat 1: HeroEdge ($100 USD)
Seat 2: OppPpC ($100 USD)
HeroEdge posts small blind [$0.50 USD].
OppPpC posts big blind [$1 USD].
** Dealing down cards **
Dealt to HeroEdge [ 9s, 9d ]
HeroEdge raises [$2 USD] to [$2.50 USD]
OppPpC calls [$1.50 USD].
** Dealing Flop ** : [ As, 7d, 2c ]
OppPpC checks
HeroEdge bets [$3 USD].
OppPpC folds
** Summary **
Main Pot: $5 | Rake $0
Board: [ As, 7d, 2c ]
HeroEdge balance $102.50, collected $5, net -$0.50 [ 9s, 9d ]
OppPpC balance $97.50, lost $2.50";

        let ip_cash_col = "\
IPoker Hand #88877766: Hold'em No Limit ($0.50/$1.00 USD) - 2024/01/16 14:21:00 UTC
Table 'IpCashTbl' 6-max Seat #1 is the button
Seat 1: HeroEdge ($100 in chips)
Seat 2: OppIpC ($100 in chips)
HeroEdge: posts small blind $0.50
OppIpC: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroEdge [8s 8d]
HeroEdge: raises $1.50 to $2.50
OppIpC: folds
Uncalled bet ($1.50) returned to HeroEdge
HeroEdge collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0";

        // Normalize closing tag in ip_r0_xml (`</session>` -> `</root>`), keeping clean raw XML.
        let ip_r0_clean = ip_r0_xml.replace("</session>", "</root>");
        let raws = vec![
            cp_nodash_cash.to_string(),
            gg_nodash_cash.to_string(),
            ip_eur_xml.to_string(),
            ip_r0_clean,
            pp_mtt_col.to_string(),
            ip_mtt_col.to_string(),
            chico_mtt_col.to_string(),
            pp_cash_col.to_string(),
            ip_cash_col.to_string(),
        ];
        let (canon, quar) = crate::importer::process_hand_chunk(raws, true, 1);
        assert!(quar.is_empty(), "quar={quar:?}");
        db.ingest_hands("r15_edge.txt", canon, quar).expect("ingest");

        let mut items = Vec::new();
        for uid in 1..=9u64 {
            let stored = db.get_hand_by_uid(uid).unwrap().unwrap();
            let room = Room::from_u8(stored.hand.room_id);
            let pid = db.resolve_player_id(room, "HeroEdge").unwrap().unwrap();
            let (bucket, room_id, tkey, ps_id, hh) =
                format_hand_for_vychitka_upload(&db, &stored, pid).expect("format r15 edge");
            if uid <= 4 {
                assert_eq!(
                    bucket,
                    VychitkaUploadBucket::FallbackCash,
                    "incompatible uid={uid} ({room:?}) must fall back to FallbackCash"
                );
            }
            items.push((bucket, room_id, tkey, (uid, pid, ps_id), hh));
        }

        let chunks = build_vychitka_upload_chunks("R15Edge", items).expect("build zip");
        assert_eq!(chunks.len(), 1);
        let mut zr = zip::ZipArchive::new(std::io::Cursor::new(&chunks[0].zip_bytes)).unwrap();
        let mut names: Vec<String> = (0..zr.len())
            .map(|i| zr.by_index(i).unwrap().name().unwrap().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "h2n5_part_1_chico_h2n.txt",
                "h2n5_part_1_coinpoker_fallback_cash.txt",
                "h2n5_part_1_ggpoker_fallback_cash.txt",
                "h2n5_part_1_ipoker_fallback_cash.txt",
                "h2n5_part_1_ipoker_h2n.txt",
                "h2n5_part_1_partypoker_fallback_cash.txt",
                "h2n5_part_1_partypoker_fallback_h2n.txt",
            ]
        );
        if let Ok(dump_dir) = std::env::var("PD_TEST_VYCHITKA_R15_DUMP_DIR") {
            let dump = Path::new(&dump_dir);
            let _ = std::fs::remove_dir_all(dump);
            std::fs::create_dir_all(dump).unwrap();
            for i in 0..zr.len() {
                let mut f = zr.by_index(i).unwrap();
                let mut buf = Vec::new();
                std::io::Read::read_to_end(&mut f, &mut buf).unwrap();
                std::fs::write(dump.join(&*f.name().unwrap()), buf).unwrap();
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5105_r17_r16_p1_16_to_23_vychitka_compat_and_zip_isolation() {
        let dir = std::env::temp_dir().join(format!(
            "pd_vychitka_r17_edge_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("r17_edge.pddb");
        let mut db = Database::open_or_create(&db_path).expect("open db");

        let xml_base = "\
<root><general><gametype>Holdem NL</gametype><tablename>XmlZ</tablename><tablecurrency>EUR</tablecurrency><nickname>HeroMix</nickname><tablesize>6</tablesize></general>
<game gamecode=\"9911223344\"><general><startdate>2026-12-15 18:00:00</startdate><smallblind>100</smallblind><bigblind>200</bigblind><players>
<player seat=\"1\" name=\"HeroMix\" chips=\"10000\" dealer=\"1\" win=\"400\" bet=\"200\"/>
<player seat=\"2\" name=\"OppXml\" chips=\"10000\" dealer=\"0\" win=\"0\" bet=\"200\"/>
</players></general>
<round no=\"0\"><action no=\"1\" player=\"HeroMix\" type=\"1\" sum=\"100\"/><action no=\"2\" player=\"OppXml\" type=\"2\" sum=\"200\"/></round>
<round no=\"1\"><cards type=\"Pocket\" player=\"HeroMix\">SA HK</cards><cards type=\"Pocket\" player=\"OppXml\">CQ DK</cards><action no=\"3\" player=\"HeroMix\" type=\"3\" sum=\"100\"/><action no=\"4\" player=\"OppXml\" type=\"4\" sum=\"0\"/></round>
<round no=\"2\"><cards type=\"Flop\">C2 D7 H9</cards><action no=\"5\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"6\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
<round no=\"3\"><cards type=\"Turn\">CJ</cards><action no=\"7\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"8\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
<round no=\"4\"><cards type=\"River\">S4</cards><action no=\"9\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"10\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
</game></root>";
        let xml_ok = |raw: &str, hero: &str, cash: bool| -> bool {
            let (mut canon, _) = crate::importer::process_hand_chunk(vec![raw.to_string()], true, 1);
            let Some(ch) = canon.pop() else {
                return false;
            };
            let stored = StoredHand {
                hand: ch.hand_rec,
                players: ch.players.iter().map(|p| p.rec).collect(),
                events: ch.events,
                raw_text: raw.to_string(),
                segment_id: 0,
                local_idx: 0,
                room_hand_id_num: 0,
            };
            ipoker_xml_compatible_with_vychitka(&stored, raw, hero, cash)
        };
        assert!(xml_ok(xml_base, "HeroMix", true));
        // R16-P1-16: exact worker whitespace
        assert!(!xml_ok(
            &xml_base.replace("<game gamecode=", "<game  gamecode="),
            "HeroMix",
            true
        ));
        assert!(!xml_ok(
            &xml_base.replace("<round no=\"1\">", "<round  no=\"1\">"),
            "HeroMix",
            true
        ));
        assert!(!xml_ok(
            &xml_base.replace("<action no=\"3\"", "<action\tno=\"3\""),
            "HeroMix",
            true
        ));
        // R16-P1-17: no comma decimals/thousands
        assert!(!xml_ok(
            &xml_base.replace("chips=\"10000\"", "chips=\"10000,00\""),
            "HeroMix",
            true
        ));
        assert!(!xml_ok(
            &xml_base
                .replace("<bigblind>200</bigblind>", "<bigblind>200,00</bigblind>")
                .replace("sum=\"200\"", "sum=\"200,00\""),
            "HeroMix",
            true
        ));
        // R16-P1-18: suit-first card grammar (no Ah/2c/ST)
        assert!(!xml_ok(
            &xml_base.replace(">SA HK<", ">Ah Kd<"),
            "HeroMix",
            true
        ));
        assert!(!xml_ok(
            &xml_base.replace(">C2 D7 H9<", ">2c 7d Jh<"),
            "HeroMix",
            true
        ));
        assert!(!xml_ok(
            &xml_base.replace(">SA HK<", ">ST HK<"),
            "HeroMix",
            true
        ));
        assert!(xml_ok(
            &xml_base.replace(">SA HK<", ">S10 HA<"),
            "HeroMix",
            true
        ));
        // R16-P1-19: mandatory positive smallblind
        assert!(!xml_ok(
            &xml_base.replace("<smallblind>100</smallblind>", ""),
            "HeroMix",
            true
        ));
        // R16-P1-20: non-zero cash rake or rakeamount falls back
        assert!(!xml_ok(
            &xml_base.replace("<bigblind>200</bigblind>", "<bigblind>200</bigblind><rake>10</rake>"),
            "HeroMix",
            true
        ));
        assert!(!xml_ok(
            &xml_base.replace("bet=\"200\"/>", "bet=\"200\" rakeamount=\"10\"/>"),
            "HeroMix",
            true
        ));

        // End-to-end DB ingest + ZIP packaging for R16-P1-16..23:
        let ps_colon_tpl = "\
PokerStars Hand #__HID__: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 ET
Table '__TBL__' 2-max Seat #1 is the button
Seat 1: ColonNick ($100.00 in chips)
Seat 2: OppColon ($100.00 in chips)
ColonNick: posts small blind $0.50
OppColon: posts big blind $1.00
*** HOLE CARDS ***
Dealt to ColonNick [As Ah]
ColonNick: raises $1.50 to $2.50
OppColon: folds
Uncalled bet ($1.50) returned to ColonNick
ColonNick collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0.00";

        let ip_cash_xml_rake = "\
<?xml version=\"1.0\" encoding=\"utf-8\"?>
<root><general><gametype>Holdem NL</gametype><tablename>IpXmlRake</tablename><tablecurrency>EUR</tablecurrency><nickname>ColonNick</nickname><tablesize>6</tablesize></general>
<game gamecode=\"99162001\"><general><startdate>2026-12-15 18:01:00</startdate><smallblind>0.05</smallblind><bigblind>0.10</bigblind><rake>0.02</rake><players>
<player seat=\"1\" name=\"ColonNick\" chips=\"10\" dealer=\"1\" win=\"0.38\" bet=\"0.20\" rakeamount=\"0.02\"/>
<player seat=\"2\" name=\"OppR20\" chips=\"10\" dealer=\"0\" win=\"0\" bet=\"0.20\"/>
</players></general>
<round no=\"0\"><action no=\"1\" player=\"ColonNick\" type=\"1\" sum=\"0.05\"/><action no=\"2\" player=\"OppR20\" type=\"2\" sum=\"0.10\"/></round>
<round no=\"1\"><cards type=\"Pocket\" player=\"ColonNick\">SA SK</cards><action no=\"3\" player=\"ColonNick\" type=\"3\" sum=\"0.05\"/><action no=\"4\" player=\"OppR20\" type=\"4\" sum=\"0\"/></round>
<round no=\"2\"><cards type=\"Flop\">C2 D7 H9</cards><action no=\"5\" player=\"OppR20\" type=\"5\" sum=\"0.10\"/><action no=\"6\" player=\"ColonNick\" type=\"3\" sum=\"0.10\"/></round>
<round no=\"3\"><cards type=\"Turn\">CJ</cards><action no=\"7\" player=\"OppR20\" type=\"4\" sum=\"0\"/><action no=\"8\" player=\"ColonNick\" type=\"4\" sum=\"0\"/></round>
<round no=\"4\"><cards type=\"River\">S4</cards><action no=\"9\" player=\"OppR20\" type=\"4\" sum=\"0\"/><action no=\"10\" player=\"ColonNick\" type=\"4\" sum=\"0\"/></round>
</game></root>";

        let ip_xml_tab = xml_base
            .replace("HeroMix", "ColonNick")
            .replace("<action no=\"3\"", "<action\tno=\"3\"");
        let ps_bad_dot_id = ps_colon_tpl
            .replace("__HID__", "2599.162101")
            .replace("__TBL__", "PsBadDot");
        let ps_zoom_in_game = ps_colon_tpl
            .replace("__HID__", "2599162102")
            .replace(": Hold'em No Limit", ": Zoom Hold'em No Limit")
            .replace("__TBL__", "PsZoomGame");
        let cp_nlh_nospace = "\
CoinPoker Hand #2599162103: NLH (₮0.50/₮1.00)2026/05/01 12:00:00 GMT
Table 'CpNoSpace' 2-max Seat #1 is the button
Seat 1: ColonNick (₮100.00 in chips)
Seat 2: OppCpNs (₮100.00 in chips)
ColonNick: posts small blind ₮0.50
OppCpNs: posts big blind ₮1.00
*** HOLE CARDS ***
Dealt to ColonNick [As Ks]
ColonNick: raises ₮1.50 to ₮2.50
OppCpNs: folds
Uncalled bet (₮1.50) returned to ColonNick
ColonNick collected ₮2.00 from pot
*** SUMMARY ***
Total pot ₮2.00 | Rake ₮0.00";

        let wpn_converted = ps_colon_tpl
            .replace("__HID__", "2599162201")
            .replace("__TBL__", "WPN_ColonNick");
        let ip_converted = ps_colon_tpl
            .replace("__HID__", "2599162202")
            .replace("__TBL__", "IP_ColonNick");
        let wpt_converted = ps_colon_tpl
            .replace("__HID__", "2599162301")
            .replace("__TBL__", "WPT_ColonNick");
        let spma_converted = ps_colon_tpl
            .replace("__HID__", "2599162302")
            .replace("__TBL__", "SPMA_ColonNick");

        let raws = vec![
            ip_cash_xml_rake.to_string(),
            ip_xml_tab,
            ps_bad_dot_id,
            ps_zoom_in_game,
            cp_nlh_nospace.to_string(),
            wpn_converted,
            ip_converted,
            wpt_converted,
            spma_converted,
        ];
        let (canon, quar) = crate::importer::process_hand_chunk(raws, true, 1);
        assert!(quar.is_empty(), "R17 wychitka edge fixtures must ingest cleanly, quar={quar:?}");
        db.ingest_hands("r17_edge.txt", canon, quar).expect("ingest");

        let mut items = Vec::new();
        for uid in 1..=9u64 {
            let stored = db.get_hand_by_uid(uid).unwrap().unwrap();
            let room = Room::from_u8(stored.hand.room_id);
            let pid = db.resolve_player_id(room, "ColonNick").unwrap().unwrap();
            let (bucket, room_id, tkey, ps_id, hh) =
                format_hand_for_vychitka_upload(&db, &stored, pid).expect("format r17 edge");
            match uid {
                1..=5 => assert_eq!(bucket, VychitkaUploadBucket::FallbackCash, "uid={uid} must fall back"),
                6 => assert_eq!(bucket, VychitkaUploadBucket::RawPokerStars, "WPN_ PS cash stays RawPokerStars"),
                7 => assert_eq!(bucket, VychitkaUploadBucket::RawPokerStars, "IP_ PS cash stays RawPokerStars"),
                8 => {
                    assert_eq!(bucket, VychitkaUploadBucket::FallbackCash, "WPT_ PS cash must fall back to preserve WPT Global");
                    assert!(hh.starts_with("WPT Global Hand #"), "WPT_ fallback must use WPT Global prefix: {hh}");
                }
                9 => {
                    assert_eq!(bucket, VychitkaUploadBucket::FallbackCash, "SPMA_ PS cash must fall back to preserve Suprema");
                    assert!(hh.starts_with("Suprema Hand #"), "SPMA_ fallback must use Suprema prefix: {hh}");
                }
                _ => {}
            }
            items.push((bucket, room_id, tkey, (uid, pid, ps_id), hh));
        }

        let chunks = build_vychitka_upload_chunks("R17Edge", items).expect("build collision-free zip");
        assert_eq!(chunks.len(), 1);
        let mut zr = zip::ZipArchive::new(std::io::Cursor::new(&chunks[0].zip_bytes)).unwrap();
        let mut names: Vec<String> = (0..zr.len())
            .map(|i| zr.by_index(i).unwrap().name().unwrap().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "h2n5_part_1_coinpoker_fallback_cash.txt",
                "h2n5_part_1_ipoker_fallback_cash.txt",
                "h2n5_part_1_pokerstars_fallback_cash.txt",
                "h2n5_part_1_pokerstars_ipoker.txt",
                "h2n5_part_1_pokerstars_wpn.txt",
                "h2n5_part_1_suprema_fallback_cash.txt",
                "h2n5_part_1_wpt_fallback_cash.txt",
            ]
        );
        if let Ok(dump_dir) = std::env::var("PD_TEST_VYCHITKA_R17_DUMP_DIR") {
            let dump = Path::new(&dump_dir);
            let _ = std::fs::remove_dir_all(dump);
            std::fs::create_dir_all(dump).unwrap();
            for i in 0..zr.len() {
                let mut f = zr.by_index(i).unwrap();
                let mut buf = Vec::new();
                std::io::Read::read_to_end(&mut f, &mut buf).unwrap();
                std::fs::write(dump.join(&*f.name().unwrap()), buf).unwrap();
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5105_r18_r17_p1_19_to_33_vychitka_parity_and_id_isolation() {
        let dir = std::env::temp_dir().join(format!(
            "pd_vychitka_r18_edge_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("r18_edge.pddb");
        let mut db = Database::open_or_create(&db_path).expect("open db");

        let xml_base = "\
<root><general><gametype>Holdem NL</gametype><tablename>XmlR18</tablename><tablecurrency>EUR</tablecurrency><nickname>HeroMix</nickname><tablesize>6</tablesize></general>
<game gamecode=\"99180001\"><general><startdate>2026-12-15 18:00:00</startdate><smallblind>100</smallblind><bigblind>200</bigblind><players>
<player seat=\"1\" name=\"HeroMix\" chips=\"10000\" dealer=\"1\" win=\"400\" bet=\"200\"/>
<player seat=\"2\" name=\"OppXml\" chips=\"10000\" dealer=\"0\" win=\"0\" bet=\"200\"/>
</players></general>
<round no=\"0\"><action no=\"1\" player=\"HeroMix\" type=\"1\" sum=\"100\"/><action no=\"2\" player=\"OppXml\" type=\"2\" sum=\"200\"/></round>
<round no=\"1\"><cards type=\"Pocket\" player=\"HeroMix\">SA HK</cards><cards type=\"Pocket\" player=\"OppXml\">CQ DK</cards><action no=\"3\" player=\"HeroMix\" type=\"3\" sum=\"100\"/><action no=\"4\" player=\"OppXml\" type=\"4\" sum=\"0\"/></round>
<round no=\"2\"><cards type=\"Flop\">C2 D7 H9</cards><action no=\"5\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"6\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
<round no=\"3\"><cards type=\"Turn\">CJ</cards><action no=\"7\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"8\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
<round no=\"4\"><cards type=\"River\">S4</cards><action no=\"9\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"10\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
</game></root>";

        // Direct XML gate assertions covering R17-P1-20..28:
        let check_xml_compat = |raw: &str, cash: bool| -> bool {
            let (mut canon, _) = crate::importer::process_hand_chunk(vec![raw.to_string()], true, 1);
            let Some(ch) = canon.pop() else {
                return false;
            };
            let stored = StoredHand {
                hand: ch.hand_rec,
                players: ch.players.iter().map(|p| p.rec).collect(),
                events: ch.events,
                raw_text: raw.to_string(),
                segment_id: 0,
                local_idx: 0,
                room_hand_id_num: 0,
            };
            ipoker_xml_compatible_with_vychitka(&stored, raw, "HeroMix", cash)
        };
        assert!(check_xml_compat(xml_base, true));
        // R17-P1-20 uppercase tags
        assert!(!check_xml_compat(
            &xml_base.replace("<action no=\"3\"", "<ACTION no=\"3\""),
            true
        ));
        // R17-P1-21 attribute variants (`'...'`, whitespace around `=`, uppercase key, `data-win`)
        assert!(!check_xml_compat(&xml_base.replace("win=\"400\"", "win='400'"), true));
        assert!(!check_xml_compat(&xml_base.replace("win=\"400\"", "win = \"400\""), true));
        assert!(!check_xml_compat(&xml_base.replace("win=\"400\"", "WIN=\"400\""), true));
        assert!(!check_xml_compat(
            &xml_base.replace("win=\"400\"", "win=\"400\" data-win=\"999\""),
            true
        ));
        // R17-P1-22 untrimmed player names
        assert!(!check_xml_compat(
            &xml_base.replace("player=\"HeroMix\" type=\"3\"", "player=\" HeroMix \" type=\"3\""),
            true
        ));
        assert!(!check_xml_compat(
            &xml_base.replace("player=\"HeroMix\">SA HK", "player=\" HeroMix \">SA HK"),
            true
        ));
        // R17-P1-23 revealed pocket outside round 1
        assert!(!check_xml_compat(
            &xml_base
                .replace("<cards type=\"Pocket\" player=\"OppXml\">CQ DK</cards>", "")
                .replace("<round no=\"0\">", "<round no=\"0\"><cards type=\"Pocket\" player=\"OppXml\">CQ DK</cards>"),
            true
        ));
        // R17-P1-28 `<gametype>Holdem No Limit 100/200</gametype>`
        assert!(!check_xml_compat(
            &xml_base.replace("<gametype>Holdem NL</gametype>", "<gametype>Holdem No Limit 100/200</gametype>"),
            true
        ));

        // End-to-end DB ingest -> format_hand_for_vychitka_upload -> ZIP dump for R17-P1-19..33:
        let r19_xml_no_sb_cash = xml_base
            .replace("gamecode=\"99180001\"", "gamecode=\"99181901\"")
            .replace("<smallblind>100</smallblind>", "");
        let r19_xml_no_sb_mtt = "\
<root><general><tournamentcode>77889900</tournamentcode><tournamentname>R18Mtt</tournamentname><buyin>€10+€1</buyin><nickname>HeroMix</nickname><tablesize>6</tablesize><currency>EUR</currency></general>
<game gamecode=\"99181902\"><general><startdate>2026-12-15 18:02:00</startdate><bigblind>200</bigblind><players>
<player seat=\"1\" name=\"HeroMix\" chips=\"10000\" dealer=\"1\" win=\"400\" bet=\"200\"/>
<player seat=\"2\" name=\"OppXml\" chips=\"10000\" dealer=\"0\" win=\"0\" bet=\"200\"/>
</players></general>
<round no=\"0\"><action no=\"1\" player=\"HeroMix\" type=\"1\" sum=\"100\"/><action no=\"2\" player=\"OppXml\" type=\"2\" sum=\"200\"/></round>
<round no=\"1\"><cards type=\"Pocket\" player=\"HeroMix\">SA HK</cards><action no=\"3\" player=\"HeroMix\" type=\"3\" sum=\"100\"/><action no=\"4\" player=\"OppXml\" type=\"4\" sum=\"0\"/></round>
<round no=\"2\"><cards type=\"Flop\">C2 D7 H9</cards><action no=\"5\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"6\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
<round no=\"3\"><cards type=\"Turn\">CJ</cards><action no=\"7\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"8\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
<round no=\"4\"><cards type=\"River\">S4</cards><action no=\"9\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"10\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
</game></root>";
        let r23_xml_r0_opp = xml_base
            .replace("gamecode=\"99180001\"", "gamecode=\"99182301\"")
            .replace("<cards type=\"Pocket\" player=\"OppXml\">CQ DK</cards>", "")
            .replace("<round no=\"0\">", "<round no=\"0\"><cards type=\"Pocket\" player=\"OppXml\">CQ DK</cards>");
        let r24_xml_inferred_rake = "\
<session sessioncode=\"1\"><general><gametype>Holdem NL</gametype><tablename>IpInfRake</tablename><tablecurrency>EUR</tablecurrency><nickname>HeroMix</nickname><tablesize>6</tablesize></general>
<game gamecode=\"99182401\"><general><startdate>2026-12-15 18:03:00</startdate><smallblind>0.05</smallblind><bigblind>0.10</bigblind><players>
<player seat=\"1\" name=\"HeroMix\" chips=\"10\" dealer=\"1\" win=\"0.38\" bet=\"0.20\"/>
<player seat=\"2\" name=\"OppR24\" chips=\"10\" dealer=\"0\" win=\"0\" bet=\"0.20\"/>
</players></general>
<round no=\"0\"><action no=\"1\" player=\"HeroMix\" type=\"1\" sum=\"0.05\"/><action no=\"2\" player=\"OppR24\" type=\"2\" sum=\"0.10\"/></round>
<round no=\"1\"><cards type=\"Pocket\" player=\"HeroMix\">SA SK</cards><action no=\"3\" player=\"HeroMix\" type=\"3\" sum=\"0.05\"/><action no=\"4\" player=\"OppR24\" type=\"4\" sum=\"0\"/></round>
<round no=\"2\"><cards type=\"Flop\">C2 D7 H9</cards><action no=\"5\" player=\"OppR24\" type=\"5\" sum=\"0.10\"/><action no=\"6\" player=\"HeroMix\" type=\"3\" sum=\"0.10\"/></round>
<round no=\"3\"><cards type=\"Turn\">CJ</cards><action no=\"7\" player=\"OppR24\" type=\"4\" sum=\"0\"/><action no=\"8\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
<round no=\"4\"><cards type=\"River\">S4</cards><action no=\"9\" player=\"OppR24\" type=\"4\" sum=\"0\"/><action no=\"10\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
</game></session>";
        // R17-P1-25 gross win=600 when put=[400,200] & uncalled=200
        let r25_xml_gross_uncalled = "\
<root><general><gametype>Holdem NL</gametype><tablename>IpGross</tablename><tablecurrency>EUR</tablecurrency><nickname>HeroMix</nickname><tablesize>6</tablesize></general>
<game gamecode=\"99182501\"><general><startdate>2026-12-15 18:04:00</startdate><smallblind>100</smallblind><bigblind>200</bigblind><players>
<player seat=\"1\" name=\"HeroMix\" chips=\"10000\" dealer=\"1\" win=\"600\" bet=\"400\"/>
<player seat=\"2\" name=\"OppXml\" chips=\"10000\" dealer=\"0\" win=\"0\" bet=\"200\"/>
</players></general>
<round no=\"0\"><action no=\"1\" player=\"HeroMix\" type=\"1\" sum=\"100\"/><action no=\"2\" player=\"OppXml\" type=\"2\" sum=\"200\"/></round>
<round no=\"1\"><cards type=\"Pocket\" player=\"HeroMix\">SA HK</cards><action no=\"3\" player=\"HeroMix\" type=\"23\" sum=\"400\"/><action no=\"4\" player=\"OppXml\" type=\"0\" sum=\"0\"/></round>
</game></root>";
        // R17-P1-26 type=23 call-as-raise + type=7 sum=0
        let r26_xml_type23 = xml_base
            .replace("gamecode=\"99180001\"", "gamecode=\"99182601\"")
            .replace("<action no=\"3\" player=\"HeroMix\" type=\"3\" sum=\"100\"/>", "<action no=\"3\" player=\"HeroMix\" type=\"23\" sum=\"200\"/>");
        let r26_xml_type7 = "\
<root><general><gametype>Holdem NL</gametype><tablename>IpT7</tablename><tablecurrency>EUR</tablecurrency><nickname>HeroMix</nickname><tablesize>6</tablesize></general>
<game gamecode=\"99182602\"><general><startdate>2026-12-15 18:05:00</startdate><smallblind>100</smallblind><bigblind>200</bigblind><players>
<player seat=\"1\" name=\"HeroMix\" chips=\"200\" dealer=\"1\" win=\"400\" bet=\"200\"/>
<player seat=\"2\" name=\"OppXml\" chips=\"10000\" dealer=\"0\" win=\"0\" bet=\"200\"/>
</players></general>
<round no=\"0\"><action no=\"1\" player=\"HeroMix\" type=\"1\" sum=\"100\"/><action no=\"2\" player=\"OppXml\" type=\"2\" sum=\"200\"/></round>
<round no=\"1\"><cards type=\"Pocket\" player=\"HeroMix\">SA HK</cards><action no=\"3\" player=\"HeroMix\" type=\"7\" sum=\"0\"/></round>
<round no=\"2\"><cards type=\"Flop\">C2 D7 H9</cards></round>
<round no=\"3\"><cards type=\"Turn\">CJ</cards></round>
<round no=\"4\"><cards type=\"River\">S4</cards></round>
</game></root>";
        // R17-P1-27 3-decimal XML precision (`0.005/0.010`)
        let r27_xml_3dec = "\
<root><general><gametype>Holdem NL</gametype><tablename>Ip3Dec</tablename><tablecurrency>USD</tablecurrency><nickname>HeroMix</nickname><tablesize>6</tablesize></general>
<game gamecode=\"99182701\"><general><startdate>2026-12-15 18:06:00</startdate><smallblind>0.005</smallblind><bigblind>0.010</bigblind><players>
<player seat=\"1\" name=\"HeroMix\" chips=\"1\" dealer=\"1\" win=\"0.020\" bet=\"0.010\"/>
<player seat=\"2\" name=\"OppXml\" chips=\"1\" dealer=\"0\" win=\"0\" bet=\"0.010\"/>
</players></general>
<round no=\"0\"><action no=\"1\" player=\"HeroMix\" type=\"1\" sum=\"0.005\"/><action no=\"2\" player=\"OppXml\" type=\"2\" sum=\"0.010\"/></round>
<round no=\"1\"><cards type=\"Pocket\" player=\"HeroMix\">SA HK</cards><action no=\"3\" player=\"HeroMix\" type=\"3\" sum=\"0.005\"/><action no=\"4\" player=\"OppXml\" type=\"4\" sum=\"0\"/></round>
<round no=\"2\"><cards type=\"Flop\">C2 D7 H9</cards><action no=\"5\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"6\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
<round no=\"3\"><cards type=\"Turn\">CJ</cards><action no=\"7\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"8\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
<round no=\"4\"><cards type=\"River\">S4</cards><action no=\"9\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"10\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
</game></root>";
        let r28_xml_gametype = xml_base
            .replace("gamecode=\"99180001\"", "gamecode=\"99182801\"")
            .replace("<gametype>Holdem NL</gametype>", "<gametype>Holdem No Limit 100/200</gametype>");

        let ps_cash_base = "\
PokerStars Hand #__HID__: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 ET
Table '__TBL__' 2-max Seat #1 is the button
Seat 1: HeroMix ($100.00 in chips)
Seat 2: OppCash ($100.00 in chips)
HeroMix: posts small blind $0.50
OppCash: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroMix [As Ah]
HeroMix: raises $1.50 to $2.50
OppCash: folds
Uncalled bet ($1.50) returned to HeroMix
HeroMix collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0.00";
        let r29_ps_indent_table = ps_cash_base
            .replace("__HID__", "99182901")
            .replace("Table '__TBL__'", "  Table 'PsIndent'");
        let r30_ps_spaced_stack = ps_cash_base
            .replace("__HID__", "99183001")
            .replace("__TBL__", "PsSpacedStack")
            .replace("($100.00 in chips)", "($1 000 in chips)");
        let r31_ps_comma_body = "\
PokerStars Hand #99183101: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 ET
Table 'PsCommaBody' 2-max Seat #1 is the button
Seat 1: HeroMix ($100,00 in chips)
Seat 2: OppCash ($100,00 in chips)
HeroMix: posts small blind $0.50
OppCash: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroMix [As Ah]
HeroMix: raises $12,00 to $18,00
OppCash: folds
Uncalled bet ($17,00) returned to HeroMix
HeroMix collected $2,00 from pot
*** SUMMARY ***
Total pot $2,00 | Rake $0.00";
        let r32_ps_hero_10c = ps_cash_base
            .replace("__HID__", "99183201")
            .replace("__TBL__", "PsHero10c")
            .replace("[As Ah]", "[10c 7d]");
        let r32_gg_claw_seat = ps_cash_base
            .replace("PokerStars Hand #__HID__: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 ET", "Poker Hand #HD99183202: Hold'em No Limit ($0.50/$1.00) - 2026/05/01 12:00:00")
            .replace("__TBL__", "GgClawSeat")
            .replace("OppCash", "CLAW_Opp");
        let r32_cp_claw_seat = "\
CoinPoker Hand #99183203: NLH (₮0.50/₮1.00) 2026/05/01 12:00:00 GMT
Table 'CpClawSeat' 2-max Seat #1 is the button
Seat 1: HeroMix (₮100.00 in chips)
Seat 2: CLAW_Opp (₮100.00 in chips)
HeroMix: posts small blind ₮0.50
CLAW_Opp: posts big blind ₮1.00
*** HOLE CARDS ***
Dealt to HeroMix [As Ah]
HeroMix: raises ₮1.50 to ₮2.50
CLAW_Opp: folds
Uncalled bet (₮1.50) returned to HeroMix
HeroMix collected ₮2.00 from pot
*** SUMMARY ***
Total pot ₮2.00 | Rake ₮0.00";
        let r33_dot_id_a = ps_cash_base
            .replace("__HID__", "2599.162101")
            .replace("__TBL__", "DotA");
        let r33_dot_id_b = ps_cash_base
            .replace("__HID__", "2599.162102")
            .replace("__TBL__", "DotB")
            .replace("[As Ah]", "[Kd Kc]");

        let raws = vec![
            r19_xml_no_sb_cash,
            r19_xml_no_sb_mtt.to_string(),
            r23_xml_r0_opp,
            r24_xml_inferred_rake.to_string(),
            r25_xml_gross_uncalled.to_string(),
            r26_xml_type23,
            r26_xml_type7.to_string(),
            r27_xml_3dec.to_string(),
            r28_xml_gametype,
            r29_ps_indent_table,
            r30_ps_spaced_stack,
            r31_ps_comma_body.to_string(),
            r32_ps_hero_10c,
            r32_gg_claw_seat,
            r32_cp_claw_seat.to_string(),
            r33_dot_id_a,
            r33_dot_id_b,
        ];
        let (canon, quar) = crate::importer::process_hand_chunk(raws, true, 1);
        assert!(quar.is_empty(), "R18 wychitka edge fixtures must ingest cleanly, quar={quar:?}");
        db.ingest_hands("r18_edge.txt", canon, quar).expect("ingest");

        let mut items = Vec::new();
        let mut dot_ids = Vec::new();
        for uid in 1..=17u64 {
            let stored = db.get_hand_by_uid(uid).unwrap().unwrap();
            let room = Room::from_u8(stored.hand.room_id);
            let pid = db.resolve_player_id(room, "HeroMix").unwrap().unwrap();
            let (bucket, room_id, tkey, ps_id, hh) =
                format_hand_for_vychitka_upload(&db, &stored, pid).expect("format r18 edge");
            if uid == 2 {
                assert_eq!(bucket, VychitkaUploadBucket::FallbackH2nMtt, "MTT no-SB XML must use FallbackH2nMtt");
                assert!(hh.contains("Level I (100/200)"), "R17-P1-19 MTT fallback must reconstruct 100/200, got:\n{hh}");
            } else {
                assert_eq!(bucket, VychitkaUploadBucket::FallbackCash, "uid={uid} must route to FallbackCash cleanly:\n{hh}");
            }
            if uid == 14 || uid == 15 {
                assert!(!hh.contains("CLAW_Opp"), "R17-P1-32 CLAW_ must be neutralized to Claw_:\n{hh}");
                assert!(hh.contains("Claw_Opp"), "R17-P1-32 expected Claw_Opp in:\n{hh}");
            }
            if uid == 16 || uid == 17 {
                assert_ne!(ps_id, "2599", "R17-P1-33 dotted ID must not truncate to 2599");
                dot_ids.push(ps_id.clone());
            }
            items.push((bucket, room_id, tkey, (uid, pid, ps_id), hh));
        }
        assert_eq!(dot_ids.len(), 2);
        assert_ne!(dot_ids[0], dot_ids[1], "R17-P1-33 dotted IDs must remain distinct");

        let chunks = build_vychitka_upload_chunks("R18Edge", items).expect("build r18 zip");
        assert_eq!(chunks.len(), 1);
        if let Ok(dump_dir) = std::env::var("PD_TEST_VYCHITKA_R18_DUMP_DIR") {
            let dump = Path::new(&dump_dir);
            let _ = std::fs::remove_dir_all(dump);
            std::fs::create_dir_all(dump).unwrap();
            let mut zr = zip::ZipArchive::new(std::io::Cursor::new(&chunks[0].zip_bytes)).unwrap();
            for i in 0..zr.len() {
                let mut f = zr.by_index(i).unwrap();
                let mut buf = Vec::new();
                std::io::Read::read_to_end(&mut f, &mut buf).unwrap();
                std::fs::write(dump.join(&*f.name().unwrap()), buf).unwrap();
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5105_r19_real_vychitka_and_utf8_fixes() {
        // 1) UTF-8 `€` in `<gametype>` must not panic (`R18-P1-17`):
        // `"Holdem No Limit €100/€200"` has `limit` followed by `€100/€200`, so worker rejects (`true`);
        // `"€100 Holdem NL"` matches `holdem nl`, so worker accepts (`false`). Neither may slice mid-char.
        assert!(ipoker_xml_gametype_rejected_by_worker("Holdem No Limit €100/€200"));
        assert!(!ipoker_xml_gametype_rejected_by_worker("€100 Holdem NL"));

        // 2) Cash nickname containing `straddle` must NOT exclude hand (`R18-P2-02`).
        let backstraddle_raw = "\
PokerStars Hand #99190001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 ET
Table 'WordBoundary' 2-max Seat #1 is the button
Seat 1: HeroMix ($100.00 in chips)
Seat 2: BackstraddleX ($100.00 in chips)
HeroMix: posts small blind $0.50
BackstraddleX: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroMix [As Ah]
HeroMix: raises $99.50 to $100.00 and is all-in
BackstraddleX: calls $99.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
*** SHOW DOWN ***
HeroMix: shows [As Ah]
BackstraddleX: shows [Kd Kc]
HeroMix collected $200.00 from pot
*** SUMMARY ***
Total pot $200.00 | Rake $0.00";

        // 3) `CLAW_` collision disambiguation + preflop all-in board streets (`R18-P1-23`, `R18-P2-03`).
        let claw_collision_raw = "\
Poker Hand #HD99190002: Hold'em No Limit ($0.50/$1.00) - 2026/05/01 12:00:00
Table 'ClawCollision' 3-max Seat #1 is the button
Seat 1: HeroMix ($100.00 in chips)
Seat 2: CLAW_Opp ($100.00 in chips)
Seat 3: Claw_Opp ($100.00 in chips)
HeroMix: posts small blind $0.50
CLAW_Opp: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroMix [As Ah]
Claw_Opp: folds
HeroMix: raises $99.50 to $100.00 and is all-in
CLAW_Opp: calls $99.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
*** SHOW DOWN ***
HeroMix: shows [As Ah]
CLAW_Opp: shows [Ks Kh]
HeroMix collected $200.00 from pot
*** SUMMARY ***
Total pot $200.00 | Rake $0.00";

        // 4) iPoker XML `<tablecurrency>USD</tablecurrency>` without `<currency>` must fall back to `$` USD (`R18-P1-19`).
        let ipoker_tableusd_raw = "\
<root><general><gametype>Holdem NL</gametype><tablename>IpTableUsd</tablename><tablecurrency>USD</tablecurrency><nickname>HeroMix</nickname><tablesize>6</tablesize></general>
<game gamecode=\"99190003\"><general><startdate>2026-12-15 18:06:00</startdate><smallblind>0.50</smallblind><bigblind>1.00</bigblind><players>
<player seat=\"1\" name=\"HeroMix\" chips=\"100\" dealer=\"1\" win=\"2\" bet=\"1\"/>
<player seat=\"2\" name=\"OppXml\" chips=\"100\" dealer=\"0\" win=\"0\" bet=\"1\"/>
</players></general>
<round no=\"0\"><action no=\"1\" player=\"HeroMix\" type=\"1\" sum=\"0.50\"/><action no=\"2\" player=\"OppXml\" type=\"2\" sum=\"1.00\"/></round>
<round no=\"1\"><cards type=\"Pocket\" player=\"HeroMix\">SA HK</cards><action no=\"3\" player=\"HeroMix\" type=\"3\" sum=\"0.50\"/><action no=\"4\" player=\"OppXml\" type=\"4\" sum=\"0\"/></round>
<round no=\"2\"><cards type=\"Flop\">C2 D7 H9</cards><action no=\"5\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"6\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
<round no=\"3\"><cards type=\"Turn\">CJ</cards><action no=\"7\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"8\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
<round no=\"4\"><cards type=\"River\">S4</cards><action no=\"9\" player=\"OppXml\" type=\"4\" sum=\"0\"/><action no=\"10\" player=\"HeroMix\" type=\"4\" sum=\"0\"/></round>
</game></root>";

        let dir = std::env::temp_dir().join(format!(
            "pd_vychitka_r19_real_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir.join("r19.pddb")).expect("open db");
        let (canon, quar) = crate::importer::process_hand_chunk(
            vec![
                backstraddle_raw.to_string(),
                claw_collision_raw.to_string(),
                ipoker_tableusd_raw.to_string(),
            ],
            true,
            1,
        );
        assert!(quar.is_empty(), "R19 real fixtures must ingest cleanly: {quar:?}");
        db.ingest_hands("r19.txt", canon, quar).expect("ingest");

        let s1 = db.get_hand_by_uid(1).unwrap().unwrap();
        assert_eq!(classify_bulochka_stored(&s1), Some(BulochkaDiscipline::CashHu), "BackstraddleX must not trigger straddle exclusion");
        let pid1 = db.resolve_player_id(Room::PokerStars, "HeroMix").unwrap().unwrap();
        let (_, _, _, _, hh1) = format_hand_for_vychitka_upload(&db, &s1, pid1).unwrap();
        assert!(hh1.contains("*** FLOP *** [2c 7d 9h]"), "missing FLOP:\n{hh1}");

        let s2 = db.get_hand_by_uid(2).unwrap().unwrap();
        let pid2 = db.resolve_player_id(Room::GGPoker, "HeroMix").unwrap().unwrap();
        let (b2, _, _, _, hh2) = format_hand_for_vychitka_upload(&db, &s2, pid2).unwrap();
        assert_eq!(b2, VychitkaUploadBucket::FallbackCash);
        assert!(hh2.contains("Seat 2: Claw_Opp_s2 ("), "CLAW_Opp must disambiguate against Seat 3 Claw_Opp:\n{hh2}");
        assert!(hh2.contains("Seat 3: Claw_Opp ("), "Existing Claw_Opp seat preserved:\n{hh2}");
        assert!(hh2.contains("*** FLOP *** [2c 7d 9h]"), "Preflop all-in fallback must emit FLOP:\n{hh2}");
        assert!(hh2.contains("*** TURN *** [2c 7d 9h] [Jh]"), "Preflop all-in fallback must emit TURN:\n{hh2}");
        assert!(hh2.contains("*** RIVER *** [2c 7d 9h Jh] [4s]"), "Preflop all-in fallback must emit RIVER:\n{hh2}");

        let s3 = db.get_hand_by_uid(3).unwrap().unwrap();
        assert_eq!(s3.hand.currency, Currency::Usd as u8);
        let pid3 = db.resolve_player_id(Room::IPoker, "HeroMix").unwrap().unwrap();
        let (b3, _, _, _, hh3) = format_hand_for_vychitka_upload(&db, &s3, pid3).unwrap();
        assert_eq!(b3, VychitkaUploadBucket::FallbackCash, "iPoker <tablecurrency>USD without <currency> must fall back to USD cash:\n{hh3}");
        assert!(hh3.contains("($0.50/$1 USD)"), "Expected USD stakes in fallback:\n{hh3}");

        // 5) Colon nickname comma check in `raw_ps_cash_body_compatible_with_vychitka` (`R18-P1-22`).
        let colon_comma_raw = "\
PokerStars Hand #99190004: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 ET
Table 'ColonNick' 2-max Seat #1 is the button
Seat 1: HeroMix ($100.00 in chips)
Seat 2: P1: Bob ($100.00 in chips)
HeroMix: posts small blind $0.50
P1: Bob: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroMix [As Ah]
HeroMix: folds
Uncalled bet ($0.50) returned to P1: Bob
P1: Bob: raises $12,00 to $18,00
P1: Bob collected $1.50 from pot
*** SUMMARY ***
Total pot $1.50 | Rake $0.00";
        assert!(!raw_ps_cash_body_compatible_with_vychitka(colon_comma_raw, Room::PokerStars, "HeroMix"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5109_cosmobulka_gpt63_default_and_account_cache_ttl() {
        let models = default_ask_models();
        let astra = models
            .iter()
            .find(|m| m.id == "astra")
            .expect("astra model must exist in default_ask_models");
        assert_eq!(astra.label, "GPT-6.3 Astra");
        assert_eq!(astra.label_ru.as_deref(), Some("Космобулка"));
        assert_eq!(astra.label_en.as_deref(), Some("GPT-6.3 Astra"));
        assert!(models.iter().all(|m| !m.label.contains("GPT-6.2 Astra")));

        let dir = std::env::temp_dir().join(format!(
            "pd_v5109_ttl_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = crate::state::AppState::new_with_config_path(
            crate::state::ServerConfig {
                host: "127.0.0.1".into(),
                port: 0,
                initial_db: None,
                ui_dist_dir: None,
                ..Default::default()
            },
            dir.join("config.sqlite"),
        )
        .unwrap();

        *state.bulochka_account_cache.lock().unwrap() = Some(BulochkaAccountDto {
            hands_left: Some(777),
            hands_held: 0,
            eval_left: None,
            credits_balance: Some(42),
            credits_held: 0,
            coach_mode: false,
            plan: None,
            trial: None,
            ask_models: default_ask_models(),
            limits: BulochkaLimitsDto::default(),
            supports_me_endpoint: true,
        });

        // Pre-seeded cache without timestamp (cached_at == None) must stay warm for offline tests.
        let cached = get_cached_or_fetch_account(&state, "http://127.0.0.1:9", None).await;
        assert_eq!(cached.as_ref().and_then(|a| a.hands_left), Some(777));

        // Cache timestamp older than 900s must expire cleanly and attempt refresh (returning None without api_key).
        *state.bulochka_account_cached_at.lock().unwrap() =
            Some(std::time::Instant::now() - Duration::from_secs(901));
        let expired = get_cached_or_fetch_account(&state, "http://127.0.0.1:9", None).await;
        assert!(expired.is_none(), "stale (>900s) cache entry must expire");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
