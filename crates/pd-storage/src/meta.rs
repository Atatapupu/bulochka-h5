use crate::error::{now_unix_secs, Result, StorageError};
use pd_model::{QuarantineReason, Room};
use rusqlite::types::Type;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

#[inline]
fn checked_sqlite_room_id(col: usize, raw: i64) -> rusqlite::Result<u8> {
    if raw < 0 || raw > u8::MAX as i64 {
        return Err(rusqlite::Error::FromSqlConversionFailure(
            col,
            Type::Integer,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("room_id {raw} out of u8 range"),
            )),
        ));
    }
    Ok(raw as u8)
}

#[inline]
fn checked_sqlite_player_id(col: usize, raw: i64) -> rusqlite::Result<u64> {
    if raw <= 0 {
        return Err(rusqlite::Error::FromSqlConversionFailure(
            col,
            Type::Integer,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("player_id {raw} must be positive"),
            )),
        ));
    }
    Ok(raw as u64)
}

pub const SETTING_SUMMARY_MANIFEST_GEN: &str = "summary_manifest_generation";
pub const SETTING_EV_OVERLAY_COMMITTED: &str = "ev_overlay_committed_for_gen";
pub(crate) const SETTING_SUMMARY_DIRTY: &str = "player_summary_dirty";
pub(crate) const SETTING_UPLOAD_COMMIT_SEQ: &str = "last_applied_upload_commit_seq";

/// Extended per-hand fee/splash/cashout/declared-net split persisted only when needed beyond compact `HandRec`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct HandAccountingExt {
    pub splash_fee_units: pd_model::Units,
    pub splash_dropped_units: pd_model::Units,
    pub jackpot_units: pd_model::Units,
    pub cashout_fee_units: pd_model::Units,
    pub declared_net_layers: Vec<pd_model::Units>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlayerInfo {
    pub player_id: u64,
    pub room_id: u8,
    pub name: String,
}

/// Incremental per-player summary aggregates stored in `meta.sqlite::player_summary`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PlayerSummaryRecord {
    pub player_id: u64,
    pub hands: u64,
    pub vpip_opps: u64,
    pub vpip_count: u64,
    pub pfr_count: u64,
    pub three_bet_opps: u64,
    pub three_bet_count: u64,
    pub saw_flop_count: u64,
    pub wtsd_count: u64,
    pub wwsf_count: u64,
    pub won_sd_count: u64,
    pub net_bb_sum: f64,
    pub ev_bb_sum: f64,
}

impl PlayerSummaryRecord {
    pub fn vpip_pct(&self) -> Option<f64> {
        if self.vpip_opps == 0 {
            None
        } else {
            Some((self.vpip_count as f64) * 100.0 / (self.vpip_opps as f64))
        }
    }

    pub fn pfr_pct(&self) -> Option<f64> {
        if self.vpip_opps == 0 {
            None
        } else {
            Some((self.pfr_count as f64) * 100.0 / (self.vpip_opps as f64))
        }
    }

    pub fn three_bet_pct(&self) -> Option<f64> {
        if self.three_bet_opps == 0 {
            None
        } else {
            Some((self.three_bet_count as f64) * 100.0 / (self.three_bet_opps as f64))
        }
    }

    pub fn wtsd_pct(&self) -> Option<f64> {
        if self.saw_flop_count == 0 {
            None
        } else {
            Some((self.wtsd_count as f64) * 100.0 / (self.saw_flop_count as f64))
        }
    }

    pub fn wwsf_pct(&self) -> Option<f64> {
        if self.saw_flop_count == 0 {
            None
        } else {
            Some((self.wwsf_count as f64) * 100.0 / (self.saw_flop_count as f64))
        }
    }

    pub fn won_sd_pct(&self) -> Option<f64> {
        if self.wtsd_count == 0 {
            None
        } else {
            Some((self.won_sd_count as f64) * 100.0 / (self.wtsd_count as f64))
        }
    }

    pub fn bb_per_100(&self) -> Option<f64> {
        if self.hands == 0 {
            None
        } else {
            Some((self.net_bb_sum / (self.hands as f64)) * 100.0)
        }
    }

    pub fn ev_bb_per_100(&self) -> Option<f64> {
        if self.hands == 0 {
            None
        } else {
            Some((self.ev_bb_sum / (self.hands as f64)) * 100.0)
        }
    }
}

/// Joined row (`player_summary` + `players`) returned for fast sorted player lists.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlayerSummaryRow {
    pub player_id: u64,
    pub room_id: u8,
    pub name: String,
    pub summary: PlayerSummaryRecord,
}

/// Signed delta applied incrementally to `player_summary` on chunk ingest (`+`) or upload rollback (`-`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlayerSummaryDelta {
    pub hands: i64,
    pub vpip_opps: i64,
    pub vpip_count: i64,
    pub pfr_count: i64,
    pub three_bet_opps: i64,
    pub three_bet_count: i64,
    pub saw_flop_count: i64,
    pub wtsd_count: i64,
    pub wwsf_count: i64,
    pub won_sd_count: i64,
    pub net_bb_sum: f64,
    pub ev_bb_sum: f64,
}

impl PlayerSummaryDelta {
    pub(crate) fn merge(&mut self, other: Self) {
        self.hands += other.hands;
        self.vpip_opps += other.vpip_opps;
        self.vpip_count += other.vpip_count;
        self.pfr_count += other.pfr_count;
        self.three_bet_opps += other.three_bet_opps;
        self.three_bet_count += other.three_bet_count;
        self.saw_flop_count += other.saw_flop_count;
        self.wtsd_count += other.wtsd_count;
        self.wwsf_count += other.wwsf_count;
        self.won_sd_count += other.won_sd_count;
        self.net_bb_sum += other.net_bb_sum;
        self.ev_bb_sum += other.ev_bb_sum;
    }
}

/// Filter & pagination parameters for querying `player_summary`.
#[derive(Clone, Debug)]
pub struct PlayerSummaryQuery<'a> {
    pub room_id: Option<u8>,
    pub name_contains: Option<&'a str>,
    pub min_hands: Option<u64>,
    /// Supported values: `"hands"` (default), `"net_bb"`, `"ev_bb"`, `"name"`, `"vpip"`, `"pfr"`.
    pub sort_by: &'a str,
    pub limit: usize,
    pub offset: usize,
}

impl Default for PlayerSummaryQuery<'_> {
    fn default() -> Self {
        Self {
            room_id: None,
            name_contains: None,
            min_hands: None,
            sort_by: "hands",
            limit: 50,
            offset: 0,
        }
    }
}

/// Paginated response from [`MetaStore::query_player_summaries`] / [`crate::Database::query_player_summaries`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlayerSummaryPage {
    pub total: u64,
    pub rows: Vec<PlayerSummaryRow>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UploadRecord {
    pub upload_id: u32,
    pub created_at: i64,
    pub source_path: String,
    pub rooms_json: String,
    pub hands_parsed: u64,
    pub hands_inserted: u64,
    pub hands_deduped: u64,
    pub cards_merged: u64,
    pub hands_quarantined: u64,
    pub tombstoned: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AliasRecord {
    pub alias_id: i64,
    pub name: String,
    pub members_json: String,
    #[serde(default)]
    pub folder: String,
    pub created_at: i64,
}

/// Canonical room string parser shared across storage, stats, server DTOs, and FFI.
pub fn parse_room_str(s: &str) -> Option<Room> {
    match s.trim().to_ascii_lowercase().as_str() {
        "888" | "888poker" | "pacific" | "poker888" => Some(Room::Poker888),
        "coinpoker" | "coin" => Some(Room::CoinPoker),
        "pokerstars" | "ps" | "stars" => Some(Room::PokerStars),
        "ggpoker" | "gg" | "ggnet" => Some(Room::GGPoker),
        "wpn" | "winningpokernetwork" | "acr" => Some(Room::Wpn),
        "winamax" | "wmx" => Some(Room::Winamax),
        "ipoker" => Some(Room::IPoker),
        "wpt" | "wptglobal" | "wpt_global" => Some(Room::WptGlobal),
        "chico" | "chiconetwork" | "betonline" | "tigergaming" | "sportsbetting" => {
            Some(Room::Chico)
        }
        "clubgg" => Some(Room::ClubGG),
        "suprema" | "supremapoker" => Some(Room::Suprema),
        "clawpoker" | "claw" => Some(Room::ClawPoker),
        "party" | "partypoker" | "partypoker.com" | "bwin" => Some(Room::PartyPoker),
        "pppoker" | "ppp" => Some(Room::PPPoker),
        "pokerdom" | "pdom" => Some(Room::Pokerdom),
        "xpoker" | "x-poker" | "xpk" => Some(Room::XPoker),
        "vbet" => Some(Room::VBet),
        "autopilotpoker" | "autopilot" => Some(Room::AutopilotPoker),
        "unknown" => Some(Room::Unknown),
        _ => None,
    }
}

/// Strictly parse and validate persisted alias `members_json` arrays, failing closed on corruption.
pub fn parse_alias_members_array(
    alias_name: &str,
    members_json: &str,
) -> Result<Vec<serde_json::Value>> {
    let val: serde_json::Value = serde_json::from_str(members_json).map_err(|e| {
        StorageError::Corrupt {
            path: std::path::PathBuf::from("aliases"),
            detail: format!("alias '{alias_name}' has invalid members_json: {e}"),
        }
    })?;
    let arr = val.as_array().ok_or_else(|| StorageError::Corrupt {
        path: std::path::PathBuf::from("aliases"),
        detail: format!("alias '{alias_name}' members_json must be a JSON array"),
    })?;
    for (idx, item) in arr.iter().enumerate() {
        if item.is_u64() {
            continue;
        }
        let Some(obj) = item.as_object() else {
            return Err(StorageError::Corrupt {
                path: std::path::PathBuf::from("aliases"),
                detail: format!(
                    "alias '{alias_name}' member #{idx} must be an unsigned integer ID or member object"
                ),
            });
        };
        if let Some(v) = obj.get("player_id").filter(|v| !v.is_null()) {
            if v.as_u64().is_none() {
                return Err(StorageError::Corrupt {
                    path: std::path::PathBuf::from("aliases"),
                    detail: format!(
                        "alias '{alias_name}' member #{idx} field 'player_id' must be an unsigned integer"
                    ),
                });
            }
        }
        if let Some(v) = obj.get("room_id").filter(|v| !v.is_null()) {
            if v.as_u64().is_none_or(|n| n > u8::MAX as u64) {
                return Err(StorageError::Corrupt {
                    path: std::path::PathBuf::from("aliases"),
                    detail: format!(
                        "alias '{alias_name}' member #{idx} field 'room_id' must be a 0..=255 integer"
                    ),
                });
            }
        }
        for str_field in ["room", "name", "player_name"] {
            if let Some(v) = obj.get(str_field).filter(|v| !v.is_null()) {
                if v.as_str().is_none() {
                    return Err(StorageError::Corrupt {
                        path: std::path::PathBuf::from("aliases"),
                        detail: format!(
                            "alias '{alias_name}' member #{idx} field '{str_field}' must be a string"
                        ),
                    });
                }
            }
        }
        for ts_field in ["min_timestamp_utc", "max_timestamp_utc", "from_ts", "to_ts"] {
            if let Some(v) = obj.get(ts_field).filter(|v| !v.is_null()) {
                if v.as_i64().is_none() {
                    return Err(StorageError::Corrupt {
                        path: std::path::PathBuf::from("aliases"),
                        detail: format!(
                            "alias '{alias_name}' member #{idx} field '{ts_field}' must be an integer timestamp"
                        ),
                    });
                }
            }
        }
        let has_pid = obj.get("player_id").and_then(|v| v.as_u64()).is_some();
        let has_name = resolve_alias_member_name(obj).is_some();
        if !has_pid && !has_name {
            return Err(StorageError::Corrupt {
                path: std::path::PathBuf::from("aliases"),
                detail: format!(
                    "alias '{alias_name}' member #{idx} must specify 'player_id' or a non-empty 'name'/'player_name'"
                ),
            });
        }
    }
    Ok(arr.clone())
}

/// Resolve an alias member object's non-empty trimmed player name, preferring `player_name` over `name`.
pub fn resolve_alias_member_name(obj: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    obj.get("player_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
}

/// Resolve an alias member object's non-`Unknown` room from numeric `room_id` or fallback `room` string.
pub fn resolve_alias_member_room(obj: &serde_json::Map<String, serde_json::Value>) -> Option<Room> {
    if let Some(rid) = obj.get("room_id").and_then(|v| v.as_u64()) {
        if let Ok(rid_u8) = u8::try_from(rid) {
            let room = Room::from_u8(rid_u8);
            if room != Room::Unknown {
                return Some(room);
            }
        }
    }
    if let Some(rs) = obj.get("room").and_then(|v| v.as_str()) {
        if let Some(room) = parse_room_str(rs) {
            if room != Room::Unknown {
                return Some(room);
            }
        }
    }
    None
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CohortRecord {
    pub cohort_id: i64,
    pub name: String,
    pub mode: String,
    pub rule_json: String,
    pub membership_hash: String,
    pub members_json: String,
    #[serde(default)]
    pub folder: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CohortSummaryRecord {
    pub cohort_id: i64,
    pub name: String,
    pub mode: String,
    pub rule_json: String,
    pub membership_hash: String,
    pub member_count: usize,
    #[serde(default)]
    pub folder: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlayerMarkRecord {
    pub room_id: u8,
    pub player_name: String,
    pub mark: String,
    pub note: String,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HandBookmarkFolderRecord {
    pub folder_id: i64,
    pub name: String,
    pub color: String,
    pub sort_order: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HandBookmarkRecord {
    pub hand_uid: u64,
    pub target_player_id: Option<u64>,
    pub note: String,
    #[serde(default)]
    pub folder_id: Option<i64>,
    #[serde(default)]
    pub dedup_key: u64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TournamentSummaryRecord {
    pub room_id: u8,
    pub tournament_hash: u64,
    pub tournament_id: String,
    pub title: String,
    pub format_code: Option<u8>,
    pub buyin_cents: Option<u32>,
    pub rake_cents: Option<u32>,
    pub buyin_currency: u8,
    pub players_count: Option<u32>,
    pub total_prize_pool_cents: Option<u64>,
    pub multiplier_x100: Option<u32>,
    pub hero_name: String,
    pub hero_place: Option<u32>,
    pub hero_prize_cents: Option<u64>,
    pub started_at_ts: Option<i64>,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PopupRecord {
    pub popup_id: i64,
    pub name: String,
    pub source: String,
    pub layout_json: String,
    pub theme_json: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResearchRunRecord {
    pub run_id: i64,
    pub title: String,
    pub kind: String,
    pub script_path: String,
    pub script_hash: String,
    pub params_json: String,
    pub payload_json: String,
    #[serde(default)]
    pub folder: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QuarantineRecord {
    pub id: i64,
    pub upload_id: u32,
    pub source_path: String,
    pub room_hint: String,
    pub reason: String,
    pub raw_snippet: String,
    pub created_at: i64,
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS players (
    player_id INTEGER PRIMARY KEY AUTOINCREMENT,
    room_id   INTEGER NOT NULL,
    name      TEXT NOT NULL,
    UNIQUE(room_id, name)
);
CREATE INDEX IF NOT EXISTS idx_players_name ON players(name);
CREATE INDEX IF NOT EXISTS idx_players_name_nocase ON players(name COLLATE NOCASE);

CREATE TABLE IF NOT EXISTS uploads (
    upload_id         INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at        INTEGER NOT NULL,
    source_path       TEXT NOT NULL,
    rooms_json        TEXT NOT NULL,
    hands_parsed      INTEGER NOT NULL,
    hands_inserted    INTEGER NOT NULL,
    hands_deduped     INTEGER NOT NULL,
    cards_merged      INTEGER NOT NULL,
    hands_quarantined INTEGER NOT NULL,
    tombstoned        INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS aliases (
    alias_id     INTEGER PRIMARY KEY AUTOINCREMENT,
    name         TEXT NOT NULL UNIQUE,
    members_json TEXT NOT NULL,
    created_at   INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS cohorts (
    cohort_id       INTEGER PRIMARY KEY AUTOINCREMENT,
    name            TEXT NOT NULL UNIQUE,
    mode            TEXT NOT NULL,
    rule_json       TEXT NOT NULL,
    membership_hash TEXT NOT NULL,
    members_json    TEXT NOT NULL,
    member_count    INTEGER NOT NULL DEFAULT -1,
    folder          TEXT NOT NULL DEFAULT '',
    created_at      INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS player_marks (
    room_id     INTEGER NOT NULL,
    player_name TEXT NOT NULL,
    mark        TEXT NOT NULL,
    note        TEXT NOT NULL DEFAULT '',
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (room_id, player_name)
);

CREATE TABLE IF NOT EXISTS hand_bookmark_folders (
    folder_id  INTEGER PRIMARY KEY AUTOINCREMENT,
    name       TEXT NOT NULL UNIQUE COLLATE NOCASE,
    color      TEXT NOT NULL DEFAULT '',
    sort_order INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS hand_bookmarks (
    hand_uid         INTEGER PRIMARY KEY,
    target_player_id INTEGER,
    note             TEXT NOT NULL DEFAULT '',
    folder_id        INTEGER,
    dedup_key        INTEGER NOT NULL DEFAULT 0,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_hand_bookmarks_created ON hand_bookmarks(created_at DESC);

CREATE TABLE IF NOT EXISTS tournament_summaries (
    room_id                INTEGER NOT NULL,
    tournament_hash        INTEGER NOT NULL,
    tournament_id          TEXT NOT NULL DEFAULT '',
    title                  TEXT NOT NULL DEFAULT '',
    format_code            INTEGER,
    buyin_cents            INTEGER,
    rake_cents             INTEGER,
    buyin_currency         INTEGER NOT NULL DEFAULT 0,
    players_count          INTEGER,
    total_prize_pool_cents INTEGER,
    multiplier_x100        INTEGER,
    hero_name              TEXT NOT NULL DEFAULT '',
    hero_place             INTEGER,
    hero_prize_cents       INTEGER,
    started_at_ts          INTEGER,
    updated_at             INTEGER NOT NULL,
    PRIMARY KEY (room_id, tournament_hash)
);

CREATE TABLE IF NOT EXISTS popups (
    popup_id    INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL UNIQUE,
    source      TEXT NOT NULL,
    layout_json TEXT NOT NULL,
    theme_json  TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS research_runs (
    run_id       INTEGER PRIMARY KEY AUTOINCREMENT,
    title        TEXT NOT NULL,
    kind         TEXT NOT NULL,
    script_path  TEXT NOT NULL,
    script_hash  TEXT NOT NULL,
    params_json  TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    folder       TEXT NOT NULL DEFAULT '',
    created_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_research_runs_created ON research_runs(created_at DESC);

CREATE TABLE IF NOT EXISTS db_settings (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS quarantine_log (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    upload_id   INTEGER NOT NULL REFERENCES uploads(upload_id),
    source_path TEXT NOT NULL,
    room_hint   TEXT NOT NULL,
    reason      TEXT NOT NULL,
    raw_snippet TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    fingerprint INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_quarantine_upload ON quarantine_log(upload_id);

CREATE TABLE IF NOT EXISTS player_summary (
    player_id       INTEGER PRIMARY KEY REFERENCES players(player_id),
    hands           INTEGER NOT NULL DEFAULT 0,
    vpip_opps       INTEGER NOT NULL DEFAULT 0,
    vpip_count      INTEGER NOT NULL DEFAULT 0,
    pfr_count       INTEGER NOT NULL DEFAULT 0,
    three_bet_opps  INTEGER NOT NULL DEFAULT 0,
    three_bet_count INTEGER NOT NULL DEFAULT 0,
    saw_flop_count  INTEGER NOT NULL DEFAULT 0,
    wtsd_count      INTEGER NOT NULL DEFAULT 0,
    wwsf_count      INTEGER NOT NULL DEFAULT 0,
    won_sd_count    INTEGER NOT NULL DEFAULT 0,
    net_bb_sum      REAL NOT NULL DEFAULT 0.0,
    ev_bb_sum       REAL NOT NULL DEFAULT 0.0
);
CREATE INDEX IF NOT EXISTS idx_player_summary_hands ON player_summary(hands DESC, player_id ASC);
CREATE INDEX IF NOT EXISTS idx_player_summary_net_bb ON player_summary(net_bb_sum DESC, hands DESC);
CREATE INDEX IF NOT EXISTS idx_player_summary_ev_bb ON player_summary(ev_bb_sum DESC, hands DESC);

CREATE TABLE IF NOT EXISTS bulochka_uploads (
    remote_upload_id TEXT PRIMARY KEY,
    name             TEXT NOT NULL,
    subject_label    TEXT NOT NULL DEFAULT '',
    hero_player_id   INTEGER NOT NULL DEFAULT 0,
    hero_nick        TEXT NOT NULL DEFAULT '',
    status           TEXT NOT NULL,
    hands_sent       INTEGER NOT NULL DEFAULT 0,
    hands_parsed     INTEGER NOT NULL DEFAULT 0,
    mistakes_count   INTEGER NOT NULL DEFAULT 0,
    charged_hands    INTEGER NOT NULL DEFAULT 0,
    error_text       TEXT NOT NULL DEFAULT '',
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_bulochka_uploads_created ON bulochka_uploads(created_at DESC);

CREATE TABLE IF NOT EXISTS bulochka_sent_hands (
    hand_uid         INTEGER NOT NULL,
    hero_player_id   INTEGER NOT NULL,
    remote_upload_id TEXT NOT NULL,
    room_hand_id     TEXT NOT NULL,
    created_at       INTEGER NOT NULL,
    PRIMARY KEY (hand_uid, hero_player_id)
);
CREATE INDEX IF NOT EXISTS idx_bulochka_sent_room ON bulochka_sent_hands(hero_player_id, room_hand_id);

CREATE TABLE IF NOT EXISTS bulochka_hand_evals (
    hand_uid         INTEGER NOT NULL,
    hero_player_id   INTEGER NOT NULL,
    source           TEXT NOT NULL,
    worst_zone       TEXT NOT NULL,
    primary_topic    TEXT NOT NULL DEFAULT '',
    primary_street   TEXT NOT NULL DEFAULT '',
    hero_dec_index   INTEGER NOT NULL DEFAULT 0,
    min_hero_prob    REAL NOT NULL DEFAULT 1.0,
    reviewed         INTEGER NOT NULL DEFAULT 0,
    starred          INTEGER NOT NULL DEFAULT 0,
    payload_json     TEXT NOT NULL,
    updated_at       INTEGER NOT NULL,
    PRIMARY KEY (hand_uid, hero_player_id)
);
CREATE INDEX IF NOT EXISTS idx_bulochka_evals_zone ON bulochka_hand_evals(worst_zone, reviewed, min_hero_prob ASC, updated_at DESC);

CREATE TABLE IF NOT EXISTS bulochka_hand_asks (
    ask_id           TEXT PRIMARY KEY,
    hand_uid         INTEGER NOT NULL,
    hero_player_id   INTEGER NOT NULL DEFAULT 0,
    thread_id        TEXT NOT NULL DEFAULT '',
    model            TEXT NOT NULL DEFAULT 'neon',
    effort           TEXT NOT NULL DEFAULT 'high',
    prompt_text      TEXT NOT NULL,
    status           TEXT NOT NULL,
    answer_md        TEXT NOT NULL DEFAULT '',
    answered_by      TEXT NOT NULL DEFAULT '',
    price_credits    INTEGER NOT NULL DEFAULT 1,
    error_text       TEXT NOT NULL DEFAULT '',
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_bulochka_asks_hand ON bulochka_hand_asks(hand_uid, created_at ASC);

CREATE TABLE IF NOT EXISTS bulochka_study_sets (
    set_id           TEXT PRIMARY KEY,
    name             TEXT NOT NULL,
    mode             TEXT NOT NULL,
    subject_label    TEXT NOT NULL DEFAULT '',
    hero_player_id   INTEGER NOT NULL DEFAULT 0,
    alias_id         INTEGER,
    focus_street     TEXT NOT NULL DEFAULT '',
    stat_id          TEXT NOT NULL DEFAULT '',
    remote_upload_id TEXT NOT NULL DEFAULT '',
    status           TEXT NOT NULL DEFAULT 'running',
    total_hands      INTEGER NOT NULL DEFAULT 0,
    done_hands       INTEGER NOT NULL DEFAULT 0,
    cached_hands     INTEGER NOT NULL DEFAULT 0,
    failed_hands     INTEGER NOT NULL DEFAULT 0,
    charged_hands    INTEGER NOT NULL DEFAULT 0,
    error_text       TEXT NOT NULL DEFAULT '',
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_bulochka_study_sets_created ON bulochka_study_sets(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_bulochka_study_sets_upload ON bulochka_study_sets(remote_upload_id);

CREATE TABLE IF NOT EXISTS bulochka_study_set_hands (
    set_id         TEXT NOT NULL,
    ord            INTEGER NOT NULL,
    hand_uid       INTEGER NOT NULL,
    hero_player_id INTEGER NOT NULL,
    status         TEXT NOT NULL DEFAULT 'pending',
    error_text     TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (set_id, hand_uid)
);
CREATE INDEX IF NOT EXISTS idx_bulochka_study_set_hands_ord ON bulochka_study_set_hands(set_id, ord ASC);
"#;

/// SQLite WAL metadata store (`meta.sqlite`) backing players, uploads, aliases, cohorts, marks, popups,
/// saved research script runs, and quarantine diagnostics.
pub struct MetaStore {
    conn: Mutex<Connection>,
    has_research_folder_col: bool,
    has_cohorts_folder_col: bool,
    has_cohorts_member_count_col: bool,
    has_quarantine_fingerprint_col: bool,
    has_db_settings_table: bool,
    has_player_summary_table: bool,
    has_bulochka_study_tables: bool,
    has_hand_bookmarks_table: bool,
    has_hand_bookmark_folders_table: bool,
    has_hand_bookmarks_folder_col: bool,
    has_hand_bookmarks_dedup_col: bool,
    has_tournament_summaries_table: bool,
    has_hand_accounting_ext_table: bool,
    has_name_nocase_idx: bool,
    cached_player_summary_count: Mutex<Option<u64>>,
    #[cfg(test)]
    pub(crate) fail_after_manifest_publish_once: AtomicBool,
}

impl MetaStore {
    pub fn open_or_create(path: &Path, read_only: bool) -> Result<Self> {
        let flags = if read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_FULL_MUTEX
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_FULL_MUTEX
        };
        let conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(std::time::Duration::from_millis(5_000))?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        if !read_only {
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = FULL;
                 PRAGMA wal_autocheckpoint = 16384;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA cache_size = -65536;
                 PRAGMA mmap_size = 268435456;",
            )?;
            conn.execute_batch(SCHEMA_SQL)?;
            conn.execute(
                "CREATE INDEX IF NOT EXISTS idx_players_name_nocase ON players(name COLLATE NOCASE)",
                [],
            )?;
        } else {
            let _ = conn.execute_batch(
                "PRAGMA cache_size = -32768;
                 PRAGMA mmap_size = 268435456;",
            );
        }
        let mut has_research_folder_col = {
            let mut stmt = conn.prepare("PRAGMA table_info(research_runs)")?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            cols.iter().any(|c| c == "folder")
        };
        if !has_research_folder_col && !read_only {
            conn.execute(
                "ALTER TABLE research_runs ADD COLUMN folder TEXT NOT NULL DEFAULT ''",
                [],
            )?;
            has_research_folder_col = true;
        }
        let (mut has_cohorts_folder_col, mut has_cohorts_member_count_col) = {
            let mut stmt = conn.prepare("PRAGMA table_info(cohorts)")?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            (
                cols.iter().any(|c| c == "folder"),
                cols.iter().any(|c| c == "member_count"),
            )
        };
        if !has_cohorts_folder_col && !read_only {
            conn.execute(
                "ALTER TABLE cohorts ADD COLUMN folder TEXT NOT NULL DEFAULT ''",
                [],
            )?;
            has_cohorts_folder_col = true;
        }
        if !has_cohorts_member_count_col && !read_only {
            conn.execute(
                "ALTER TABLE cohorts ADD COLUMN member_count INTEGER NOT NULL DEFAULT -1",
                [],
            )?;
            has_cohorts_member_count_col = true;
        }
        if has_cohorts_member_count_col && !read_only {
            let missing_counts: Vec<(i64, usize)> = {
                let mut stmt = conn
                    .prepare("SELECT cohort_id, members_json FROM cohorts WHERE member_count < 0")?;
                let rows = stmt.query_map([], |r| {
                    let cid: i64 = r.get(0)?;
                    let mj: String = r.get(1)?;
                    Ok((cid, count_json_u64_array(&mj)))
                })?;
                let mut acc = Vec::new();
                for r in rows {
                    acc.push(r?);
                }
                acc
            };
            if !missing_counts.is_empty() {
                let tx = conn.unchecked_transaction()?;
                {
                    let mut upd =
                        tx.prepare_cached("UPDATE cohorts SET member_count = ?1 WHERE cohort_id = ?2")?;
                    for (cid, cnt) in missing_counts {
                        upd.execute(params![cnt as i64, cid])?;
                    }
                }
                tx.commit()?;
            }
        }
        let mut has_quarantine_fingerprint_col = {
            let mut stmt = conn.prepare("PRAGMA table_info(quarantine_log)")?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            cols.iter().any(|c| c == "fingerprint")
        };
        if !has_quarantine_fingerprint_col && !read_only {
            conn.execute(
                "ALTER TABLE quarantine_log ADD COLUMN fingerprint INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
            has_quarantine_fingerprint_col = true;
        }
        let has_db_settings_table = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type='table' AND name='db_settings'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .is_some();
        let has_player_summary_table = Self::has_player_summary_table_conn(&conn)?;
        let has_bulochka_study_tables = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type='table' AND name='bulochka_study_sets'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .is_some();
        let has_hand_bookmarks_table = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type='table' AND name='hand_bookmarks'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .is_some();
        let has_hand_bookmark_folders_table = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type='table' AND name='hand_bookmark_folders'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .is_some();
        let (mut has_hand_bookmarks_folder_col, mut has_hand_bookmarks_dedup_col) =
            if has_hand_bookmarks_table {
                let mut stmt = conn.prepare("PRAGMA table_info(hand_bookmarks)")?;
                let cols: Vec<String> = stmt
                    .query_map([], |r| r.get::<_, String>(1))?
                    .filter_map(|r| r.ok())
                    .collect();
                (
                    cols.iter().any(|c| c == "folder_id"),
                    cols.iter().any(|c| c == "dedup_key"),
                )
            } else {
                (false, false)
            };
        if has_hand_bookmarks_table && !has_hand_bookmarks_folder_col && !read_only {
            conn.execute(
                "ALTER TABLE hand_bookmarks ADD COLUMN folder_id INTEGER",
                [],
            )?;
            has_hand_bookmarks_folder_col = true;
        }
        if has_hand_bookmarks_table && !has_hand_bookmarks_dedup_col && !read_only {
            conn.execute(
                "ALTER TABLE hand_bookmarks ADD COLUMN dedup_key INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
            has_hand_bookmarks_dedup_col = true;
        }
        if has_hand_bookmarks_table && has_hand_bookmarks_folder_col && !read_only {
            conn.execute(
                "CREATE INDEX IF NOT EXISTS idx_hand_bookmarks_folder ON hand_bookmarks(folder_id)",
                [],
            )?;
        }
        if has_hand_bookmarks_table && has_hand_bookmarks_dedup_col && !read_only {
            conn.execute(
                "CREATE INDEX IF NOT EXISTS idx_hand_bookmarks_dedup ON hand_bookmarks(dedup_key)",
                [],
            )?;
        }
        let has_tournament_summaries_table = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type='table' AND name='tournament_summaries'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .is_some();
        let has_hand_accounting_ext_table = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type='table' AND name='hand_accounting_ext'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .is_some();
        let has_name_nocase_idx = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_players_name_nocase' LIMIT 1",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .is_some();
        Ok(Self {
            conn: Mutex::new(conn),
            has_research_folder_col,
            has_cohorts_folder_col,
            has_cohorts_member_count_col,
            has_quarantine_fingerprint_col,
            has_db_settings_table,
            has_player_summary_table,
            has_bulochka_study_tables,
            has_hand_bookmarks_table,
            has_hand_bookmark_folders_table,
            has_hand_bookmarks_folder_col,
            has_hand_bookmarks_dedup_col,
            has_tournament_summaries_table,
            has_hand_accounting_ext_table,
            has_name_nocase_idx,
            cached_player_summary_count: Mutex::new(None),
            #[cfg(test)]
            fail_after_manifest_publish_once: AtomicBool::new(false),
        })
    }

    #[inline]
    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run a passive SQLite WAL checkpoint (`PRAGMA wal_checkpoint(PASSIVE)`) so `-wal` frames
    /// flush into `meta.sqlite` without blocking concurrent readers.
    pub fn checkpoint_passive(&self) -> Result<()> {
        let conn = self.conn();
        conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;
        Ok(())
    }

    pub fn journal_mode(&self) -> Result<String> {
        let conn = self.conn();
        let mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
        Ok(mode)
    }

    pub fn foreign_keys_enabled(&self) -> Result<bool> {
        let conn = self.conn();
        let fk: i64 = conn
            .query_row("PRAGMA foreign_keys;", [], |r| r.get(0))?;
        Ok(fk != 0)
    }

    pub fn load_all_players(&self) -> Result<Vec<PlayerInfo>> {
        self.load_all_players_cancellable(None)
    }

    pub fn load_all_players_cancellable(
        &self,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<PlayerInfo>> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT player_id, room_id, name FROM players ORDER BY player_id")?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        let mut idx = 0usize;
        while let Some(r) = rows.next()? {
            if (idx & 4095) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(StorageError::Cancelled);
            }
            out.push(PlayerInfo {
                player_id: checked_sqlite_player_id(0, r.get::<_, i64>(0)?)?,
                room_id: checked_sqlite_room_id(1, r.get::<_, i64>(1)?)?,
                name: r.get(2)?,
            });
            idx += 1;
        }
        Ok(out)
    }

    pub fn load_tombstoned_uploads(&self) -> Result<HashSet<u32>> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT upload_id FROM uploads WHERE tombstoned = 1")?;
        let rows = stmt.query_map([], |r| Ok(r.get::<_, i64>(0)? as u32))?;
        let mut set = HashSet::new();
        for row in rows {
            set.insert(row?);
        }
        Ok(set)
    }

    pub fn max_upload_id(&self) -> Result<u32> {
        let conn = self.conn();
        let max_id: Option<i64> = conn
            .query_row("SELECT MAX(upload_id) FROM uploads", [], |r| r.get(0))?;
        Ok(max_id.unwrap_or(0).max(0) as u32)
    }

    /// Resolve or insert a batch of `(room_id, name)` pairs in a single SQLite transaction.
    /// Sorts by `(room_id, name)` so UNIQUE B-tree inserts stay sequential with minimal page splits.
    pub fn ensure_players_batch(
        &mut self,
        missing: &[(u8, String)],
    ) -> Result<Vec<(u8, String, u64)>> {
        let mut conn = self.conn();
        if missing.is_empty() {
            return Ok(Vec::new());
        }
        let mut order: Vec<usize> = (0..missing.len()).collect();
        order.sort_unstable_by(|&a, &b| {
            missing[a]
                .0
                .cmp(&missing[b].0)
                .then_with(|| missing[a].1.as_str().cmp(missing[b].1.as_str()))
        });
        let tx = conn.transaction()?;
        let mut out = Vec::with_capacity(missing.len());
        {
            let mut insert_stmt =
                tx.prepare_cached("INSERT OR IGNORE INTO players (room_id, name) VALUES (?1, ?2)")?;
            let mut select_stmt =
                tx.prepare_cached("SELECT player_id FROM players WHERE room_id = ?1 AND name = ?2")?;
            for idx in order {
                let (room_id, ref name) = missing[idx];
                let changed = insert_stmt.execute(params![room_id as i64, name])?;
                let pid: i64 = if changed == 1 {
                    tx.last_insert_rowid()
                } else {
                    select_stmt.query_row(params![room_id as i64, name], |r| r.get(0))?
                };
                out.push((room_id, name.clone(), pid as u64));
            }
        }
        tx.commit()?;
        Ok(out)
    }

    /// Insert an initial upload row when starting a streaming chunked upload.
    pub fn begin_upload(&mut self, upload: &UploadRecord) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO uploads (
                upload_id, created_at, source_path, rooms_json,
                hands_parsed, hands_inserted, hands_deduped, cards_merged,
                hands_quarantined, tombstoned
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                upload.upload_id as i64,
                upload.created_at,
                upload.source_path,
                upload.rooms_json,
                upload.hands_parsed as i64,
                upload.hands_inserted as i64,
                upload.hands_deduped as i64,
                upload.cards_merged as i64,
                upload.hands_quarantined as i64,
                if upload.tombstoned { 1i64 } else { 0i64 },
            ],
        )?;
        Ok(())
    }

    fn apply_upload_chunk_tx(
        tx: &rusqlite::Transaction<'_>,
        upload: &UploadRecord,
        quarantined: &[(String, String, QuarantineReason)],
        existing_q_count: u64,
    ) -> Result<()> {
        tx.execute(
            "UPDATE uploads SET
                rooms_json = ?2,
                hands_parsed = ?3,
                hands_inserted = ?4,
                hands_deduped = ?5,
                cards_merged = ?6,
                hands_quarantined = ?7
             WHERE upload_id = ?1",
            params![
                upload.upload_id as i64,
                upload.rooms_json,
                upload.hands_parsed as i64,
                upload.hands_inserted as i64,
                upload.hands_deduped as i64,
                upload.cards_merged as i64,
                upload.hands_quarantined as i64,
            ],
        )?;

        if !quarantined.is_empty() {
            // Keep rich 2048B previews for the first 500 quarantined rows per upload so full raw
            // hand text is immediately inspectable in UI; full 4KB raw text is ALWAYS in `.jsonl`.
            let mut q_stmt = tx.prepare_cached(
                "INSERT INTO quarantine_log (
                    upload_id, source_path, room_hint, reason, raw_snippet, created_at, fingerprint
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for (idx, (room_hint, raw_snippet, reason)) in quarantined.iter().enumerate() {
                let reason_str = reason.to_string();
                let fp = quarantine_fingerprint(room_hint, &reason_str, raw_snippet) as i64;
                let compact_snippet: String = if existing_q_count + (idx as u64) < 500 {
                    compact_quarantine_preview(raw_snippet, 2048)
                } else {
                    compact_quarantine_header(raw_snippet, 180)
                };
                q_stmt.execute(params![
                    upload.upload_id as i64,
                    upload.source_path,
                    room_hint,
                    reason_str,
                    compact_snippet,
                    upload.created_at,
                    fp,
                ])?;
            }
        }
        Ok(())
    }

    /// Atomically stage SQLite upload/quarantine updates (plus durable `upload_commit_seq`),
    /// run `publish_manifest` BEFORE committing SQLite, and abort SQLite cleanly if manifest publication fails.
    pub(crate) fn commit_upload_chunk_and_publish<F>(
        &mut self,
        upload: &UploadRecord,
        quarantined: &[(String, String, QuarantineReason)],
        existing_q_count: u64,
        upload_commit_seq: Option<u64>,
        publish_manifest: F,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<()>,
    {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        Self::apply_upload_chunk_tx(&tx, upload, quarantined, existing_q_count)?;
        if let Some(seq) = upload_commit_seq {
            if self.has_db_settings_table {
                self.write_db_setting_conn(&tx, SETTING_UPLOAD_COMMIT_SEQ, &seq.to_string())?;
            }
        }
        publish_manifest()?;
        #[cfg(test)]
        if self.fail_after_manifest_publish_once.swap(false, Ordering::AcqRel) {
            return Err(StorageError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
                Some("injected tx.commit failure after manifest publication".into()),
            )));
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn parse_upload_commit_seq_setting(raw: &str, path: &Path) -> Result<u64> {
        raw.trim().parse::<u64>().map_err(|_| StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: format!("malformed {} setting: {:?}", SETTING_UPLOAD_COMMIT_SEQ, raw),
        })
    }

    pub(crate) fn get_last_applied_upload_commit_seq(&self) -> Result<u64> {
        if !self.has_db_settings_table {
            return Ok(0);
        }
        match self.get_db_setting(SETTING_UPLOAD_COMMIT_SEQ)? {
            Some(raw) => Self::parse_upload_commit_seq_setting(&raw, Path::new("meta.sqlite")),
            None => Ok(0),
        }
    }

    /// Idempotently replay an upload chunk commit whose manifest was durably published before
    /// SQLite committed its transaction (`seq > SETTING_UPLOAD_COMMIT_SEQ`).
    pub(crate) fn reconcile_pending_upload_commit(
        &mut self,
        upload: &UploadRecord,
        quarantined_rows: &[(String, String, String)],
        existing_q_count: u64,
        seq: u64,
    ) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if self.has_db_settings_table {
            if let Some(raw) = self.read_db_setting_conn(&tx, SETTING_UPLOAD_COMMIT_SEQ)? {
                let cur = Self::parse_upload_commit_seq_setting(&raw, Path::new("meta.sqlite"))?;
                if cur >= seq {
                    return Ok(false);
                }
            }
        }
        tx.execute(
            "INSERT INTO uploads (
                upload_id, created_at, source_path, rooms_json,
                hands_parsed, hands_inserted, hands_deduped, cards_merged,
                hands_quarantined, tombstoned
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0)
            ON CONFLICT(upload_id) DO UPDATE SET
                rooms_json        = excluded.rooms_json,
                hands_parsed      = excluded.hands_parsed,
                hands_inserted    = excluded.hands_inserted,
                hands_deduped     = excluded.hands_deduped,
                cards_merged      = excluded.cards_merged,
                hands_quarantined = excluded.hands_quarantined",
            params![
                upload.upload_id as i64,
                upload.created_at,
                upload.source_path,
                upload.rooms_json,
                upload.hands_parsed as i64,
                upload.hands_inserted as i64,
                upload.hands_deduped as i64,
                upload.cards_merged as i64,
                upload.hands_quarantined as i64,
            ],
        )?;
        if !quarantined_rows.is_empty() {
            let mut q_stmt = tx.prepare_cached(
                "INSERT INTO quarantine_log (
                    upload_id, source_path, room_hint, reason, raw_snippet, created_at, fingerprint
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for (idx, (room_hint, reason_str, raw_snippet)) in quarantined_rows.iter().enumerate() {
                let fp = quarantine_fingerprint(room_hint, reason_str, raw_snippet) as i64;
                let compact_snippet: String = if existing_q_count + (idx as u64) < 500 {
                    compact_quarantine_preview(raw_snippet, 2048)
                } else {
                    compact_quarantine_header(raw_snippet, 180)
                };
                q_stmt.execute(params![
                    upload.upload_id as i64,
                    upload.source_path,
                    room_hint,
                    reason_str,
                    compact_snippet,
                    upload.created_at,
                    fp,
                ])?;
            }
        }
        if self.has_db_settings_table {
            self.write_db_setting_conn(&tx, SETTING_UPLOAD_COMMIT_SEQ, &seq.to_string())?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub(crate) fn has_any_hand_accounting_ext(&self) -> Result<bool> {
        if !self.has_hand_accounting_ext_table {
            return Ok(false);
        }
        let conn = self.conn();
        let exists = conn
            .query_row("SELECT 1 FROM hand_accounting_ext LIMIT 1", [], |r| r.get::<_, i64>(0))
            .optional()?
            .is_some();
        Ok(exists)
    }

    pub(crate) fn load_hand_accounting_ext(
        &self,
        hand_uids: &[u64],
    ) -> Result<HashMap<u64, HandAccountingExt>> {
        let mut out = HashMap::new();
        if hand_uids.is_empty() || !self.has_hand_accounting_ext_table {
            return Ok(out);
        }
        let conn = self.conn();
        for chunk in hand_uids.chunks(500) {
            let placeholders = (0..chunk.len())
                .map(|i| format!("?{}", i + 1))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT hand_uid, splash_fee_units, splash_dropped_units, jackpot_units, cashout_fee_units
                 FROM hand_accounting_ext WHERE hand_uid IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let params_vec: Vec<rusqlite::types::Value> = chunk
                .iter()
                .map(|&uid| rusqlite::types::Value::Integer(uid as i64))
                .collect();
            let rows = stmt.query_map(rusqlite::params_from_iter(params_vec), |r| {
                let uid_i: i64 = r.get(0)?;
                Ok((
                    uid_i as u64,
                    HandAccountingExt {
                        splash_fee_units: r.get(1)?,
                        splash_dropped_units: r.get(2)?,
                        jackpot_units: r.get(3)?,
                        cashout_fee_units: r.get(4)?,
                        declared_net_layers: Vec::new(),
                    },
                ))
            })?;
            for row in rows {
                let (uid, ext) = row?;
                out.insert(uid, ext);
            }
        }
        Ok(out)
    }

    pub(crate) fn delete_hand_accounting_ext_for_uploads(&mut self, upload_ids: &[u32]) -> Result<()> {
        if upload_ids.is_empty() || !self.has_hand_accounting_ext_table {
            return Ok(());
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for chunk in upload_ids.chunks(500) {
            let placeholders = (0..chunk.len())
                .map(|i| format!("?{}", i + 1))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!("DELETE FROM hand_accounting_ext WHERE upload_id IN ({placeholders})");
            let params_vec: Vec<rusqlite::types::Value> = chunk
                .iter()
                .map(|&id| rusqlite::types::Value::Integer(id as i64))
                .collect();
            tx.execute(&sql, rusqlite::params_from_iter(params_vec))?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically commit one streaming chunk's updated upload totals, quarantine entries, and
    /// incremental `player_summary` deltas in a single SQLite WAL transaction.
    /// `existing_q_count` avoids an O(N) `SELECT COUNT(*)` per chunk on uploads with large quarantine counts.
    pub fn commit_upload_chunk(
        &mut self,
        upload: &UploadRecord,
        quarantined: &[(String, String, QuarantineReason)],
        existing_q_count: u64,
        summary_deltas: &[(u64, PlayerSummaryDelta)],
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        Self::apply_upload_chunk_tx(&tx, upload, quarantined, existing_q_count)?;

        if !summary_deltas.is_empty() {
            let unapplied = apply_summary_deltas_tx(&tx, summary_deltas)?;
            if !unapplied.is_empty() && self.has_db_settings_table {
                self.write_db_setting_conn(&tx, SETTING_SUMMARY_DIRTY, "1")?;
            }
        }

        tx.commit()?;
        drop(conn);
        if !summary_deltas.is_empty() {
            self.invalidate_player_summary_count();
        }
        Ok(())
    }

    /// Update only the `uploads` counters row (e.g. when fast-deduped hands were skipped in workers).
    pub fn update_upload_totals(&mut self, upload: &UploadRecord) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE uploads SET
                rooms_json = ?2,
                hands_parsed = ?3,
                hands_inserted = ?4,
                hands_deduped = ?5,
                cards_merged = ?6,
                hands_quarantined = ?7
             WHERE upload_id = ?1",
            params![
                upload.upload_id as i64,
                upload.rooms_json,
                upload.hands_parsed as i64,
                upload.hands_inserted as i64,
                upload.hands_deduped as i64,
                upload.cards_merged as i64,
                upload.hands_quarantined as i64,
            ],
        )?;
        Ok(())
    }

    /// Delete an upload row that produced zero hands/overlays/quarantine (e.g. instant cancel at 0 hands).
    pub fn delete_empty_upload(&mut self, upload_id: u32) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM uploads WHERE upload_id = ?1 AND hands_parsed = 0 AND hands_inserted = 0 AND hands_deduped = 0 AND cards_merged = 0 AND hands_quarantined = 0",
            params![upload_id as i64],
        )?;
        Ok(())
    }

    /// Load compact 64-bit fingerprints of all live (non-tombstoned) quarantine entries so
    /// re-importing the exact same pack never duplicates already-logged broken hands.
    pub fn load_live_quarantine_fingerprints(&self) -> Result<HashSet<u64>> {
        let conn = self.conn();
        let mut set = HashSet::new();
        if self.has_quarantine_fingerprint_col {
            let mut stmt = conn.prepare(
                "SELECT q.fingerprint, q.room_hint, q.reason, q.raw_snippet
                 FROM quarantine_log q
                 JOIN uploads u ON u.upload_id = q.upload_id
                 WHERE u.tombstoned = 0",
            )?;
            let rows = stmt.query_map([], |r| {
                let fp_i64: i64 = r.get(0)?;
                let room: String = r.get(1)?;
                let reason: String = r.get(2)?;
                let snip: String = r.get(3)?;
                Ok((fp_i64, quarantine_fingerprint(&room, &reason, &snip)))
            })?;
            for r in rows {
                let (fp_i64, fp_stable) = r?;
                set.insert(fp_stable);
                if fp_i64 != 0 {
                    set.insert(fp_i64 as u64);
                }
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT q.room_hint, q.reason, q.raw_snippet
                 FROM quarantine_log q
                 JOIN uploads u ON u.upload_id = q.upload_id
                 WHERE u.tombstoned = 0",
            )?;
            let rows = stmt.query_map([], |r| {
                let room: String = r.get(0)?;
                let reason: String = r.get(1)?;
                let snip: String = r.get(2)?;
                Ok(quarantine_fingerprint(&room, &reason, &snip))
            })?;
            for r in rows {
                set.insert(r?);
            }
        }
        Ok(set)
    }

    /// Record an upload row and all associated quarantine entries in a single atomic transaction.
    pub fn record_upload_and_quarantine(
        &mut self,
        upload: &UploadRecord,
        quarantined: &[(String, String, QuarantineReason)],
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO uploads (
                upload_id, created_at, source_path, rooms_json,
                hands_parsed, hands_inserted, hands_deduped, cards_merged,
                hands_quarantined, tombstoned
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                upload.upload_id as i64,
                upload.created_at,
                upload.source_path,
                upload.rooms_json,
                upload.hands_parsed as i64,
                upload.hands_inserted as i64,
                upload.hands_deduped as i64,
                upload.cards_merged as i64,
                upload.hands_quarantined as i64,
                if upload.tombstoned { 1i64 } else { 0i64 },
            ],
        )?;

        if !quarantined.is_empty() {
            // Count already-logged rows for this upload so we only keep rich 512B previews for the
            // first 250 rows in SQLite; full 4KB raw text is ALWAYS persisted in `quarantine/upload_XXXXXX.jsonl`.
            let existing_q: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM quarantine_log WHERE upload_id = ?1",
                    params![upload.upload_id as i64],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let mut q_stmt = tx.prepare_cached(
                "INSERT INTO quarantine_log (
                    upload_id, source_path, room_hint, reason, raw_snippet, created_at, fingerprint
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for (idx, (room_hint, raw_snippet, reason)) in quarantined.iter().enumerate() {
                let reason_str = reason.to_string();
                let fp = quarantine_fingerprint(room_hint, &reason_str, raw_snippet) as i64;
                let compact_snippet: String = if existing_q + (idx as i64) < 250 {
                    compact_quarantine_preview(raw_snippet, 512)
                } else {
                    compact_quarantine_header(raw_snippet, 160)
                };
                q_stmt.execute(params![
                    upload.upload_id as i64,
                    upload.source_path,
                    room_hint,
                    reason_str,
                    compact_snippet,
                    upload.created_at,
                    fp,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Mark an upload tombstoned (`tombstoned = 1`). Returns `true` if a live upload was updated.
    pub fn rollback_upload(&mut self, upload_id: u32) -> Result<bool> {
        self.rollback_upload_with_summary(upload_id, &[])
    }

    /// Update liveness and its corresponding player totals in a single WAL transaction.
    pub(crate) fn rollback_upload_with_summary(
        &mut self,
        upload_id: u32,
        hand_deltas: &[(u64, PlayerSummaryDelta)],
    ) -> Result<bool> {
        self.rollback_upload_with_summary_and_ev_count(upload_id, hand_deltas, &[], None)
            .map(|(changed, _)| changed)
    }

    /// Update liveness, player summary deltas (separating rolled-back hand deltas from surviving-hand
    /// card-overlay EV adjustments and minimum surviving hand membership counts), and optional
    /// `(manifest_generation, ev_overlay_count)` in a single SQLite WAL transaction.
    /// Returns `(upload_was_changed, had_unapplied_deltas)`.
    pub(crate) fn rollback_upload_with_summary_and_ev_count(
        &mut self,
        upload_id: u32,
        hand_deltas: &[(u64, PlayerSummaryDelta)],
        surviving_ev_checks: &[(u64, PlayerSummaryDelta, u64)],
        ev_committed_for_gen: Option<(u64, u64)>,
    ) -> Result<(bool, bool)> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE uploads SET tombstoned = 1 WHERE upload_id = ?1 AND tombstoned = 0",
            params![upload_id as i64],
        )?;
        let mut had_unapplied = false;
        if changed > 0 {
            if !hand_deltas.is_empty() {
                let unapplied = apply_summary_deltas_tx(&tx, hand_deltas)?;
                had_unapplied |= !unapplied.is_empty();
            }
            if !surviving_ev_checks.is_empty() {
                let unapplied = apply_ev_adjustments_with_min_hands_tx(&tx, surviving_ev_checks)?;
                had_unapplied |= !unapplied.is_empty();
            }
            if had_unapplied && self.has_db_settings_table {
                self.write_db_setting_conn(&tx, SETTING_SUMMARY_DIRTY, "1")?;
            }
            if let Some((manifest_gen, ev_cnt)) = ev_committed_for_gen {
                if self.has_db_settings_table {
                    self.write_db_setting_conn(
                        &tx,
                        SETTING_EV_OVERLAY_COMMITTED,
                        &format!("{manifest_gen}:{ev_cnt}"),
                    )?;
                }
            }
        }
        tx.commit()?;
        drop(conn);
        if changed > 0 && (!hand_deltas.is_empty() || !surviving_ev_checks.is_empty()) {
            self.invalidate_player_summary_count();
        }
        Ok((changed > 0, had_unapplied))
    }

    pub fn list_uploads(&self) -> Result<Vec<UploadRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT upload_id, created_at, source_path, rooms_json,
                    hands_parsed, hands_inserted, hands_deduped, cards_merged,
                    hands_quarantined, tombstoned
             FROM uploads ORDER BY upload_id DESC",
        )?;
        let rows = stmt.query_map([], map_upload_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_upload(&self, upload_id: u32) -> Result<Option<UploadRecord>> {
        let conn = self.conn();
        conn
            .query_row(
                "SELECT upload_id, created_at, source_path, rooms_json,
                        hands_parsed, hands_inserted, hands_deduped, cards_merged,
                        hands_quarantined, tombstoned
                 FROM uploads WHERE upload_id = ?1",
                params![upload_id as i64],
                map_upload_row,
            )
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn list_players(
        &self,
        room_id: Option<u8>,
        query: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<PlayerInfo>> {
        let conn = self.conn();
        Self::validate_players_id_bounds_conn(&conn, self.has_player_summary_table)?;
        let mut out = Vec::new();
        let limit_i64 = limit.min(i64::MAX as usize) as i64;
        let offset_i64 = offset.min(i64::MAX as usize) as i64;

        match (room_id, query.filter(|q| !q.is_empty())) {
            (Some(rid), Some(q)) => {
                let escaped = q
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_");
                let pattern = format!("%{escaped}%");
                let mut stmt = conn.prepare(
                    "SELECT player_id, room_id, name FROM players
                     WHERE room_id = ?1 AND name LIKE ?2 ESCAPE '\\'
                     ORDER BY name ASC LIMIT ?3 OFFSET ?4",
                )?;
                let rows = stmt.query_map(params![rid as i64, pattern, limit_i64, offset_i64], |r| {
                    Ok(PlayerInfo {
                        player_id: checked_sqlite_player_id(0, r.get::<_, i64>(0)?)?,
                        room_id: checked_sqlite_room_id(1, r.get::<_, i64>(1)?)?,
                        name: r.get(2)?,
                    })
                })?;
                for r in rows {
                    out.push(r?);
                }
            }
            (Some(rid), None) => {
                let mut stmt = conn.prepare(
                    "SELECT player_id, room_id, name FROM players
                     WHERE room_id = ?1
                     ORDER BY name ASC LIMIT ?2 OFFSET ?3",
                )?;
                let rows = stmt.query_map(params![rid as i64, limit_i64, offset_i64], |r| {
                    Ok(PlayerInfo {
                        player_id: checked_sqlite_player_id(0, r.get::<_, i64>(0)?)?,
                        room_id: checked_sqlite_room_id(1, r.get::<_, i64>(1)?)?,
                        name: r.get(2)?,
                    })
                })?;
                for r in rows {
                    out.push(r?);
                }
            }
            (None, Some(q)) => {
                let escaped = q
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_");
                let pattern = format!("%{escaped}%");
                let mut stmt = conn.prepare(
                    "SELECT player_id, room_id, name FROM players
                     WHERE name LIKE ?1 ESCAPE '\\'
                     ORDER BY name ASC LIMIT ?2 OFFSET ?3",
                )?;
                let rows = stmt.query_map(params![pattern, limit_i64, offset_i64], |r| {
                    Ok(PlayerInfo {
                        player_id: checked_sqlite_player_id(0, r.get::<_, i64>(0)?)?,
                        room_id: checked_sqlite_room_id(1, r.get::<_, i64>(1)?)?,
                        name: r.get(2)?,
                    })
                })?;
                for r in rows {
                    out.push(r?);
                }
            }
            (None, None) => {
                let mut stmt = conn.prepare(
                    "SELECT player_id, room_id, name FROM players
                     ORDER BY player_id ASC LIMIT ?1 OFFSET ?2",
                )?;
                let rows = stmt.query_map(params![limit_i64, offset_i64], |r| {
                    Ok(PlayerInfo {
                        player_id: checked_sqlite_player_id(0, r.get::<_, i64>(0)?)?,
                        room_id: checked_sqlite_room_id(1, r.get::<_, i64>(1)?)?,
                        name: r.get(2)?,
                    })
                })?;
                for r in rows {
                    out.push(r?);
                }
            }
        }
        Ok(out)
    }

    /// Unbounded counterpart to [`Self::list_players`] for dirty-summary full-DB fallbacks:
    /// preserves 100% search membership and exact totals across >250k-player databases.
    pub fn list_all_players_filtered(
        &self,
        room_id: Option<u8>,
        query: Option<&str>,
    ) -> Result<Vec<PlayerInfo>> {
        let conn = self.conn();
        Self::validate_players_id_bounds_conn(&conn, self.has_player_summary_table)?;
        let query_trimmed = query.map(str::trim).filter(|q| !q.is_empty());
        let mut where_parts: Vec<String> = Vec::new();
        let mut bind_vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(rid) = room_id {
            bind_vals.push(rusqlite::types::Value::Integer(rid as i64));
            where_parts.push(format!("room_id = ?{}", bind_vals.len()));
        }
        if let Some(q) = query_trimmed {
            let escaped = q
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            bind_vals.push(rusqlite::types::Value::Text(format!("%{escaped}%")));
            where_parts.push(format!(
                "name LIKE ?{} ESCAPE '\\' COLLATE NOCASE",
                bind_vals.len()
            ));
        }
        let where_sql = if where_parts.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", where_parts.join(" AND "))
        };
        let sql = format!(
            "SELECT player_id, room_id, name FROM players {where_sql} ORDER BY player_id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind_vals.iter()), |r| {
            Ok(PlayerInfo {
                player_id: checked_sqlite_player_id(0, r.get::<_, i64>(0)?)?,
                room_id: checked_sqlite_room_id(1, r.get::<_, i64>(1)?)?,
                name: r.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn resolve_player_id(&self, room_id: u8, name: &str) -> Result<Option<u64>> {
        let conn = self.conn();
        if let Some(pid) = conn
            .query_row(
                "SELECT player_id FROM players WHERE room_id = ?1 AND name = ?2 LIMIT 1",
                params![room_id as i64, name],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            return Ok(Some(pid as u64));
        }
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        // Prefixing `room_id` with `+` disables `sqlite_autoindex_players_1 (room_id=?)` so SQLite
        // jumps straight to `idx_players_name_nocase (name COLLATE NOCASE)` and post-filters `room_id`
        // instead of scanning all players in the room on missing/differently-cased alias nicks.
        let nocase_sql = if self.has_name_nocase_idx {
            "SELECT player_id FROM players WHERE +room_id = ?1 AND name = ?2 COLLATE NOCASE LIMIT 1"
        } else {
            "SELECT player_id FROM players WHERE room_id = ?1 AND name = ?2 COLLATE NOCASE LIMIT 1"
        };
        let pid: Option<i64> = conn
            .query_row(
                nocase_sql,
                params![room_id as i64, trimmed],
                |r| r.get(0),
            )
            .optional()?;
        Ok(pid.map(|v| v as u64))
    }

    pub fn resolve_players_by_exact_name(&self, name: &str) -> Result<Vec<(u64, u8, String)>> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT player_id, room_id, name FROM players WHERE LOWER(name) = LOWER(?1) ORDER BY player_id ASC",
        )?;
        let rows = stmt.query_map(params![trimmed], |r| {
            Ok((
                checked_sqlite_player_id(0, r.get::<_, i64>(0)?)?,
                checked_sqlite_room_id(1, r.get::<_, i64>(1)?)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Resolve many `(room_id, name)` pairs in a single SQLite lock using cached prepared
    /// statements, returning a map keyed by `(room_id, name.trim().to_ascii_lowercase())`.
    pub fn resolve_players_batch(
        &self,
        pairs: &[(u8, String)],
    ) -> Result<HashMap<(u8, String), u64>> {
        if pairs.is_empty() {
            return Ok(HashMap::new());
        }
        let mut unique: Vec<(u8, String, String)> = Vec::new();
        let mut seen: HashSet<(u8, String)> = HashSet::with_capacity(pairs.len());
        for (rid, raw_name) in pairs {
            let trimmed = raw_name.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if seen.insert((*rid, lower.clone())) {
                unique.push((*rid, trimmed.to_string(), lower));
            }
        }
        if unique.is_empty() {
            return Ok(HashMap::new());
        }

        let conn = self.conn();
        let mut exact_stmt = conn.prepare_cached(
            "SELECT player_id FROM players WHERE room_id = ?1 AND name = ?2 LIMIT 1",
        )?;
        let nocase_sql = if self.has_name_nocase_idx {
            "SELECT player_id FROM players WHERE +room_id = ?1 AND name = ?2 COLLATE NOCASE LIMIT 1"
        } else {
            "SELECT player_id FROM players WHERE room_id = ?1 AND name = ?2 COLLATE NOCASE LIMIT 1"
        };
        let mut nocase_stmt = conn.prepare_cached(nocase_sql)?;

        let mut out = HashMap::with_capacity(unique.len());
        for (rid, trimmed, lower) in unique {
            let exact_hit = exact_stmt
                .query_row(params![rid as i64, &trimmed], |r| r.get::<_, i64>(0))
                .optional()?;
            let hit = match exact_hit {
                Some(pid) => Some(pid),
                None => nocase_stmt
                    .query_row(params![rid as i64, &trimmed], |r| r.get::<_, i64>(0))
                    .optional()?,
            };
            if let Some(pid) = hit {
                out.insert((rid, lower), pid as u64);
            }
        }
        Ok(out)
    }

    pub fn get_player(&self, player_id: u64) -> Result<Option<PlayerInfo>> {
        let conn = self.conn();
        conn
            .query_row(
                "SELECT player_id, room_id, name FROM players WHERE player_id = ?1",
                params![player_id as i64],
                |r| {
                    Ok(PlayerInfo {
                        player_id: checked_sqlite_player_id(0, r.get::<_, i64>(0)?)?,
                        room_id: checked_sqlite_room_id(1, r.get::<_, i64>(1)?)?,
                        name: r.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(StorageError::Sqlite)
    }

    /// Batch point lookup by primary key (`player_id IN (...)`) without loading the full `players` table.
    pub fn get_players_batch(&self, player_ids: &[u64]) -> Result<Vec<PlayerInfo>> {
        if player_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut pids: Vec<u64> = player_ids.iter().copied().filter(|&p| p > 0).collect();
        if pids.is_empty() {
            return Ok(Vec::new());
        }
        pids.sort_unstable();
        pids.dedup();
        let conn = self.conn();
        let mut out = Vec::with_capacity(pids.len());
        for chunk in pids.chunks(400) {
            let phs = (0..chunk.len())
                .map(|i| format!("?{}", i + 1))
                .collect::<Vec<_>>()
                .join(",");
            let vals: Vec<rusqlite::types::Value> = chunk
                .iter()
                .map(|&p| rusqlite::types::Value::Integer(p as i64))
                .collect();
            let sql = format!(
                "SELECT player_id, room_id, name FROM players WHERE player_id IN ({phs})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(vals.iter()), |r| {
                Ok(PlayerInfo {
                    player_id: checked_sqlite_player_id(0, r.get::<_, i64>(0)?)?,
                    room_id: checked_sqlite_room_id(1, r.get::<_, i64>(1)?)?,
                    name: r.get(2)?,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn count_players(&self) -> Result<u64> {
        let conn = self.conn();
        let c: i64 = conn
            .query_row("SELECT COUNT(*) FROM players", [], |r| r.get(0))?;
        Ok(c as u64)
    }

    pub fn max_player_id(&self) -> Result<u64> {
        let conn = self.conn();
        let m: i64 = conn.query_row(
            "SELECT COALESCE(MAX(player_id), 0) FROM players",
            [],
            |r| r.get(0),
        )?;
        Ok(m.max(0) as u64)
    }

    /// Fast count of players with live hands (`player_summary` excludes tombstoned / purged players).
    pub fn count_live_players(&self, has_live_hands: bool) -> Result<u64> {
        if !has_live_hands {
            return Ok(0);
        }
        if self.has_player_summary_table {
            let summary_cnt = self.count_player_summaries()?;
            if summary_cnt > 0 {
                return Ok(summary_cnt);
            }
        }
        self.count_players()
    }

    /// Return all registered `player_id` values from SQLite without loading player names.
    pub fn list_all_player_ids(&self) -> Result<Vec<u64>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT player_id FROM players")?;
        let rows = stmt.query_map([], |r| Ok(r.get::<_, i64>(0)? as u64))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Return all registered `(player_id, room_id)` pairs from SQLite without loading player names.
    pub fn list_player_rooms(&self) -> Result<Vec<(u64, u8)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT player_id, room_id FROM players")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                checked_sqlite_player_id(0, r.get::<_, i64>(0)?)?,
                checked_sqlite_room_id(1, r.get::<_, i64>(1)?)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Return all registered `(player_id, room_id, xxhash_name)` triples from SQLite
    /// without retaining full name strings in RAM.
    pub fn list_player_rooms_and_name_hashes(&self) -> Result<Vec<(u64, u8, u64)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT player_id, room_id, name FROM players")?;
        let rows = stmt.query_map([], |r| {
            let pid = checked_sqlite_player_id(0, r.get::<_, i64>(0)?)?;
            let rid = checked_sqlite_room_id(1, r.get::<_, i64>(1)?)?;
            let name: String = r.get(2)?;
            let name_hash = xxhash_rust::xxh3::xxh3_64(name.as_bytes());
            Ok((pid, rid, name_hash))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn count_uploads(&self) -> Result<(u64, u64)> {
        let conn = self.conn();
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM uploads", [], |r| r.get(0))?;
        let tomb: i64 = conn.query_row(
            "SELECT COUNT(*) FROM uploads WHERE tombstoned = 1",
            [],
            |r| r.get(0),
        )?;
        Ok((total as u64, tomb as u64))
    }

    pub fn count_quarantine(&self) -> Result<u64> {
        let conn = self.conn();
        let c: i64 = conn.query_row(
            "SELECT COUNT(*) FROM quarantine_log q
             JOIN uploads u ON u.upload_id = q.upload_id
             WHERE u.tombstoned = 0",
            [],
            |r| r.get(0),
        )?;
        Ok(c as u64)
    }

    pub fn list_quarantine(
        &self,
        upload_id: Option<u32>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<QuarantineRecord>> {
        let conn = self.conn();
        let limit_i64 = limit.min(i64::MAX as usize) as i64;
        let offset_i64 = offset.min(i64::MAX as usize) as i64;
        let mut out = Vec::new();
        if let Some(uid) = upload_id {
            let mut stmt = conn.prepare(
                "SELECT id, upload_id, source_path, room_hint, reason, raw_snippet, created_at
                 FROM quarantine_log WHERE upload_id = ?1
                 ORDER BY id ASC LIMIT ?2 OFFSET ?3",
            )?;
            let rows = stmt.query_map(params![uid as i64, limit_i64, offset_i64], map_quarantine_row)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT q.id, q.upload_id, q.source_path, q.room_hint, q.reason, q.raw_snippet, q.created_at
                 FROM quarantine_log q
                 JOIN uploads u ON u.upload_id = q.upload_id
                 WHERE u.tombstoned = 0
                 ORDER BY q.id DESC LIMIT ?1 OFFSET ?2",
            )?;
            let rows = stmt.query_map(params![limit_i64, offset_i64], map_quarantine_row)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    // -------------------------------------------------------------------------
    // Aliases CRUD
    // -------------------------------------------------------------------------

    pub fn create_alias(&mut self, name: &str, members_json: &str) -> Result<AliasRecord> {
        let conn = self.conn();
        let now = now_unix_secs();
        conn.execute(
            "INSERT INTO aliases (name, members_json, created_at) VALUES (?1, ?2, ?3)",
            params![name, members_json, now],
        )?;
        let id = conn.last_insert_rowid();
        Ok(AliasRecord {
            alias_id: id,
            name: name.to_string(),
            members_json: members_json.to_string(),
            folder: String::new(),
            created_at: now,
        })
    }

    pub fn get_alias(&self, alias_id: i64) -> Result<Option<AliasRecord>> {
        let conn = self.conn();
        conn
            .query_row(
                "SELECT alias_id, name, members_json, created_at FROM aliases WHERE alias_id = ?1",
                params![alias_id],
                |r| {
                    Ok(AliasRecord {
                        alias_id: r.get(0)?,
                        name: r.get(1)?,
                        members_json: r.get(2)?,
                        folder: String::new(),
                        created_at: r.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn get_alias_by_name(&self, name: &str) -> Result<Option<AliasRecord>> {
        let conn = self.conn();
        conn
            .query_row(
                "SELECT alias_id, name, members_json, created_at FROM aliases WHERE name = ?1",
                params![name],
                |r| {
                    Ok(AliasRecord {
                        alias_id: r.get(0)?,
                        name: r.get(1)?,
                        members_json: r.get(2)?,
                        folder: String::new(),
                        created_at: r.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn list_aliases(&self) -> Result<Vec<AliasRecord>> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT alias_id, name, members_json, created_at FROM aliases ORDER BY name")?;
        let rows = stmt.query_map([], |r| {
            Ok(AliasRecord {
                alias_id: r.get(0)?,
                name: r.get(1)?,
                members_json: r.get(2)?,
                folder: String::new(),
                created_at: r.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn update_alias(&mut self, alias_id: i64, name: &str, members_json: &str) -> Result<bool> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE aliases SET name = ?1, members_json = ?2 WHERE alias_id = ?3",
            params![name, members_json, alias_id],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_alias(&mut self, alias_id: i64) -> Result<bool> {
        let conn = self.conn();
        let changed = conn
            .execute("DELETE FROM aliases WHERE alias_id = ?1", params![alias_id])?;
        Ok(changed > 0)
    }

    // -------------------------------------------------------------------------
    // Cohorts CRUD
    // -------------------------------------------------------------------------

    pub fn create_cohort(
        &mut self,
        name: &str,
        mode: &str,
        rule_json: &str,
        membership_hash: &str,
        members_json: &str,
    ) -> Result<CohortRecord> {
        self.create_cohort_in_folder(name, mode, rule_json, membership_hash, members_json, "")
    }

    pub fn create_cohort_in_folder(
        &mut self,
        name: &str,
        mode: &str,
        rule_json: &str,
        membership_hash: &str,
        members_json: &str,
        folder: &str,
    ) -> Result<CohortRecord> {
        let norm_folder = crate::config_store::normalize_folder_path(folder);
        if !norm_folder.is_empty() {
            let _ = self.create_cohort_folder(&norm_folder);
        }
        let member_count = count_json_u64_array(members_json) as i64;
        let conn = self.conn();
        let now = now_unix_secs();
        conn.execute(
            "INSERT INTO cohorts (
                name, mode, rule_json, membership_hash, members_json, member_count, folder, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                name,
                mode,
                rule_json,
                membership_hash,
                members_json,
                member_count,
                norm_folder,
                now
            ],
        )?;
        let id = conn.last_insert_rowid();
        Ok(CohortRecord {
            cohort_id: id,
            name: name.to_string(),
            mode: mode.to_string(),
            rule_json: rule_json.to_string(),
            membership_hash: membership_hash.to_string(),
            members_json: members_json.to_string(),
            folder: norm_folder,
            created_at: now,
        })
    }

    pub fn get_cohort(&self, cohort_id: i64) -> Result<Option<CohortRecord>> {
        let conn = self.conn();
        let folder_expr = if self.has_cohorts_folder_col {
            "folder"
        } else {
            "'' AS folder"
        };
        let sql = format!(
            "SELECT cohort_id, name, mode, rule_json, membership_hash, members_json, {folder_expr}, created_at
             FROM cohorts WHERE cohort_id = ?1"
        );
        conn.query_row(&sql, params![cohort_id], map_cohort_row)
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn get_cohort_by_name(&self, name: &str) -> Result<Option<CohortRecord>> {
        let conn = self.conn();
        let folder_expr = if self.has_cohorts_folder_col {
            "folder"
        } else {
            "'' AS folder"
        };
        let sql = format!(
            "SELECT cohort_id, name, mode, rule_json, membership_hash, members_json, {folder_expr}, created_at
             FROM cohorts WHERE name = ?1"
        );
        conn.query_row(&sql, params![name], map_cohort_row)
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn list_cohorts(&self) -> Result<Vec<CohortRecord>> {
        let conn = self.conn();
        let folder_expr = if self.has_cohorts_folder_col {
            "folder"
        } else {
            "'' AS folder"
        };
        let sql = format!(
            "SELECT cohort_id, name, mode, rule_json, membership_hash, members_json, {folder_expr}, created_at
             FROM cohorts ORDER BY name"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], map_cohort_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Lightweight metadata-only cohort listing (skips reading/parsing `members_json` unless needed).
    pub fn list_cohort_summaries(&self) -> Result<Vec<CohortSummaryRecord>> {
        let conn = self.conn();
        let folder_expr = if self.has_cohorts_folder_col {
            "folder"
        } else {
            "'' AS folder"
        };
        if self.has_cohorts_member_count_col {
            let sql = format!(
                "SELECT cohort_id, name, mode, rule_json, membership_hash, member_count, {folder_expr}, created_at
                 FROM cohorts ORDER BY name"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, i64>(7)?,
                ))
            })?;
            let mut out = Vec::new();
            let mut unresolved_ids = Vec::new();
            for row in rows {
                let (cohort_id, name, mode, rule_json, membership_hash, raw_cnt, folder, created_at) = row?;
                if raw_cnt < 0 {
                    unresolved_ids.push(cohort_id);
                }
                out.push(CohortSummaryRecord {
                    cohort_id,
                    name,
                    mode,
                    rule_json,
                    membership_hash,
                    member_count: raw_cnt.max(0) as usize,
                    folder,
                    created_at,
                });
            }
            if !unresolved_ids.is_empty() {
                let mut counts: HashMap<i64, usize> = HashMap::new();
                let mut stmt = conn.prepare("SELECT members_json FROM cohorts WHERE cohort_id = ?1")?;
                for cid in unresolved_ids {
                    if let Some(mj) = stmt
                        .query_row(params![cid], |r| r.get::<_, String>(0))
                        .optional()?
                    {
                        counts.insert(cid, count_json_u64_array(&mj));
                    }
                }
                for item in &mut out {
                    if let Some(&cnt) = counts.get(&item.cohort_id) {
                        item.member_count = cnt;
                    }
                }
            }
            Ok(out)
        } else {
            let sql = format!(
                "SELECT cohort_id, name, mode, rule_json, membership_hash, members_json, {folder_expr}, created_at
                 FROM cohorts ORDER BY name"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], map_cohort_row)?;
            let mut out = Vec::new();
            for row in rows {
                let rec = row?;
                out.push(CohortSummaryRecord {
                    cohort_id: rec.cohort_id,
                    name: rec.name,
                    mode: rec.mode,
                    rule_json: rec.rule_json,
                    membership_hash: rec.membership_hash,
                    member_count: count_json_u64_array(&rec.members_json),
                    folder: rec.folder,
                    created_at: rec.created_at,
                });
            }
            Ok(out)
        }
    }

    pub fn update_cohort(
        &mut self,
        cohort_id: i64,
        name: &str,
        mode: &str,
        rule_json: &str,
        membership_hash: &str,
        members_json: &str,
    ) -> Result<bool> {
        self.update_cohort_in_folder(
            cohort_id,
            name,
            mode,
            rule_json,
            membership_hash,
            members_json,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_cohort_in_folder(
        &mut self,
        cohort_id: i64,
        name: &str,
        mode: &str,
        rule_json: &str,
        membership_hash: &str,
        members_json: &str,
        folder: Option<&str>,
    ) -> Result<bool> {
        let norm_folder = folder.map(crate::config_store::normalize_folder_path);
        if let Some(ref nf) = norm_folder {
            if !nf.is_empty() {
                let _ = self.create_cohort_folder(nf);
            }
        }
        let member_count = count_json_u64_array(members_json) as i64;
        let conn = self.conn();
        let changed = if let Some(ref nf) = norm_folder {
            conn.execute(
                "UPDATE cohorts
                 SET name = ?1, mode = ?2, rule_json = ?3, membership_hash = ?4, members_json = ?5,
                     member_count = ?6, folder = ?7
                 WHERE cohort_id = ?8",
                params![name, mode, rule_json, membership_hash, members_json, member_count, nf, cohort_id],
            )?
        } else {
            conn.execute(
                "UPDATE cohorts
                 SET name = ?1, mode = ?2, rule_json = ?3, membership_hash = ?4, members_json = ?5,
                     member_count = ?6
                 WHERE cohort_id = ?7",
                params![name, mode, rule_json, membership_hash, members_json, member_count, cohort_id],
            )?
        };
        Ok(changed > 0)
    }

    pub fn delete_cohort(&mut self, cohort_id: i64) -> Result<bool> {
        let conn = self.conn();
        let changed = conn
            .execute("DELETE FROM cohorts WHERE cohort_id = ?1", params![cohort_id])?;
        Ok(changed > 0)
    }

    pub fn delete_cohorts_batch(&mut self, cohort_ids: &[i64]) -> Result<usize> {
        if cohort_ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let mut deleted = 0usize;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM cohorts WHERE cohort_id = ?1")?;
            for &cid in cohort_ids {
                deleted += stmt.execute(params![cid])?;
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    pub fn set_cohorts_folder_batch(&mut self, cohort_ids: &[i64], folder: &str) -> Result<usize> {
        if cohort_ids.is_empty() {
            return Ok(0);
        }
        let norm = crate::config_store::normalize_folder_path(folder);
        if !norm.is_empty() {
            let _ = self.create_cohort_folder(&norm);
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let mut updated = 0usize;
        {
            let mut stmt =
                tx.prepare_cached("UPDATE cohorts SET folder = ?1 WHERE cohort_id = ?2")?;
            for &cid in cohort_ids {
                updated += stmt.execute(params![norm, cid])?;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    // -------------------------------------------------------------------------
    // Player Marks CRUD
    // -------------------------------------------------------------------------

    pub fn upsert_player_mark(
        &mut self,
        room_id: u8,
        player_name: &str,
        mark: &str,
        note: &str,
    ) -> Result<PlayerMarkRecord> {
        let conn = self.conn();
        let now = now_unix_secs();
        conn.execute(
            "INSERT INTO player_marks (room_id, player_name, mark, note, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(room_id, player_name) DO UPDATE SET
                 mark = excluded.mark,
                 note = excluded.note,
                 updated_at = excluded.updated_at",
            params![room_id as i64, player_name, mark, note, now],
        )?;
        Ok(PlayerMarkRecord {
            room_id,
            player_name: player_name.to_string(),
            mark: mark.to_string(),
            note: note.to_string(),
            updated_at: now,
        })
    }

    pub fn get_player_mark(
        &self,
        room_id: u8,
        player_name: &str,
    ) -> Result<Option<PlayerMarkRecord>> {
        let conn = self.conn();
        conn
            .query_row(
                "SELECT room_id, player_name, mark, note, updated_at
                 FROM player_marks WHERE room_id = ?1 AND player_name = ?2",
                params![room_id as i64, player_name],
                map_mark_row,
            )
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn list_player_marks(&self, room_id: Option<u8>) -> Result<Vec<PlayerMarkRecord>> {
        let conn = self.conn();
        let mut out = Vec::new();
        if let Some(rid) = room_id {
            let mut stmt = conn.prepare(
                "SELECT room_id, player_name, mark, note, updated_at
                 FROM player_marks WHERE room_id = ?1 ORDER BY updated_at DESC",
            )?;
            let rows = stmt.query_map(params![rid as i64], map_mark_row)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT room_id, player_name, mark, note, updated_at
                 FROM player_marks ORDER BY updated_at DESC",
            )?;
            let rows = stmt.query_map([], map_mark_row)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn player_mark_ci_fallback_allowed(&self, room_id: u8, name: &str) -> Result<bool> {
        if !name.is_ascii() {
            return Ok(false);
        }
        let conn = self.conn();
        let (ci_count, exact_exists): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(MAX(CASE WHEN name = ?1 THEN 1 ELSE 0 END), 0)
             FROM players WHERE name = ?1 COLLATE NOCASE AND room_id = ?2",
            params![name, room_id as i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(exact_exists == 0 && ci_count <= 1)
    }

    pub fn get_player_marks_for_players(
        &self,
        pairs: &[(u8, String)],
    ) -> Result<Vec<PlayerMarkRecord>> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let mut unique: Vec<(u8, &str)> = Vec::with_capacity(pairs.len());
        let mut seen: HashSet<(u8, &str)> = HashSet::with_capacity(pairs.len());
        for (rid, name) in pairs {
            if seen.insert((*rid, name.as_str())) {
                unique.push((*rid, name.as_str()));
            }
        }
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT room_id, player_name, mark, note, updated_at
             FROM player_marks WHERE room_id = ?1 AND player_name = ?2",
        )?;
        let mut out = Vec::new();
        for (rid, name) in unique {
            if let Some(rec) = stmt
                .query_row(params![rid as i64, name], map_mark_row)
                .optional()?
            {
                out.push(rec);
            }
        }
        Ok(out)
    }

    pub fn delete_player_mark(&mut self, room_id: u8, player_name: &str) -> Result<bool> {
        let conn = self.conn();
        let changed = conn.execute(
            "DELETE FROM player_marks WHERE room_id = ?1 AND player_name = ?2",
            params![room_id as i64, player_name],
        )?;
        Ok(changed > 0)
    }

    // -------------------------------------------------------------------------
    // Hand Bookmarks (Starred Hands) CRUD
    // -------------------------------------------------------------------------

    pub fn list_hand_bookmark_folders(&self) -> Result<Vec<(HandBookmarkFolderRecord, usize)>> {
        if !self.has_hand_bookmark_folders_table {
            return Ok(Vec::new());
        }
        let conn = self.conn();
        let sql = if self.has_hand_bookmarks_table && self.has_hand_bookmarks_folder_col {
            "SELECT f.folder_id, f.name, f.color, f.sort_order, f.created_at, f.updated_at,
                    COALESCE((SELECT COUNT(*) FROM hand_bookmarks b WHERE b.folder_id = f.folder_id), 0) AS cnt
             FROM hand_bookmark_folders f
             ORDER BY f.sort_order ASC, LOWER(f.name) ASC, f.folder_id ASC"
        } else {
            "SELECT f.folder_id, f.name, f.color, f.sort_order, f.created_at, f.updated_at, 0 AS cnt
             FROM hand_bookmark_folders f
             ORDER BY f.sort_order ASC, LOWER(f.name) ASC, f.folder_id ASC"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            let rec = map_hand_bookmark_folder_row(r)?;
            let count = r.get::<_, i64>(6)?.max(0) as usize;
            Ok((rec, count))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_hand_bookmark_folder(&self, folder_id: i64) -> Result<Option<HandBookmarkFolderRecord>> {
        if !self.has_hand_bookmark_folders_table {
            return Ok(None);
        }
        let conn = self.conn();
        conn.query_row(
            "SELECT folder_id, name, color, sort_order, created_at, updated_at
             FROM hand_bookmark_folders WHERE folder_id = ?1",
            params![folder_id],
            map_hand_bookmark_folder_row,
        )
        .optional()
        .map_err(StorageError::Sqlite)
    }

    pub fn create_hand_bookmark_folder(
        &mut self,
        name: &str,
        color: &str,
    ) -> Result<HandBookmarkFolderRecord> {
        let trimmed: String = name.trim().chars().take(120).collect();
        if trimmed.is_empty() {
            return Err(StorageError::InvalidIndex(
                "starred hand folder name cannot be empty".into(),
            ));
        }
        let target_lc = trimmed.to_lowercase();
        let existing_dup = self
            .list_hand_bookmark_folders()?
            .into_iter()
            .any(|(f, _)| f.name.trim().to_lowercase() == target_lc);
        if existing_dup {
            return Err(StorageError::InvalidIndex(
                "starred hand folder already exists".into(),
            ));
        }
        let color_trimmed: String = color.trim().chars().take(32).collect();
        let now = now_unix_secs();
        let folder_id = {
            let conn = self.conn();
            let next_order: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM hand_bookmark_folders",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            conn.execute(
                "INSERT INTO hand_bookmark_folders (name, color, sort_order, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?4)",
                params![trimmed, color_trimmed, next_order, now],
            )?;
            conn.last_insert_rowid()
        };
        self.get_hand_bookmark_folder(folder_id)?
            .ok_or_else(|| StorageError::Sqlite(rusqlite::Error::QueryReturnedNoRows))
    }

    pub fn rename_hand_bookmark_folder(
        &mut self,
        folder_id: i64,
        name: &str,
        color: Option<&str>,
    ) -> Result<Option<HandBookmarkFolderRecord>> {
        if !self.has_hand_bookmark_folders_table {
            return Ok(None);
        }
        let trimmed: String = name.trim().chars().take(120).collect();
        if trimmed.is_empty() {
            return Err(StorageError::InvalidIndex(
                "starred hand folder name cannot be empty".into(),
            ));
        }
        let target_lc = trimmed.to_lowercase();
        let existing_dup = self
            .list_hand_bookmark_folders()?
            .into_iter()
            .any(|(f, _)| f.folder_id != folder_id && f.name.trim().to_lowercase() == target_lc);
        if existing_dup {
            return Err(StorageError::InvalidIndex(
                "starred hand folder already exists".into(),
            ));
        }
        let now = now_unix_secs();
        let update_color = color.is_some();
        let color_val: String = color.unwrap_or("").trim().chars().take(32).collect();
        let changed = {
            let conn = self.conn();
            conn.execute(
                "UPDATE hand_bookmark_folders
                 SET name = ?2,
                     color = CASE WHEN ?3 THEN ?4 ELSE color END,
                     updated_at = ?5
                 WHERE folder_id = ?1",
                params![folder_id, trimmed, update_color, color_val, now],
            )?
        };
        if changed == 0 {
            return Ok(None);
        }
        self.get_hand_bookmark_folder(folder_id)
    }

    pub fn delete_hand_bookmark_folder(&mut self, folder_id: i64) -> Result<bool> {
        if !self.has_hand_bookmark_folders_table {
            return Ok(false);
        }
        let now = now_unix_secs();
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        // CRITICAL: Never delete starred hands when deleting a folder; move them to Unfiled (NULL) first.
        if self.has_hand_bookmarks_table && self.has_hand_bookmarks_folder_col {
            tx.execute(
                "UPDATE hand_bookmarks SET folder_id = NULL, updated_at = ?2 WHERE folder_id = ?1",
                params![folder_id, now],
            )?;
        }
        let deleted = tx.execute(
            "DELETE FROM hand_bookmark_folders WHERE folder_id = ?1",
            params![folder_id],
        )?;
        tx.commit()?;
        Ok(deleted > 0)
    }

    pub fn move_hand_bookmarks_to_folder(
        &mut self,
        hand_uids: &[u64],
        folder_id: Option<i64>,
    ) -> Result<usize> {
        if hand_uids.is_empty() || !self.has_hand_bookmarks_table {
            return Ok(0);
        }
        if let Some(fid) = folder_id {
            if self.get_hand_bookmark_folder(fid)?.is_none() {
                return Err(StorageError::NotFound(format!(
                    "starred folder {fid} not found"
                )));
            }
        }
        let now = now_unix_secs();
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let mut total = 0usize;
        {
            let mut stmt = tx.prepare(
                "UPDATE hand_bookmarks SET folder_id = ?1, updated_at = ?2 WHERE hand_uid = ?3",
            )?;
            for &uid in hand_uids {
                total += stmt.execute(params![folder_id, now, uid as i64])?;
            }
        }
        tx.commit()?;
        Ok(total)
    }

    pub fn upsert_hand_bookmark(
        &mut self,
        hand_uid: u64,
        target_player_id: Option<u64>,
        note: Option<&str>,
        folder_id: Option<Option<i64>>,
    ) -> Result<HandBookmarkRecord> {
        self.upsert_hand_bookmark_with_dedup(hand_uid, 0, target_player_id, note, folder_id)
    }

    pub fn upsert_hand_bookmark_with_dedup(
        &mut self,
        hand_uid: u64,
        dedup_key: u64,
        target_player_id: Option<u64>,
        note: Option<&str>,
        folder_id: Option<Option<i64>>,
    ) -> Result<HandBookmarkRecord> {
        if let Some(Some(fid)) = folder_id {
            if self.get_hand_bookmark_folder(fid)?.is_none() {
                return Err(StorageError::NotFound(format!(
                    "starred folder {fid} not found"
                )));
            }
        }
        let now = now_unix_secs();
        let has_note = note.is_some();
        let note_val = note.unwrap_or("");
        let update_folder = folder_id.is_some();
        let folder_val = folder_id.flatten();
        {
            let conn = self.conn();
            if self.has_hand_bookmarks_dedup_col {
                conn.execute(
                    "INSERT INTO hand_bookmarks (hand_uid, target_player_id, note, folder_id, dedup_key, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?6, ?8, ?4, ?4)
                     ON CONFLICT(hand_uid) DO UPDATE SET
                         target_player_id = COALESCE(excluded.target_player_id, hand_bookmarks.target_player_id),
                         note = CASE WHEN ?5 THEN excluded.note ELSE hand_bookmarks.note END,
                         folder_id = CASE WHEN ?7 THEN excluded.folder_id ELSE hand_bookmarks.folder_id END,
                         dedup_key = CASE WHEN excluded.dedup_key != 0 THEN excluded.dedup_key ELSE hand_bookmarks.dedup_key END,
                         updated_at = excluded.updated_at",
                    params![
                        hand_uid as i64,
                        target_player_id.map(|p| p as i64),
                        note_val,
                        now,
                        has_note,
                        folder_val,
                        update_folder,
                        dedup_key as i64,
                    ],
                )?;
            } else {
                conn.execute(
                    "INSERT INTO hand_bookmarks (hand_uid, target_player_id, note, folder_id, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?6, ?4, ?4)
                     ON CONFLICT(hand_uid) DO UPDATE SET
                         target_player_id = COALESCE(excluded.target_player_id, hand_bookmarks.target_player_id),
                         note = CASE WHEN ?5 THEN excluded.note ELSE hand_bookmarks.note END,
                         folder_id = CASE WHEN ?7 THEN excluded.folder_id ELSE hand_bookmarks.folder_id END,
                         updated_at = excluded.updated_at",
                    params![
                        hand_uid as i64,
                        target_player_id.map(|p| p as i64),
                        note_val,
                        now,
                        has_note,
                        folder_val,
                        update_folder,
                    ],
                )?;
            }
        }
        self.get_hand_bookmark(hand_uid)?
            .ok_or_else(|| StorageError::Sqlite(rusqlite::Error::QueryReturnedNoRows))
    }

    pub fn has_hand_bookmarks_with_dedup(&self) -> Result<bool> {
        if !self.has_hand_bookmarks_table || !self.has_hand_bookmarks_dedup_col {
            return Ok(false);
        }
        let has: i64 = self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM hand_bookmarks WHERE dedup_key != 0 LIMIT 1)",
            [],
            |r| r.get(0),
        )?;
        Ok(has != 0)
    }

    pub fn list_hand_bookmark_uids_missing_dedup(&self) -> Result<Vec<u64>> {
        if !self.has_hand_bookmarks_table || !self.has_hand_bookmarks_dedup_col {
            return Ok(Vec::new());
        }
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT hand_uid FROM hand_bookmarks WHERE dedup_key = 0")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?.max(0) as u64);
        }
        Ok(out)
    }

    pub fn backfill_hand_bookmarks_dedup(&mut self, pairs: &[(u64, u64)]) -> Result<usize> {
        if pairs.is_empty() || !self.has_hand_bookmarks_table || !self.has_hand_bookmarks_dedup_col {
            return Ok(0);
        }
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let mut updated = 0usize;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE hand_bookmarks SET dedup_key = ?2 WHERE hand_uid = ?1 AND dedup_key = 0",
            )?;
            for &(hand_uid, dedup_key) in pairs {
                if dedup_key != 0 {
                    updated += stmt.execute(params![hand_uid as i64, dedup_key as i64])?;
                }
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Rebind bookmarked hands after upload rollback + re-import by matching `dedup_key`
    /// to newly assigned `(dedup_key, new_hand_uid)` pairs in O(1) memory HashMap lookup.
    pub fn rebind_hand_bookmarks_by_dedup(&mut self, entries: &[(u64, u64)]) -> Result<usize> {
        if entries.is_empty()
            || !self.has_hand_bookmarks_table
            || !self.has_hand_bookmarks_dedup_col
        {
            return Ok(0);
        }
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let (mut existing_uids, mut by_dedup) = {
            let mut stmt = tx.prepare("SELECT hand_uid, dedup_key FROM hand_bookmarks")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
            let mut uids = std::collections::HashSet::new();
            let mut map: std::collections::HashMap<u64, Vec<u64>> =
                std::collections::HashMap::new();
            for row in rows {
                let (uid_i, dk_i) = row?;
                let uid = uid_i.max(0) as u64;
                let dk = dk_i as u64;
                uids.insert(uid);
                if dk != 0 {
                    map.entry(dk).or_default().push(uid);
                }
            }
            (uids, map)
        };
        if by_dedup.is_empty() {
            return Ok(0);
        }

        let mut rebound = 0usize;
        {
            let mut rebind_stmt = tx.prepare_cached(
                "UPDATE hand_bookmarks SET hand_uid = ?1 WHERE hand_uid = ?2",
            )?;
            let mut merge_stmt = tx.prepare_cached(
                "UPDATE hand_bookmarks AS target
                 SET note = CASE WHEN target.note = '' THEN src.note ELSE target.note END,
                     target_player_id = COALESCE(target.target_player_id, src.target_player_id),
                     folder_id = COALESCE(target.folder_id, src.folder_id),
                     updated_at = MAX(target.updated_at, src.updated_at)
                 FROM hand_bookmarks AS src
                 WHERE target.hand_uid = ?1 AND src.hand_uid = ?2",
            )?;
            let mut delete_stmt =
                tx.prepare_cached("DELETE FROM hand_bookmarks WHERE hand_uid = ?1")?;

            for &(dk, new_uid) in entries {
                if dk == 0 || new_uid == 0 {
                    continue;
                }
                let Some(old_uids) = by_dedup.remove(&dk) else {
                    continue;
                };
                for old_uid in old_uids {
                    if old_uid == new_uid {
                        continue;
                    }
                    if existing_uids.insert(new_uid) {
                        rebind_stmt.execute(params![new_uid as i64, old_uid as i64])?;
                        existing_uids.remove(&old_uid);
                        rebound += 1;
                    } else {
                        merge_stmt.execute(params![new_uid as i64, old_uid as i64])?;
                        delete_stmt.execute(params![old_uid as i64])?;
                        existing_uids.remove(&old_uid);
                        rebound += 1;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(rebound)
    }

    pub fn get_hand_bookmark(&self, hand_uid: u64) -> Result<Option<HandBookmarkRecord>> {
        if !self.has_hand_bookmarks_table {
            return Ok(None);
        }
        let conn = self.conn();
        let sql = match (
            self.has_hand_bookmarks_folder_col,
            self.has_hand_bookmarks_dedup_col,
        ) {
            (true, true) => {
                "SELECT hand_uid, target_player_id, note, folder_id, created_at, updated_at, dedup_key
                 FROM hand_bookmarks WHERE hand_uid = ?1"
            }
            (true, false) => {
                "SELECT hand_uid, target_player_id, note, folder_id, created_at, updated_at, 0 AS dedup_key
                 FROM hand_bookmarks WHERE hand_uid = ?1"
            }
            (false, true) => {
                "SELECT hand_uid, target_player_id, note, NULL AS folder_id, created_at, updated_at, dedup_key
                 FROM hand_bookmarks WHERE hand_uid = ?1"
            }
            (false, false) => {
                "SELECT hand_uid, target_player_id, note, NULL AS folder_id, created_at, updated_at, 0 AS dedup_key
                 FROM hand_bookmarks WHERE hand_uid = ?1"
            }
        };
        conn.query_row(sql, params![hand_uid as i64], map_hand_bookmark_row)
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn list_hand_bookmarks(&self) -> Result<Vec<HandBookmarkRecord>> {
        if !self.has_hand_bookmarks_table {
            return Ok(Vec::new());
        }
        let conn = self.conn();
        let sql = match (
            self.has_hand_bookmarks_folder_col,
            self.has_hand_bookmarks_dedup_col,
        ) {
            (true, true) => {
                "SELECT hand_uid, target_player_id, note, folder_id, created_at, updated_at, dedup_key
                 FROM hand_bookmarks
                 ORDER BY created_at DESC, hand_uid DESC"
            }
            (true, false) => {
                "SELECT hand_uid, target_player_id, note, folder_id, created_at, updated_at, 0 AS dedup_key
                 FROM hand_bookmarks
                 ORDER BY created_at DESC, hand_uid DESC"
            }
            (false, true) => {
                "SELECT hand_uid, target_player_id, note, NULL AS folder_id, created_at, updated_at, dedup_key
                 FROM hand_bookmarks
                 ORDER BY created_at DESC, hand_uid DESC"
            }
            (false, false) => {
                "SELECT hand_uid, target_player_id, note, NULL AS folder_id, created_at, updated_at, 0 AS dedup_key
                 FROM hand_bookmarks
                 ORDER BY created_at DESC, hand_uid DESC"
            }
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], map_hand_bookmark_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn delete_hand_bookmark(&mut self, hand_uid: u64) -> Result<bool> {
        if !self.has_hand_bookmarks_table {
            return Ok(false);
        }
        let conn = self.conn();
        let changed = conn.execute(
            "DELETE FROM hand_bookmarks WHERE hand_uid = ?1",
            params![hand_uid as i64],
        )?;
        Ok(changed > 0)
    }

    pub fn clear_hand_bookmarks(&mut self) -> Result<usize> {
        if !self.has_hand_bookmarks_table {
            return Ok(0);
        }
        let conn = self.conn();
        let changed = conn.execute("DELETE FROM hand_bookmarks", [])?;
        Ok(changed)
    }

    // -------------------------------------------------------------------------
    // Tournament Summaries CRUD (GG Spin&Gold .txt / iPoker XML / PS winner)
    // -------------------------------------------------------------------------

    pub fn upsert_tournament_summaries(
        &mut self,
        rows: &[TournamentSummaryRecord],
    ) -> Result<usize> {
        if rows.is_empty() || !self.has_tournament_summaries_table {
            return Ok(0);
        }
        let now = now_unix_secs();
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let mut count = 0usize;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO tournament_summaries (
                     room_id, tournament_hash, tournament_id, title, format_code,
                     buyin_cents, rake_cents, buyin_currency, players_count,
                     total_prize_pool_cents, multiplier_x100, hero_name, hero_place,
                     hero_prize_cents, started_at_ts, updated_at
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                 ON CONFLICT(room_id, tournament_hash) DO UPDATE SET
                     tournament_id = CASE WHEN excluded.tournament_id != '' THEN excluded.tournament_id ELSE tournament_summaries.tournament_id END,
                     title = CASE WHEN excluded.title != '' THEN excluded.title ELSE tournament_summaries.title END,
                     format_code = COALESCE(excluded.format_code, tournament_summaries.format_code),
                     buyin_cents = COALESCE(excluded.buyin_cents, tournament_summaries.buyin_cents),
                     rake_cents = COALESCE(excluded.rake_cents, tournament_summaries.rake_cents),
                     buyin_currency = CASE WHEN excluded.buyin_currency != 0 THEN excluded.buyin_currency ELSE tournament_summaries.buyin_currency END,
                     players_count = COALESCE(excluded.players_count, tournament_summaries.players_count),
                     total_prize_pool_cents = CASE
                         WHEN excluded.total_prize_pool_cents IS NOT NULL
                          AND (tournament_summaries.total_prize_pool_cents IS NULL OR excluded.total_prize_pool_cents > tournament_summaries.total_prize_pool_cents)
                         THEN excluded.total_prize_pool_cents
                         ELSE tournament_summaries.total_prize_pool_cents
                     END,
                     multiplier_x100 = CASE
                         WHEN excluded.multiplier_x100 IS NOT NULL
                          AND (tournament_summaries.multiplier_x100 IS NULL OR excluded.multiplier_x100 > tournament_summaries.multiplier_x100)
                         THEN excluded.multiplier_x100
                         ELSE tournament_summaries.multiplier_x100
                     END,
                     hero_name = CASE WHEN excluded.hero_name != '' THEN excluded.hero_name ELSE tournament_summaries.hero_name END,
                     hero_place = COALESCE(excluded.hero_place, tournament_summaries.hero_place),
                     hero_prize_cents = COALESCE(excluded.hero_prize_cents, tournament_summaries.hero_prize_cents),
                     started_at_ts = COALESCE(excluded.started_at_ts, tournament_summaries.started_at_ts),
                     updated_at = excluded.updated_at",
            )?;
            for r in rows {
                if r.tournament_hash == 0 {
                    continue;
                }
                count += stmt.execute(params![
                    r.room_id as i64,
                    r.tournament_hash as i64,
                    r.tournament_id,
                    r.title,
                    r.format_code.map(|v| v as i64),
                    r.buyin_cents.map(|v| v as i64),
                    r.rake_cents.map(|v| v as i64),
                    r.buyin_currency as i64,
                    r.players_count.map(|v| v as i64),
                    r.total_prize_pool_cents.map(|v| v as i64),
                    r.multiplier_x100.map(|v| v as i64),
                    r.hero_name,
                    r.hero_place.map(|v| v as i64),
                    r.hero_prize_cents.map(|v| v as i64),
                    r.started_at_ts,
                    if r.updated_at > 0 { r.updated_at } else { now },
                ])?;
            }
        }
        tx.commit()?;
        Ok(count)
    }

    pub fn list_tournament_summaries(&self) -> Result<Vec<TournamentSummaryRecord>> {
        if !self.has_tournament_summaries_table {
            return Ok(Vec::new());
        }
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT room_id, tournament_hash, tournament_id, title, format_code,
                    buyin_cents, rake_cents, buyin_currency, players_count,
                    total_prize_pool_cents, multiplier_x100, hero_name, hero_place,
                    hero_prize_cents, started_at_ts, updated_at
             FROM tournament_summaries
             ORDER BY COALESCE(started_at_ts, 0) DESC, tournament_hash DESC",
        )?;
        let rows = stmt.query_map([], map_tournament_summary_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_tournament_summaries_map(
        &self,
    ) -> Result<HashMap<(u8, u64), TournamentSummaryRecord>> {
        let rows = self.list_tournament_summaries()?;
        let mut out = HashMap::with_capacity(rows.len());
        for r in rows {
            out.insert((r.room_id, r.tournament_hash), r);
        }
        Ok(out)
    }

    // -------------------------------------------------------------------------
    // Popups CRUD
    // -------------------------------------------------------------------------

    pub fn create_popup(
        &mut self,
        name: &str,
        source: &str,
        layout_json: &str,
        theme_json: &str,
    ) -> Result<PopupRecord> {
        let conn = self.conn();
        let now = now_unix_secs();
        conn.execute(
            "INSERT INTO popups (name, source, layout_json, theme_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![name, source, layout_json, theme_json, now, now],
        )?;
        let id = conn.last_insert_rowid();
        Ok(PopupRecord {
            popup_id: id,
            name: name.to_string(),
            source: source.to_string(),
            layout_json: layout_json.to_string(),
            theme_json: theme_json.to_string(),
            created_at: now,
            updated_at: now,
        })
    }

    pub fn upsert_popup(
        &mut self,
        name: &str,
        source: &str,
        layout_json: &str,
        theme_json: &str,
    ) -> Result<PopupRecord> {
        let now = now_unix_secs();
        {
            let conn = self.conn();
            conn.execute(
            "INSERT INTO popups (name, source, layout_json, theme_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(name) DO UPDATE SET
                 source = excluded.source,
                 layout_json = excluded.layout_json,
                 theme_json = excluded.theme_json,
                 updated_at = excluded.updated_at",
                params![name, source, layout_json, theme_json, now, now],
            )?;
        }
        self.get_popup_by_name(name)?
            .ok_or_else(|| StorageError::NotFound(format!("popup '{name}'")))
    }

    pub fn get_popup(&self, popup_id: i64) -> Result<Option<PopupRecord>> {
        let conn = self.conn();
        conn
            .query_row(
                "SELECT popup_id, name, source, layout_json, theme_json, created_at, updated_at
                 FROM popups WHERE popup_id = ?1",
                params![popup_id],
                map_popup_row,
            )
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn get_popup_by_name(&self, name: &str) -> Result<Option<PopupRecord>> {
        let conn = self.conn();
        conn
            .query_row(
                "SELECT popup_id, name, source, layout_json, theme_json, created_at, updated_at
                 FROM popups WHERE name = ?1",
                params![name],
                map_popup_row,
            )
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn list_popups(&self) -> Result<Vec<PopupRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT popup_id, name, source, layout_json, theme_json, created_at, updated_at
             FROM popups ORDER BY updated_at DESC, name ASC",
        )?;
        let rows = stmt.query_map([], map_popup_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn update_popup(
        &mut self,
        popup_id: i64,
        name: &str,
        source: &str,
        layout_json: &str,
        theme_json: &str,
    ) -> Result<bool> {
        let conn = self.conn();
        let now = now_unix_secs();
        let changed = conn.execute(
            "UPDATE popups
             SET name = ?1, source = ?2, layout_json = ?3, theme_json = ?4, updated_at = ?5
             WHERE popup_id = ?6",
            params![name, source, layout_json, theme_json, now, popup_id],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_popup(&mut self, popup_id: i64) -> Result<bool> {
        let conn = self.conn();
        let changed = conn
            .execute("DELETE FROM popups WHERE popup_id = ?1", params![popup_id])?;
        Ok(changed > 0)
    }

    // -------------------------------------------------------------------------
    // Research Runs & Nested Folders CRUD
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn create_research_run(
        &self,
        title: &str,
        kind: &str,
        script_path: &str,
        script_hash: &str,
        params_json: &str,
        payload_json: &str,
    ) -> Result<ResearchRunRecord> {
        self.create_research_run_in_folder(
            title,
            kind,
            script_path,
            script_hash,
            params_json,
            payload_json,
            "",
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_research_run_in_folder(
        &self,
        title: &str,
        kind: &str,
        script_path: &str,
        script_hash: &str,
        params_json: &str,
        payload_json: &str,
        folder: &str,
    ) -> Result<ResearchRunRecord> {
        let norm_folder = crate::config_store::normalize_folder_path(folder);
        if !norm_folder.is_empty() {
            let _ = self.create_research_run_folder(&norm_folder);
        }
        let conn = self.conn();
        let now = now_unix_secs();
        conn.execute(
            "INSERT INTO research_runs (
                title, kind, script_path, script_hash, params_json, payload_json, folder, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                title,
                kind,
                script_path,
                script_hash,
                params_json,
                payload_json,
                norm_folder,
                now
            ],
        )?;
        let id = conn.last_insert_rowid();
        Ok(ResearchRunRecord {
            run_id: id,
            title: title.to_string(),
            kind: kind.to_string(),
            script_path: script_path.to_string(),
            script_hash: script_hash.to_string(),
            params_json: params_json.to_string(),
            payload_json: payload_json.to_string(),
            folder: norm_folder,
            created_at: now,
        })
    }

    pub fn get_research_run(&self, run_id: i64) -> Result<Option<ResearchRunRecord>> {
        let conn = self.conn();
        if self.has_research_folder_col {
            conn.query_row(
                "SELECT run_id, title, kind, script_path, script_hash, params_json, payload_json, folder, created_at
                 FROM research_runs WHERE run_id = ?1",
                params![run_id],
                map_research_row,
            )
            .optional()
            .map_err(StorageError::Sqlite)
        } else {
            conn.query_row(
                "SELECT run_id, title, kind, script_path, script_hash, params_json, payload_json, '' AS folder, created_at
                 FROM research_runs WHERE run_id = ?1",
                params![run_id],
                map_research_row,
            )
            .optional()
            .map_err(StorageError::Sqlite)
        }
    }

    fn list_research_runs_inner(
        &self,
        kind: Option<&str>,
        limit: usize,
        offset: usize,
        include_payload: bool,
    ) -> Result<Vec<ResearchRunRecord>> {
        let conn = self.conn();
        let limit_i64 = limit.min(i64::MAX as usize) as i64;
        let offset_i64 = offset.min(i64::MAX as usize) as i64;
        let payload_expr = if include_payload {
            "payload_json"
        } else {
            "'' AS payload_json"
        };
        let folder_expr = if self.has_research_folder_col {
            "folder"
        } else {
            "'' AS folder"
        };
        let mut out = Vec::new();
        if let Some(k) = kind {
            let sql = format!(
                "SELECT run_id, title, kind, script_path, script_hash, params_json, {payload_expr}, {folder_expr}, created_at
                 FROM research_runs WHERE kind = ?1
                 ORDER BY created_at DESC, run_id DESC LIMIT ?2 OFFSET ?3"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![k, limit_i64, offset_i64], map_research_row)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let sql = format!(
                "SELECT run_id, title, kind, script_path, script_hash, params_json, {payload_expr}, {folder_expr}, created_at
                 FROM research_runs
                 ORDER BY created_at DESC, run_id DESC LIMIT ?1 OFFSET ?2"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![limit_i64, offset_i64], map_research_row)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn list_research_runs(
        &self,
        kind: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<ResearchRunRecord>> {
        self.list_research_runs_inner(kind, limit, offset, true)
    }

    /// List research run metadata without deserializing large `payload_json` blobs from SQLite.
    pub fn list_research_run_summaries(
        &self,
        kind: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<ResearchRunRecord>> {
        self.list_research_runs_inner(kind, limit, offset, false)
    }

    pub fn update_research_run(
        &self,
        run_id: i64,
        title: &str,
        params_json: &str,
        payload_json: &str,
    ) -> Result<bool> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE research_runs SET title = ?1, params_json = ?2, payload_json = ?3 WHERE run_id = ?4",
            params![title, params_json, payload_json, run_id],
        )?;
        Ok(changed > 0)
    }

    pub fn set_research_run_folder(&self, run_id: i64, folder: &str) -> Result<bool> {
        let norm = crate::config_store::normalize_folder_path(folder);
        if !norm.is_empty() {
            let _ = self.create_research_run_folder(&norm);
        }
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE research_runs SET folder = ?1 WHERE run_id = ?2",
            params![norm, run_id],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_research_run(&self, run_id: i64) -> Result<bool> {
        let conn = self.conn();
        let changed = conn.execute(
            "DELETE FROM research_runs WHERE run_id = ?1",
            params![run_id],
        )?;
        Ok(changed > 0)
    }

    fn read_db_setting_conn(&self, conn: &Connection, key: &str) -> Result<Option<String>> {
        if !self.has_db_settings_table {
            return Ok(None);
        }
        conn.query_row(
            "SELECT value FROM db_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(StorageError::Sqlite)
    }

    fn write_db_setting_conn(&self, conn: &Connection, key: &str, val: &str) -> Result<()> {
        let now = now_unix_secs();
        conn.execute(
            "INSERT INTO db_settings (key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![key, val, now],
        )?;
        Ok(())
    }

    pub fn get_db_setting(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn();
        self.read_db_setting_conn(&conn, key)
    }

    pub fn set_db_setting(&self, key: &str, val: &str) -> Result<()> {
        let conn = self.conn();
        self.write_db_setting_conn(&conn, key, val)
    }

    pub fn get_summary_generation(&self) -> Result<Option<u64>> {
        Ok(self
            .get_db_setting(SETTING_SUMMARY_MANIFEST_GEN)?
            .and_then(|s| s.trim().parse::<u64>().ok()))
    }

    pub fn set_summary_generation(&self, generation: u64) -> Result<()> {
        if !self.has_db_settings_table {
            return Ok(());
        }
        self.set_db_setting(SETTING_SUMMARY_MANIFEST_GEN, &generation.to_string())
    }

    fn write_summary_generation_tx(&self, tx: &Connection, generation: u64) -> Result<()> {
        if !self.has_db_settings_table {
            return Ok(());
        }
        self.write_db_setting_conn(tx, SETTING_SUMMARY_MANIFEST_GEN, &generation.to_string())
    }

    pub(crate) fn parse_ev_overlay_committed_setting(
        raw: &str,
        path: &Path,
    ) -> Result<(u64, u64)> {
        let trimmed = raw.trim();
        let mut it = trimmed.split(':');
        let (Some(g_str), Some(c_str), None) = (it.next(), it.next(), it.next()) else {
            return Err(StorageError::Corrupt {
                path: path.to_path_buf(),
                detail: format!("malformed {} setting: {:?}", SETTING_EV_OVERLAY_COMMITTED, raw),
            });
        };
        let Ok(manifest_gen) = g_str.parse::<u64>() else {
            return Err(StorageError::Corrupt {
                path: path.to_path_buf(),
                detail: format!("malformed {} setting: {:?}", SETTING_EV_OVERLAY_COMMITTED, raw),
            });
        };
        let Ok(cnt) = c_str.parse::<u64>() else {
            return Err(StorageError::Corrupt {
                path: path.to_path_buf(),
                detail: format!("malformed {} setting: {:?}", SETTING_EV_OVERLAY_COMMITTED, raw),
            });
        };
        Ok((manifest_gen, cnt))
    }

    pub fn get_ev_overlay_committed_for_gen(&self) -> Result<Option<(u64, u64)>> {
        let Some(raw) = self.get_db_setting(SETTING_EV_OVERLAY_COMMITTED)? else {
            return Ok(None);
        };
        Self::parse_ev_overlay_committed_setting(&raw, Path::new("meta.sqlite")).map(Some)
    }

    pub(crate) fn debug_drop_player_summary_for_test(&self) -> Result<()> {
        let conn = self.conn();
        conn.execute("DROP TABLE IF EXISTS player_summary", [])?;
        drop(conn);
        self.invalidate_player_summary_count();
        Ok(())
    }

    pub(crate) fn debug_drop_players_for_test(&self) -> Result<()> {
        let conn = self.conn();
        conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
        let drop_res = conn.execute("DROP TABLE IF EXISTS players", []);
        let fk_res = conn.execute_batch("PRAGMA foreign_keys = ON;");
        drop_res?;
        fk_res?;
        Ok(())
    }

    pub(crate) fn get_summary_dirty_flag(&self) -> Result<bool> {
        if !self.has_db_settings_table {
            return Ok(false);
        }
        Ok(self
            .get_db_setting(SETTING_SUMMARY_DIRTY)?
            .is_some_and(|v| v.trim() == "1"))
    }

    pub(crate) fn set_summary_dirty_flag(&mut self, dirty: bool) -> Result<()> {
        if !self.has_db_settings_table {
            return Ok(());
        }
        if dirty {
            self.set_db_setting(SETTING_SUMMARY_DIRTY, "1")
        } else {
            let conn = self.conn();
            conn.execute(
                "DELETE FROM db_settings WHERE key = ?1",
                params![SETTING_SUMMARY_DIRTY],
            )?;
            Ok(())
        }
    }

    pub(crate) fn set_ev_overlay_committed_for_gen(&self, manifest_gen: u64, cnt: u64) -> Result<()> {
        if !self.has_db_settings_table {
            return Ok(());
        }
        self.set_db_setting(SETTING_EV_OVERLAY_COMMITTED, &format!("{manifest_gen}:{cnt}"))
    }

    /// Atomically commit EV-backfill summary deltas (checking surviving hand counts), any unapplied-summary
    /// dirty latch, and `SETTING_EV_OVERLAY_COMMITTED` in a single SQLite WAL transaction.
    /// Returns `true` when any surviving EV check failed to match a `player_summary` row with `>= min_hands`.
    pub(crate) fn apply_summary_deltas_and_ev_count(
        &mut self,
        ev_checks: &[(u64, PlayerSummaryDelta, u64)],
        manifest_gen: u64,
        ev_committed_cnt: u64,
        mark_summary_dirty: bool,
    ) -> Result<bool> {
        if ev_checks.is_empty() && !mark_summary_dirty && !self.has_db_settings_table {
            return Ok(false);
        }
        let mut had_unapplied = false;
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            if !ev_checks.is_empty() {
                let unapplied = apply_ev_adjustments_with_min_hands_tx(&tx, ev_checks)?;
                had_unapplied = !unapplied.is_empty();
            }
            if self.has_db_settings_table {
                if mark_summary_dirty || had_unapplied {
                    self.write_db_setting_conn(&tx, SETTING_SUMMARY_DIRTY, "1")?;
                }
                self.write_db_setting_conn(
                    &tx,
                    SETTING_EV_OVERLAY_COMMITTED,
                    &format!("{manifest_gen}:{ev_committed_cnt}"),
                )?;
            }
            tx.commit()?;
        }
        if !ev_checks.is_empty() {
            self.invalidate_player_summary_count();
        }
        Ok(had_unapplied)
    }

    fn list_db_folders_for(
        &self,
        setting_key: &str,
        table: &str,
        has_col: bool,
    ) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut set = std::collections::BTreeSet::new();
        if let Some(raw) = self.read_db_setting_conn(&conn, setting_key)? {
            if let Ok(list) = serde_json::from_str::<Vec<String>>(&raw) {
                for f in list {
                    let norm = crate::config_store::normalize_folder_path(&f);
                    for anc in crate::config_store::folder_ancestors(&norm) {
                        set.insert(anc);
                    }
                }
            }
        }
        if has_col {
            let sql = format!("SELECT DISTINCT folder FROM {table} WHERE folder != ''");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                let norm = crate::config_store::normalize_folder_path(&r?);
                for anc in crate::config_store::folder_ancestors(&norm) {
                    set.insert(anc);
                }
            }
        }
        Ok(set.into_iter().collect())
    }

    fn create_db_folder_for(
        &self,
        setting_key: &str,
        table: &str,
        has_col: bool,
        folder: &str,
    ) -> Result<Vec<String>> {
        let norm = crate::config_store::normalize_folder_path(folder);
        let mut set: std::collections::BTreeSet<String> = self
            .list_db_folders_for(setting_key, table, has_col)?
            .into_iter()
            .collect();
        for anc in crate::config_store::folder_ancestors(&norm) {
            set.insert(anc);
        }
        let out: Vec<String> = set.into_iter().collect();
        let json = serde_json::to_string(&out)?;
        let conn = self.conn();
        self.write_db_setting_conn(&conn, setting_key, &json)?;
        Ok(out)
    }

    fn rename_db_folder_for(
        &self,
        setting_key: &str,
        table: &str,
        id_col: &str,
        has_col: bool,
        old_folder: &str,
        new_folder: &str,
    ) -> Result<Vec<String>> {
        let old_norm = crate::config_store::normalize_folder_path(old_folder);
        let new_norm = crate::config_store::normalize_folder_path(new_folder);
        if old_norm.is_empty() || new_norm.is_empty() || old_norm == new_norm {
            return self.list_db_folders_for(setting_key, table, has_col);
        }
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            if has_col {
                let sel_sql = format!("SELECT {id_col}, folder FROM {table} WHERE folder != ''");
                let upd_sql = format!("UPDATE {table} SET folder = ?1 WHERE {id_col} = ?2");
                let rows: Vec<(i64, String)> = {
                    let mut stmt = tx.prepare(&sel_sql)?;
                    let mapped =
                        stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
                    let mut acc = Vec::new();
                    for row in mapped {
                        acc.push(row?);
                    }
                    acc
                };
                for (rid, f) in rows {
                    let fn_norm = crate::config_store::normalize_folder_path(&f);
                    if let Some(updated) =
                        crate::config_store::remap_folder_prefix(&fn_norm, &old_norm, &new_norm)
                    {
                        tx.execute(&upd_sql, params![updated, rid])?;
                    }
                }
            }
            let existing_saved: Vec<String> = self
                .read_db_setting_conn(&tx, setting_key)?
                .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                .unwrap_or_default();
            let mut set = std::collections::BTreeSet::new();
            for f in existing_saved {
                let fn_norm = crate::config_store::normalize_folder_path(&f);
                let updated = crate::config_store::remap_folder_prefix(&fn_norm, &old_norm, &new_norm)
                    .unwrap_or(fn_norm);
                for anc in crate::config_store::folder_ancestors(&updated) {
                    set.insert(anc);
                }
            }
            for anc in crate::config_store::folder_ancestors(&new_norm) {
                set.insert(anc);
            }
            let out: Vec<String> = set.into_iter().collect();
            let json = serde_json::to_string(&out)?;
            self.write_db_setting_conn(&tx, setting_key, &json)?;
            tx.commit()?;
        }
        self.list_db_folders_for(setting_key, table, has_col)
    }

    fn delete_db_folder_for(
        &self,
        setting_key: &str,
        table: &str,
        id_col: &str,
        has_col: bool,
        folder: &str,
    ) -> Result<Vec<String>> {
        let target = crate::config_store::normalize_folder_path(folder);
        if target.is_empty() {
            return self.list_db_folders_for(setting_key, table, has_col);
        }
        let parent = crate::config_store::parent_folder(&target);
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            if has_col {
                let sel_sql = format!("SELECT {id_col}, folder FROM {table} WHERE folder != ''");
                let upd_sql = format!("UPDATE {table} SET folder = ?1 WHERE {id_col} = ?2");
                let rows: Vec<(i64, String)> = {
                    let mut stmt = tx.prepare(&sel_sql)?;
                    let mapped =
                        stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
                    let mut acc = Vec::new();
                    for row in mapped {
                        acc.push(row?);
                    }
                    acc
                };
                for (rid, f) in rows {
                    let fn_norm = crate::config_store::normalize_folder_path(&f);
                    if let Some(updated) =
                        crate::config_store::remap_folder_prefix(&fn_norm, &target, &parent)
                    {
                        tx.execute(&upd_sql, params![updated, rid])?;
                    }
                }
            }
            let existing_saved: Vec<String> = self
                .read_db_setting_conn(&tx, setting_key)?
                .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                .unwrap_or_default();
            let mut set = std::collections::BTreeSet::new();
            for f in existing_saved {
                let fn_norm = crate::config_store::normalize_folder_path(&f);
                if fn_norm == target {
                    continue;
                }
                let updated = crate::config_store::remap_folder_prefix(&fn_norm, &target, &parent)
                    .unwrap_or(fn_norm);
                for anc in crate::config_store::folder_ancestors(&updated) {
                    set.insert(anc);
                }
            }
            let out: Vec<String> = set.into_iter().collect();
            let json = serde_json::to_string(&out)?;
            self.write_db_setting_conn(&tx, setting_key, &json)?;
            tx.commit()?;
        }
        self.list_db_folders_for(setting_key, table, has_col)
    }

    pub fn list_research_run_folders(&self) -> Result<Vec<String>> {
        self.list_db_folders_for(
            "research_run_folders_json",
            "research_runs",
            self.has_research_folder_col,
        )
    }

    pub fn create_research_run_folder(&self, folder: &str) -> Result<Vec<String>> {
        self.create_db_folder_for(
            "research_run_folders_json",
            "research_runs",
            self.has_research_folder_col,
            folder,
        )
    }

    pub fn rename_research_run_folder(
        &self,
        old_folder: &str,
        new_folder: &str,
    ) -> Result<Vec<String>> {
        self.rename_db_folder_for(
            "research_run_folders_json",
            "research_runs",
            "run_id",
            self.has_research_folder_col,
            old_folder,
            new_folder,
        )
    }

    pub fn delete_research_run_folder(&self, folder: &str) -> Result<Vec<String>> {
        self.delete_db_folder_for(
            "research_run_folders_json",
            "research_runs",
            "run_id",
            self.has_research_folder_col,
            folder,
        )
    }

    pub fn list_cohort_folders(&self) -> Result<Vec<String>> {
        self.list_db_folders_for(
            "cohort_folders_json",
            "cohorts",
            self.has_cohorts_folder_col,
        )
    }

    pub fn create_cohort_folder(&self, folder: &str) -> Result<Vec<String>> {
        self.create_db_folder_for(
            "cohort_folders_json",
            "cohorts",
            self.has_cohorts_folder_col,
            folder,
        )
    }

    pub fn rename_cohort_folder(
        &self,
        old_folder: &str,
        new_folder: &str,
    ) -> Result<Vec<String>> {
        self.rename_db_folder_for(
            "cohort_folders_json",
            "cohorts",
            "cohort_id",
            self.has_cohorts_folder_col,
            old_folder,
            new_folder,
        )
    }

    pub fn delete_cohort_folder(&self, folder: &str) -> Result<Vec<String>> {
        self.delete_db_folder_for(
            "cohort_folders_json",
            "cohorts",
            "cohort_id",
            self.has_cohorts_folder_col,
            folder,
        )
    }

    // -------------------------------------------------------------------------
    // Incremental `player_summary` Aggregates (O(log P) sorted player lists)
    // -------------------------------------------------------------------------

    fn validate_players_id_bounds_conn(
        conn: &Connection,
        has_player_summary_table: bool,
    ) -> Result<()> {
        if let Some(pid) = conn
            .query_row(
                "SELECT player_id FROM players WHERE player_id <= 0 LIMIT 1",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            return Err(StorageError::Corrupt {
                path: std::path::PathBuf::from("meta.sqlite"),
                detail: format!("meta.sqlite players has non-positive player_id {pid}"),
            });
        }
        if let Some(rid) = conn
            .query_row(
                "SELECT room_id FROM players WHERE room_id < 0 LIMIT 1",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            return Err(StorageError::Corrupt {
                path: std::path::PathBuf::from("meta.sqlite"),
                detail: format!("meta.sqlite players has out-of-range room_id {rid}"),
            });
        }
        if let Some(rid) = conn
            .query_row(
                "SELECT room_id FROM players WHERE room_id > 255 LIMIT 1",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            return Err(StorageError::Corrupt {
                path: std::path::PathBuf::from("meta.sqlite"),
                detail: format!("meta.sqlite players has out-of-range room_id {rid}"),
            });
        }
        if has_player_summary_table {
            if let Some(pid) = conn
                .query_row(
                    "SELECT player_id FROM player_summary WHERE player_id <= 0 LIMIT 1",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
            {
                return Err(StorageError::Corrupt {
                    path: std::path::PathBuf::from("meta.sqlite"),
                    detail: format!("meta.sqlite player_summary has non-positive player_id {pid}"),
                });
            }
        }
        Ok(())
    }

    fn has_player_summary_table_conn(conn: &Connection) -> Result<bool> {
        let found: Option<String> = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'player_summary'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    fn invalidate_player_summary_count(&self) {
        let mut guard = self
            .cached_player_summary_count
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    pub fn has_player_summary_table(&self) -> Result<bool> {
        Ok(self.has_player_summary_table)
    }

    /// Fail closed if any `player_summary` row references a `player_id` missing from `players`.
    pub fn check_no_orphan_player_summaries(&self) -> Result<()> {
        if !self.has_player_summary_table {
            return Ok(());
        }
        let conn = self.conn();
        if let Some((pid, rid_opt)) = conn
            .query_row(
                "SELECT ps.player_id, p.room_id
                 FROM player_summary ps
                 LEFT JOIN players p ON p.player_id = ps.player_id
                 WHERE p.player_id IS NULL OR p.room_id IS NULL OR p.room_id < 1 OR p.room_id > ?1
                 LIMIT 1",
                [pd_model::Room::MAX_VALID_ID as i64],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)),
            )
            .optional()?
        {
            let detail = match rid_opt {
                None => format!(
                    "corrupt player_summary: player_id {pid} missing from meta.sqlite::players"
                ),
                Some(rid) => format!(
                    "corrupt player record: player_id {pid} has invalid room {rid}"
                ),
            };
            return Err(StorageError::Corrupt {
                path: std::path::PathBuf::from("meta.sqlite"),
                detail,
            });
        }
        Ok(())
    }

    pub fn count_player_summaries(&self) -> Result<u64> {
        if !self.has_player_summary_table {
            return Ok(0);
        }
        {
            let guard = self
                .cached_player_summary_count
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = *guard {
                return Ok(cached);
            }
        }
        let c: i64 = {
            let conn = self.conn();
            conn.query_row("SELECT COUNT(*) FROM player_summary", [], |r| r.get(0))?
        };
        let val = c.max(0) as u64;
        {
            let mut guard = self
                .cached_player_summary_count
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = Some(val);
        }
        Ok(val)
    }

    /// Apply signed deltas (positive for ingest, negative for rollback) to `player_summary` in one WAL transaction,
    /// optionally recording `manifest_gen` atomically in `db_settings`.
    /// Returns any EV/net-only (`hands == 0`) deltas whose `player_id` does not yet exist in SQLite
    /// (for example because an earlier concurrent chunk/upload holds `hands > 0` in RAM).
    pub fn apply_player_summary_deltas_with_gen_returning_unapplied(
        &mut self,
        deltas: &[(u64, PlayerSummaryDelta)],
        manifest_gen: Option<u64>,
    ) -> Result<Vec<(u64, PlayerSummaryDelta)>> {
        if deltas.is_empty() && manifest_gen.is_none() {
            return Ok(Vec::new());
        }
        let mut unapplied = Vec::new();
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            if !deltas.is_empty() {
                unapplied = apply_summary_deltas_tx(&tx, deltas)?;
            }
            if !unapplied.is_empty() {
                if self.has_db_settings_table {
                    self.write_db_setting_conn(&tx, SETTING_SUMMARY_DIRTY, "1")?;
                }
            } else if let Some(g) = manifest_gen {
                self.write_summary_generation_tx(&tx, g)?;
            }
            tx.commit()?;
        }
        if !deltas.is_empty() {
            self.invalidate_player_summary_count();
        }
        Ok(unapplied)
    }

    /// Apply pre-existing-hand EV adjustments (checking existing `player_summary.hands >= min_hands`
    /// BEFORE inserting newly ingested hands in the same chunk!) and new-hand deltas atomically.
    /// Returns `(player_id, delta, deficit_hands)` for any pre-existing EV adjustment whose SQLite
    /// `hands < min_hands`.
    pub(crate) fn apply_ingest_summary_deltas_with_gen_returning_unapplied(
        &mut self,
        ev_checks: &[(u64, PlayerSummaryDelta, u64)],
        hand_deltas: &[(u64, PlayerSummaryDelta)],
        manifest_gen: Option<u64>,
    ) -> Result<Vec<(u64, PlayerSummaryDelta, u64)>> {
        if ev_checks.is_empty() && hand_deltas.is_empty() && manifest_gen.is_none() {
            return Ok(Vec::new());
        }
        let mut unapplied = Vec::new();
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            if !ev_checks.is_empty() {
                unapplied = apply_ev_adjustments_with_min_hands_tx(&tx, ev_checks)?;
            }
            if !hand_deltas.is_empty() {
                let extra = apply_summary_deltas_tx(&tx, hand_deltas)?;
                for (pid, d) in extra {
                    unapplied.push((pid, d, 1));
                }
            }
            if !unapplied.is_empty() {
                if self.has_db_settings_table {
                    self.write_db_setting_conn(&tx, SETTING_SUMMARY_DIRTY, "1")?;
                }
            } else if let Some(g) = manifest_gen {
                self.write_summary_generation_tx(&tx, g)?;
            }
            tx.commit()?;
        }
        if !ev_checks.is_empty() || !hand_deltas.is_empty() {
            self.invalidate_player_summary_count();
        }
        Ok(unapplied)
    }

    /// Apply signed deltas (positive for ingest, negative for rollback) to `player_summary` in one WAL transaction,
    /// optionally recording `manifest_gen` atomically in `db_settings`.
    pub fn apply_player_summary_deltas_with_gen(
        &mut self,
        deltas: &[(u64, PlayerSummaryDelta)],
        manifest_gen: Option<u64>,
    ) -> Result<()> {
        let _ = self.apply_player_summary_deltas_with_gen_returning_unapplied(deltas, manifest_gen)?;
        Ok(())
    }

    /// Apply signed deltas (positive for ingest, negative for rollback) to `player_summary` in one WAL transaction.
    pub fn apply_player_summary_deltas(
        &mut self,
        deltas: &[(u64, PlayerSummaryDelta)],
    ) -> Result<()> {
        self.apply_player_summary_deltas_with_gen(deltas, None)
    }

    /// Atomically replace the entire `player_summary` table from a full recomputation,
    /// optionally recording `manifest_gen` in the same SQLite transaction.
    pub fn replace_all_player_summaries_with_gen(
        &mut self,
        rows: &[(u64, PlayerSummaryDelta)],
        manifest_gen: Option<u64>,
    ) -> Result<u64> {
        let mut inserted = 0u64;
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM player_summary", [])?;
            {
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO player_summary (
                        player_id, hands, vpip_opps, vpip_count, pfr_count,
                        three_bet_opps, three_bet_count, saw_flop_count,
                        wtsd_count, wwsf_count, won_sd_count, net_bb_sum, ev_bb_sum
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                )?;
                for (pid, d) in rows {
                    if d.hands <= 0 {
                        continue;
                    }
                    stmt.execute(params![
                        *pid as i64,
                        d.hands.max(0),
                        d.vpip_opps.max(0),
                        d.vpip_count.max(0),
                        d.pfr_count.max(0),
                        d.three_bet_opps.max(0),
                        d.three_bet_count.max(0),
                        d.saw_flop_count.max(0),
                        d.wtsd_count.max(0),
                        d.wwsf_count.max(0),
                        d.won_sd_count.max(0),
                        d.net_bb_sum,
                        d.ev_bb_sum,
                    ])?;
                    inserted += 1;
                }
            }
            if let Some(g) = manifest_gen {
                self.write_summary_generation_tx(&tx, g)?;
            }
            if self.has_db_settings_table {
                tx.execute(
                    "DELETE FROM db_settings WHERE key = ?1",
                    params![SETTING_SUMMARY_DIRTY],
                )?;
            }
            tx.commit()?;
        }
        {
            let mut guard = self
                .cached_player_summary_count
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = Some(inserted);
        }
        Ok(inserted)
    }

    /// Atomically replace the entire `player_summary` table from a full recomputation.
    pub fn replace_all_player_summaries(
        &mut self,
        rows: &[(u64, PlayerSummaryDelta)],
    ) -> Result<u64> {
        self.replace_all_player_summaries_with_gen(rows, None)
    }

    /// O(1) lookup of one player's cached summary stats.
    pub fn get_player_summary(&self, player_id: u64) -> Result<Option<PlayerSummaryRecord>> {
        if !self.has_player_summary_table {
            return Ok(None);
        }
        let conn = self.conn();
        conn
            .query_row(
                "SELECT player_id, hands, vpip_opps, vpip_count, pfr_count,
                        three_bet_opps, three_bet_count, saw_flop_count,
                        wtsd_count, wwsf_count, won_sd_count, net_bb_sum, ev_bb_sum
                 FROM player_summary WHERE player_id = ?1",
                params![player_id as i64],
                map_player_summary_record,
            )
            .optional()
            .map_err(StorageError::Sqlite)
    }

    /// Batch lookup of `player_summary` rows chunked cleanly within SQLite's bind limit.
    pub fn get_player_summaries_batch(
        &self,
        player_ids: &[u64],
    ) -> Result<HashMap<u64, PlayerSummaryRecord>> {
        if !self.has_player_summary_table || player_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut uniq: Vec<u64> = player_ids.to_vec();
        uniq.sort_unstable();
        uniq.dedup();

        const CHUNK: usize = 500;
        let conn = self.conn();
        let mut out = HashMap::with_capacity(uniq.len());
        for chunk in uniq.chunks(CHUNK) {
            let placeholders = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT player_id, hands, vpip_opps, vpip_count, pfr_count,
                        three_bet_opps, three_bet_count, saw_flop_count,
                        wtsd_count, wwsf_count, won_sd_count, net_bb_sum, ev_bb_sum
                 FROM player_summary WHERE player_id IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let params: Vec<rusqlite::types::Value> = chunk
                .iter()
                .map(|&pid| rusqlite::types::Value::Integer(pid as i64))
                .collect();
            let rows = stmt.query_map(
                rusqlite::params_from_iter(params.iter()),
                map_player_summary_record,
            )?;
            for r in rows {
                let rec = r?;
                out.insert(rec.player_id, rec);
            }
        }
        Ok(out)
    }

    /// Read every row from `player_summary` directly without joining `players` or truncating.
    pub fn list_all_player_summaries_raw(&self) -> Result<Vec<PlayerSummaryRecord>> {
        if !self.has_player_summary_table {
            return Ok(Vec::new());
        }
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT player_id, hands, vpip_opps, vpip_count, pfr_count,
                    three_bet_opps, three_bet_count, saw_flop_count,
                    wtsd_count, wwsf_count, won_sd_count, net_bb_sum, ev_bb_sum
             FROM player_summary",
        )?;
        let rows = stmt.query_map([], map_player_summary_record)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Return all `player_id` values in `player_summary` meeting `hands >= min_hands` (no `JOIN`, no limit).
    pub fn list_player_ids_by_min_hands(&self, min_hands: u64) -> Result<Vec<u64>> {
        if !self.has_player_summary_table {
            return Ok(Vec::new());
        }
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT player_id FROM player_summary WHERE hands >= ?1")?;
        let rows = stmt.query_map(params![min_hands as i64], |r| r.get::<_, i64>(0))?;
        let mut out = Vec::new();
        for r in rows {
            let pid = r?;
            if pid > 0 {
                out.push(pid as u64);
            }
        }
        Ok(out)
    }

    /// Fast indexed query & sort over `player_summary` joined with `players` (< 5 ms on 100,000+ players).
    pub fn query_player_summaries(&self, q: &PlayerSummaryQuery<'_>) -> Result<PlayerSummaryPage> {
        {
            let conn = self.conn();
            Self::validate_players_id_bounds_conn(&conn, self.has_player_summary_table)?;
        }
        if !self.has_player_summary_table {
            return Ok(PlayerSummaryPage {
                total: 0,
                rows: Vec::new(),
            });
        }

        let name_filter = q
            .name_contains
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let min_hands = q.min_hands.unwrap_or(0);
        let limit_i64 = q.limit.min(i64::MAX as usize) as i64;
        let offset_i64 = q.offset.min(i64::MAX as usize) as i64;

        let order_clause = match q.sort_by.trim().to_ascii_lowercase().as_str() {
            "net_bb" => "ps.net_bb_sum DESC, ps.hands DESC",
            "ev_bb" => "ps.ev_bb_sum DESC, ps.hands DESC",
            "name" => "p.name COLLATE NOCASE ASC, ps.hands DESC",
            "vpip" => {
                "CASE WHEN ps.vpip_opps > 0 THEN CAST(ps.vpip_count AS REAL) / ps.vpip_opps ELSE -1.0 END DESC, ps.hands DESC"
            }
            "pfr" => {
                "CASE WHEN ps.vpip_opps > 0 THEN CAST(ps.pfr_count AS REAL) / ps.vpip_opps ELSE -1.0 END DESC, ps.hands DESC"
            }
            _ => "ps.hands DESC, ps.player_id ASC",
        };

        // Fast-path when no room/name filter is present (avoids joining all rows for COUNT!)
        if q.room_id.is_none() && name_filter.is_none() {
            let conn = self.conn();
            let sql = if min_hands == 0 {
                format!(
                    "SELECT ps.player_id, p.room_id, p.name,
                            ps.hands, ps.vpip_opps, ps.vpip_count, ps.pfr_count,
                            ps.three_bet_opps, ps.three_bet_count, ps.saw_flop_count,
                            ps.wtsd_count, ps.wwsf_count, ps.won_sd_count,
                            ps.net_bb_sum, ps.ev_bb_sum
                     FROM player_summary ps
                     INNER JOIN players p ON p.player_id = ps.player_id
                     ORDER BY {order_clause}
                     LIMIT ?1 OFFSET ?2"
                )
            } else {
                format!(
                    "SELECT ps.player_id, p.room_id, p.name,
                            ps.hands, ps.vpip_opps, ps.vpip_count, ps.pfr_count,
                            ps.three_bet_opps, ps.three_bet_count, ps.saw_flop_count,
                            ps.wtsd_count, ps.wwsf_count, ps.won_sd_count,
                            ps.net_bb_sum, ps.ev_bb_sum
                     FROM player_summary ps
                     INNER JOIN players p ON p.player_id = ps.player_id
                     WHERE ps.hands >= ?1
                     ORDER BY {order_clause}
                     LIMIT ?2 OFFSET ?3"
                )
            };

            let mut stmt = conn.prepare(&sql)?;
            let mut out = Vec::with_capacity(q.limit.min(4096));
            if min_hands == 0 {
                let rows = stmt.query_map(params![limit_i64, offset_i64], map_player_summary_row)?;
                for r in rows {
                    out.push(r?);
                }
            } else {
                let rows = stmt.query_map(
                    params![min_hands as i64, limit_i64, offset_i64],
                    map_player_summary_row,
                )?;
                for r in rows {
                    out.push(r?);
                }
            }
            drop(stmt);
            drop(conn);

            let total: i64 = if q.offset == 0 && out.len() < q.limit {
                out.len() as i64
            } else if min_hands == 0 {
                self.count_player_summaries()? as i64
            } else {
                let conn = self.conn();
                conn.query_row(
                    "SELECT COUNT(*) FROM player_summary WHERE hands >= ?1",
                    params![min_hands as i64],
                    |r| r.get(0),
                )?
            };
            return Ok(PlayerSummaryPage {
                total: total.max(0) as u64,
                rows: out,
            });
        }

        // Filtered query (room_id and/or name_contains and/or min_hands)
        let conn = self.conn();
        let mut where_parts: Vec<String> = Vec::new();
        let mut bind_vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(rid) = q.room_id {
            bind_vals.push(rusqlite::types::Value::Integer(rid as i64));
            where_parts.push(format!("p.room_id = ?{}", bind_vals.len()));
        }
        if let Some(needle) = name_filter {
            let escaped = needle
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            bind_vals.push(rusqlite::types::Value::Text(format!("%{escaped}%")));
            where_parts.push(format!(
                "p.name LIKE ?{} ESCAPE '\\' COLLATE NOCASE",
                bind_vals.len()
            ));
        }
        if min_hands > 0 {
            bind_vals.push(rusqlite::types::Value::Integer(min_hands as i64));
            where_parts.push(format!("ps.hands >= ?{}", bind_vals.len()));
        }
        let where_sql = if where_parts.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", where_parts.join(" AND "))
        };
        let where_binds_len = bind_vals.len();

        let lim_idx = where_binds_len + 1;
        let off_idx = where_binds_len + 2;
        let select_sql = format!(
            "SELECT ps.player_id, p.room_id, p.name,
                    ps.hands, ps.vpip_opps, ps.vpip_count, ps.pfr_count,
                    ps.three_bet_opps, ps.three_bet_count, ps.saw_flop_count,
                    ps.wtsd_count, ps.wwsf_count, ps.won_sd_count,
                    ps.net_bb_sum, ps.ev_bb_sum
             FROM player_summary ps
             INNER JOIN players p ON p.player_id = ps.player_id
             {where_sql}
             ORDER BY {order_clause}
             LIMIT ?{lim_idx} OFFSET ?{off_idx}"
        );
        bind_vals.push(rusqlite::types::Value::Integer(limit_i64));
        bind_vals.push(rusqlite::types::Value::Integer(offset_i64));

        let mut stmt = conn.prepare(&select_sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(bind_vals.iter()),
            map_player_summary_row,
        )?;
        let mut out = Vec::with_capacity(q.limit.min(4096));
        for r in rows {
            out.push(r?);
        }
        let total: i64 = if q.offset == 0 && out.len() < q.limit {
            out.len() as i64
        } else {
            let count_sql = format!(
                "SELECT COUNT(*) FROM player_summary ps
                 INNER JOIN players p ON p.player_id = ps.player_id
                 {where_sql}"
            );
            conn.query_row(
                &count_sql,
                rusqlite::params_from_iter(bind_vals[..where_binds_len].iter()),
                |r| r.get(0),
            )?
        };
        Ok(PlayerSummaryPage {
            total: total.max(0) as u64,
            rows: out,
        })
    }
}

fn apply_summary_deltas_tx(
    tx: &rusqlite::Transaction<'_>,
    deltas: &[(u64, PlayerSummaryDelta)],
) -> Result<Vec<(u64, PlayerSummaryDelta)>> {
    // Sort by primary key `player_id` so SQLite B-tree updates hit leaf pages sequentially!
    let mut sorted: Vec<(u64, PlayerSummaryDelta)> = deltas.to_vec();
    sorted.sort_unstable_by_key(|(pid, _)| *pid);
    let mut upsert_stmt = tx.prepare_cached(
        "INSERT INTO player_summary (
            player_id, hands, vpip_opps, vpip_count, pfr_count,
            three_bet_opps, three_bet_count, saw_flop_count,
            wtsd_count, wwsf_count, won_sd_count, net_bb_sum, ev_bb_sum
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
        ON CONFLICT(player_id) DO UPDATE SET
            hands           = MAX(0, player_summary.hands + excluded.hands),
            vpip_opps       = MAX(0, player_summary.vpip_opps + excluded.vpip_opps),
            vpip_count      = MAX(0, player_summary.vpip_count + excluded.vpip_count),
            pfr_count       = MAX(0, player_summary.pfr_count + excluded.pfr_count),
            three_bet_opps  = MAX(0, player_summary.three_bet_opps + excluded.three_bet_opps),
            three_bet_count = MAX(0, player_summary.three_bet_count + excluded.three_bet_count),
            saw_flop_count  = MAX(0, player_summary.saw_flop_count + excluded.saw_flop_count),
            wtsd_count      = MAX(0, player_summary.wtsd_count + excluded.wtsd_count),
            wwsf_count      = MAX(0, player_summary.wwsf_count + excluded.wwsf_count),
            won_sd_count    = MAX(0, player_summary.won_sd_count + excluded.won_sd_count),
            net_bb_sum      = CASE WHEN player_summary.hands + excluded.hands <= 0
                                   THEN 0.0
                                   ELSE player_summary.net_bb_sum + excluded.net_bb_sum END,
            ev_bb_sum       = CASE WHEN player_summary.hands + excluded.hands <= 0
                                   THEN 0.0
                                   ELSE player_summary.ev_bb_sum + excluded.ev_bb_sum END",
    )?;
    let mut ev_only_stmt = tx.prepare_cached(
        "UPDATE player_summary
         SET net_bb_sum = net_bb_sum + ?2,
             ev_bb_sum  = ev_bb_sum  + ?3
         WHERE player_id = ?1 AND hands > 0",
    )?;
    let mut check_hands_stmt = tx.prepare_cached("SELECT hands FROM player_summary WHERE player_id = ?1")?;
    let mut had_negative = false;
    let mut unapplied_ev_only = Vec::new();
    for (pid, d) in &sorted {
        if d.hands == 0 {
            if d.net_bb_sum != 0.0 || d.ev_bb_sum != 0.0 {
                let updated = ev_only_stmt.execute(params![*pid as i64, d.net_bb_sum, d.ev_bb_sum])?;
                if updated == 0 {
                    unapplied_ev_only.push((*pid, *d));
                }
            }
            continue;
        }
        if d.hands < 0 {
            let existing_hands: Option<i64> = check_hands_stmt
                .query_row(params![*pid as i64], |r| r.get(0))
                .optional()?;
            match existing_hands {
                None => {
                    unapplied_ev_only.push((*pid, *d));
                    continue;
                }
                Some(cur) if cur < -d.hands => {
                    unapplied_ev_only.push((*pid, *d));
                }
                Some(_) => {}
            }
            had_negative = true;
        }
        upsert_stmt.execute(params![
            *pid as i64,
            d.hands,
            d.vpip_opps,
            d.vpip_count,
            d.pfr_count,
            d.three_bet_opps,
            d.three_bet_count,
            d.saw_flop_count,
            d.wtsd_count,
            d.wwsf_count,
            d.won_sd_count,
            d.net_bb_sum,
            d.ev_bb_sum,
        ])?;
    }
    if had_negative {
        tx.execute("DELETE FROM player_summary WHERE hands <= 0", [])?;
    }
    Ok(unapplied_ev_only)
}

fn apply_ev_adjustments_with_min_hands_tx(
    tx: &rusqlite::Transaction<'_>,
    ev_checks: &[(u64, PlayerSummaryDelta, u64)],
) -> Result<Vec<(u64, PlayerSummaryDelta, u64)>> {
    let mut sorted: Vec<(u64, PlayerSummaryDelta, u64)> = ev_checks.to_vec();
    sorted.sort_unstable_by_key(|(pid, _, _)| *pid);
    let mut check_hands_stmt =
        tx.prepare_cached("SELECT hands FROM player_summary WHERE player_id = ?1")?;
    let mut ev_only_stmt = tx.prepare_cached(
        "UPDATE player_summary
         SET net_bb_sum = net_bb_sum + ?2,
             ev_bb_sum  = ev_bb_sum  + ?3
         WHERE player_id = ?1 AND hands > 0",
    )?;
    let mut unapplied = Vec::new();
    for (pid, d, min_hands) in sorted {
        let req_hands = min_hands.max(1) as i64;
        let existing_hands: Option<i64> = check_hands_stmt
            .query_row(params![pid as i64], |r| r.get(0))
            .optional()?;
        let cur_hands = existing_hands.unwrap_or(0).max(0);
        if cur_hands < req_hands {
            let deficit = (req_hands - cur_hands) as u64;
            unapplied.push((pid, d, deficit));
            continue;
        }
        if d.net_bb_sum != 0.0 || d.ev_bb_sum != 0.0 {
            let updated = ev_only_stmt.execute(params![pid as i64, d.net_bb_sum, d.ev_bb_sum])?;
            if updated == 0 {
                unapplied.push((pid, d, req_hands as u64));
            }
        }
    }
    Ok(unapplied)
}

fn extract_id_token(after_hash: &str) -> &str {
    let trimmed = after_hash.trim_start();
    let len = trimmed
        .bytes()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_')
        .count();
    &trimmed[..len]
}

fn extract_quarantine_identity(raw_snippet: &str) -> Option<(&'static str, String)> {
    // An iPoker record opens with the `<general>` of its session, which all its games share. The
    // number of a game may be cut off before its closing quote.
    if let Some((_, after)) = raw_snippet.split_once("gamecode=\"") {
        let id = extract_id_token(after);
        if !id.is_empty() {
            return Some(("ipoker", id.to_owned()));
        }
    }
    for raw_line in raw_snippet
        .lines()
        .map(|l| l.trim_start_matches('\u{FEFF}').trim())
        .filter(|l| !l.is_empty())
        .take(5)
    {
        if let Some(rest) = raw_line.strip_prefix("#Game No") {
            if let Some(id_part) = rest.trim_start().strip_prefix(':') {
                let id = extract_id_token(id_part);
                if !id.is_empty() {
                    return Some(("888poker", id.to_owned()));
                }
            }
        }
        if raw_line.starts_with("*****") {
            if let Some(idx) = raw_line.find("Hand History For Game ") {
                let id = extract_id_token(&raw_line[idx + "Hand History For Game ".len()..]);
                if !id.is_empty() {
                    return Some(("partypoker", id.to_owned()));
                }
            }
            if let Some(idx) = raw_line.find("Hand History for Game ") {
                let id = extract_id_token(&raw_line[idx + "Hand History for Game ".len()..]);
                if !id.is_empty() {
                    return Some(("888poker", id.to_owned()));
                }
            }
        }
        for (pfx, room_slug) in [
            ("PokerStars Home Game Hand #", "pokerstars"),
            ("PokerStars Zoom Hand #", "pokerstars"),
            ("PokerStars Hand #", "pokerstars"),
            ("PokerStars Game #", "pokerstars"),
            ("GGPoker Hand #", "ggpoker"),
            ("GG Network Hand #", "ggpoker"),
            ("Poker Hand #", "ggpoker"),
            ("CoinPoker Hand #", "coinpoker"),
            ("ClawPoker Hand #", "clawpoker"),
            ("Chico Network Hand #", "chico"),
            ("Chico Hand #", "chico"),
            ("BetOnline Hand #", "chico"),
            ("SportsBetting Hand #", "chico"),
            ("TigerGaming Hand #", "chico"),
            ("ClubGG Hand #", "clubgg"),
            ("Winning Poker Network Hand #", "wpn"),
            ("Game Hand #", "wpn"),
            ("GAME #", "wpn"),
            ("ACR Hand #", "wpn"),
            ("BCP Hand #", "wpn"),
            ("WPT Global Hand #", "wpt"),
            ("WPTGlobal Hand #", "wpt"),
            ("WPT Hand #", "wpt"),
            ("WPTG Hand #", "wpt"),
            ("SupremaPoker Hand #", "suprema"),
            ("Suprema Hand #", "suprema"),
            ("PPPoker Hand #", "pppoker"),
            ("Pokerdom Hand #", "pokerdom"),
            ("XPoker Hand #", "xpoker"),
            ("VBet Hand #", "vbet"),
            ("IPoker Hand #", "ipoker"),
            ("iPoker Hand #", "ipoker"),
        ] {
            if let Some(rest) = raw_line.strip_prefix(pfx) {
                let id = extract_id_token(rest);
                if !id.is_empty() {
                    return Some((room_slug, id.to_owned()));
                }
            }
        }
        if raw_line.starts_with("Winamax Poker - ") {
            if let Some(hid_pos) = raw_line.find("HandId: #") {
                let id = extract_id_token(&raw_line[hid_pos + "HandId: #".len()..]);
                if !id.is_empty() {
                    return Some(("winamax", id.to_owned()));
                }
            }
        }
        if raw_line.starts_with("==========") && raw_line.ends_with("==========") {
            let inner = raw_line.trim_matches(|c: char| c == '=' || c.is_whitespace());
            let id = extract_id_token(inner);
            if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                return Some(("clubgg", id.to_owned()));
            }
        }
        if let Some(rest) = raw_line.strip_prefix("Hand #") {
            let id = extract_id_token(rest);
            if !id.is_empty() {
                return Some(("wpn", id.to_owned()));
            }
        }
    }
    None
}

/// Stable 64-bit fingerprint for deduplicating repeated quarantine entries across re-imports.
/// Identifies known hands by canonical `(room, hand_id)` so re-imports never duplicate when a
/// failure reason wording, `room_hint` fallback, or preview truncation length changes across versions.
pub fn quarantine_fingerprint(_room_hint: &str, _reason: &str, raw_snippet: &str) -> u64 {
    if let Some((room_slug, hand_id)) = extract_quarantine_identity(raw_snippet) {
        let mut buf = Vec::with_capacity(4 + room_slug.len() + hand_id.len() + 2);
        buf.extend_from_slice(b"qid\x1f");
        buf.extend_from_slice(room_slug.as_bytes());
        buf.push(0x1f);
        buf.extend_from_slice(hand_id.as_bytes());
        return xxhash_rust::xxh3::xxh3_64(&buf);
    }

    // Headerless fallback: strip optional truncation marker & keep <= 160 normalized bytes so
    // 180-byte (>500 preview), 2048-byte, and 4096-byte inputs all hash identically.
    let trimmed = raw_snippet
        .trim()
        .trim_end_matches("...[see quarantine jsonl]")
        .trim_end_matches("... [truncated]")
        .trim_end();
    let mut buf = Vec::with_capacity(168);
    buf.extend_from_slice(b"qtxt\x1f");
    for b in trimmed.bytes() {
        if b != b'\r' {
            buf.push(b);
            if buf.len() >= 165 {
                break;
            }
        }
    }
    xxhash_rust::xxh3::xxh3_64(&buf)
}

fn map_player_summary_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<PlayerSummaryRecord> {
    Ok(PlayerSummaryRecord {
        player_id: r.get::<_, i64>(0)?.max(0) as u64,
        hands: r.get::<_, i64>(1)?.max(0) as u64,
        vpip_opps: r.get::<_, i64>(2)?.max(0) as u64,
        vpip_count: r.get::<_, i64>(3)?.max(0) as u64,
        pfr_count: r.get::<_, i64>(4)?.max(0) as u64,
        three_bet_opps: r.get::<_, i64>(5)?.max(0) as u64,
        three_bet_count: r.get::<_, i64>(6)?.max(0) as u64,
        saw_flop_count: r.get::<_, i64>(7)?.max(0) as u64,
        wtsd_count: r.get::<_, i64>(8)?.max(0) as u64,
        wwsf_count: r.get::<_, i64>(9)?.max(0) as u64,
        won_sd_count: r.get::<_, i64>(10)?.max(0) as u64,
        net_bb_sum: r.get(11)?,
        ev_bb_sum: r.get(12)?,
    })
}

fn map_player_summary_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PlayerSummaryRow> {
    let player_id = checked_sqlite_player_id(0, r.get::<_, i64>(0)?)?;
    Ok(PlayerSummaryRow {
        player_id,
        room_id: checked_sqlite_room_id(1, r.get::<_, i64>(1)?)?,
        name: r.get(2)?,
        summary: PlayerSummaryRecord {
            player_id,
            hands: r.get::<_, i64>(3)?.max(0) as u64,
            vpip_opps: r.get::<_, i64>(4)?.max(0) as u64,
            vpip_count: r.get::<_, i64>(5)?.max(0) as u64,
            pfr_count: r.get::<_, i64>(6)?.max(0) as u64,
            three_bet_opps: r.get::<_, i64>(7)?.max(0) as u64,
            three_bet_count: r.get::<_, i64>(8)?.max(0) as u64,
            saw_flop_count: r.get::<_, i64>(9)?.max(0) as u64,
            wtsd_count: r.get::<_, i64>(10)?.max(0) as u64,
            wwsf_count: r.get::<_, i64>(11)?.max(0) as u64,
            won_sd_count: r.get::<_, i64>(12)?.max(0) as u64,
            net_bb_sum: r.get(13)?,
            ev_bb_sum: r.get(14)?,
        },
    })
}

fn map_upload_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<UploadRecord> {
    Ok(UploadRecord {
        upload_id: r.get::<_, i64>(0)? as u32,
        created_at: r.get(1)?,
        source_path: r.get(2)?,
        rooms_json: r.get(3)?,
        hands_parsed: r.get::<_, i64>(4)? as u64,
        hands_inserted: r.get::<_, i64>(5)? as u64,
        hands_deduped: r.get::<_, i64>(6)? as u64,
        cards_merged: r.get::<_, i64>(7)? as u64,
        hands_quarantined: r.get::<_, i64>(8)? as u64,
        tombstoned: r.get::<_, i64>(9)? != 0,
    })
}

fn compact_quarantine_preview(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...[see quarantine jsonl]", &raw[..end])
}

fn compact_quarantine_header(raw: &str, max_bytes: usize) -> String {
    let first_line = raw.lines().next().unwrap_or("").trim();
    if first_line.len() <= max_bytes {
        return first_line.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !first_line.is_char_boundary(end) {
        end -= 1;
    }
    first_line[..end].to_string()
}

fn map_quarantine_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<QuarantineRecord> {
    Ok(QuarantineRecord {
        id: r.get(0)?,
        upload_id: r.get::<_, i64>(1)? as u32,
        source_path: r.get(2)?,
        room_hint: r.get(3)?,
        reason: r.get(4)?,
        raw_snippet: r.get(5)?,
        created_at: r.get(6)?,
    })
}

fn count_json_u64_array(members_json: &str) -> usize {
    serde_json::from_str::<Vec<u64>>(members_json).map_or(0, |v| v.len())
}

fn map_cohort_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CohortRecord> {
    Ok(CohortRecord {
        cohort_id: r.get(0)?,
        name: r.get(1)?,
        mode: r.get(2)?,
        rule_json: r.get(3)?,
        membership_hash: r.get(4)?,
        members_json: r.get(5)?,
        folder: r.get(6)?,
        created_at: r.get(7)?,
    })
}

fn map_mark_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PlayerMarkRecord> {
    Ok(PlayerMarkRecord {
        room_id: checked_sqlite_room_id(0, r.get::<_, i64>(0)?)?,
        player_name: r.get(1)?,
        mark: r.get(2)?,
        note: r.get(3)?,
        updated_at: r.get(4)?,
    })
}

fn map_hand_bookmark_folder_row(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<HandBookmarkFolderRecord> {
    Ok(HandBookmarkFolderRecord {
        folder_id: r.get(0)?,
        name: r.get(1)?,
        color: r.get(2)?,
        sort_order: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
    })
}

fn map_hand_bookmark_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<HandBookmarkRecord> {
    Ok(HandBookmarkRecord {
        hand_uid: r.get::<_, i64>(0)?.max(0) as u64,
        target_player_id: r.get::<_, Option<i64>>(1)?.map(|v| v.max(0) as u64),
        note: r.get(2)?,
        folder_id: r.get(3)?,
        dedup_key: r.get::<_, i64>(6)? as u64,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
    })
}

fn map_tournament_summary_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TournamentSummaryRecord> {
    Ok(TournamentSummaryRecord {
        room_id: checked_sqlite_room_id(0, r.get::<_, i64>(0)?)?,
        tournament_hash: r.get::<_, i64>(1)? as u64,
        tournament_id: r.get(2)?,
        title: r.get(3)?,
        format_code: r.get::<_, Option<i64>>(4)?.map(|v| v as u8),
        buyin_cents: r.get::<_, Option<i64>>(5)?.map(|v| v.max(0) as u32),
        rake_cents: r.get::<_, Option<i64>>(6)?.map(|v| v.max(0) as u32),
        buyin_currency: r.get::<_, i64>(7)? as u8,
        players_count: r.get::<_, Option<i64>>(8)?.map(|v| v.max(0) as u32),
        total_prize_pool_cents: r.get::<_, Option<i64>>(9)?.map(|v| v.max(0) as u64),
        multiplier_x100: r.get::<_, Option<i64>>(10)?.map(|v| v.max(0) as u32),
        hero_name: r.get(11)?,
        hero_place: r.get::<_, Option<i64>>(12)?.map(|v| v.max(0) as u32),
        hero_prize_cents: r.get::<_, Option<i64>>(13)?.map(|v| v.max(0) as u64),
        started_at_ts: r.get(14)?,
        updated_at: r.get(15)?,
    })
}

fn map_popup_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PopupRecord> {
    Ok(PopupRecord {
        popup_id: r.get(0)?,
        name: r.get(1)?,
        source: r.get(2)?,
        layout_json: r.get(3)?,
        theme_json: r.get(4)?,
        created_at: r.get(5)?,
        updated_at: r.get(6)?,
    })
}

fn map_research_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ResearchRunRecord> {
    Ok(ResearchRunRecord {
        run_id: r.get(0)?,
        title: r.get(1)?,
        kind: r.get(2)?,
        script_path: r.get(3)?,
        script_hash: r.get(4)?,
        params_json: r.get(5)?,
        payload_json: r.get(6)?,
        folder: r.get(7)?,
        created_at: r.get(8)?,
    })
}

// ============================================================================
// Bulochka.gg Local Cache & Upload Tracking (`meta.sqlite`, per `.pddb`)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BulochkaUploadRecord {
    pub remote_upload_id: String,
    pub name: String,
    pub subject_label: String,
    pub hero_player_id: u64,
    pub hero_nick: String,
    pub status: String,
    pub hands_sent: u64,
    pub hands_parsed: u64,
    pub mistakes_count: u64,
    pub charged_hands: u64,
    pub error_text: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BulochkaHandEvalRecord {
    pub hand_uid: u64,
    pub hero_player_id: u64,
    /// `"vychitka"` (from batch mistakes) or `"evaluate"` (from single-hand interactive eval)
    pub source: String,
    /// `"<10%"`, `"10-20%"`, or `"ok"`
    pub worst_zone: String,
    pub primary_topic: String,
    pub primary_street: String,
    pub hero_dec_index: u32,
    pub min_hero_prob: f64,
    pub reviewed: bool,
    pub starred: bool,
    pub payload_json: String,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BulochkaHandAskRecord {
    pub ask_id: String,
    pub hand_uid: u64,
    pub hero_player_id: u64,
    pub thread_id: String,
    pub model: String,
    pub effort: String,
    pub prompt_text: String,
    pub status: String,
    pub answer_md: String,
    pub answered_by: String,
    pub price_credits: u32,
    pub error_text: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BulochkaBadgeRecord {
    pub hand_uid: u64,
    pub hero_player_id: u64,
    pub worst_zone: String,
    pub primary_topic: String,
    pub primary_street: String,
    pub hero_dec_index: u32,
    pub min_hero_prob: f64,
    pub reviewed: bool,
    pub starred: bool,
    pub has_ask: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BulochkaLocalBadgeRow {
    pub badge: BulochkaBadgeRecord,
    pub source: String,
    pub updated_at: i64,
    pub model_ver: u32,
    pub payload_hero: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BulochkaStudySetRecord {
    pub set_id: String,
    pub name: String,
    pub mode: String,
    pub subject_label: String,
    pub hero_player_id: u64,
    pub alias_id: Option<i64>,
    pub focus_street: String,
    pub stat_id: String,
    pub remote_upload_id: String,
    pub status: String,
    pub total_hands: u64,
    pub done_hands: u64,
    pub cached_hands: u64,
    pub failed_hands: u64,
    pub charged_hands: u64,
    pub error_text: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BulochkaStudySetHandRecord {
    pub set_id: String,
    pub ord: u32,
    pub hand_uid: u64,
    pub hero_player_id: u64,
    pub status: String,
    pub error_text: String,
}

impl MetaStore {
    pub fn upsert_bulochka_upload(&self, rec: &BulochkaUploadRecord) -> Result<()> {
        let conn = self.conn();
        let now = now_unix_secs();
        conn.execute(
            "INSERT INTO bulochka_uploads (
                remote_upload_id, name, subject_label, hero_player_id, hero_nick,
                status, hands_sent, hands_parsed, mistakes_count, charged_hands,
                error_text, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(remote_upload_id) DO UPDATE SET
                name = excluded.name,
                subject_label = CASE WHEN excluded.subject_label != '' THEN excluded.subject_label ELSE bulochka_uploads.subject_label END,
                hero_player_id = CASE WHEN excluded.hero_player_id != 0 THEN excluded.hero_player_id ELSE bulochka_uploads.hero_player_id END,
                hero_nick = CASE WHEN excluded.hero_nick != '' THEN excluded.hero_nick ELSE bulochka_uploads.hero_nick END,
                status = excluded.status,
                hands_sent = CASE WHEN excluded.hands_sent > 0 THEN excluded.hands_sent ELSE bulochka_uploads.hands_sent END,
                hands_parsed = CASE WHEN excluded.hands_parsed > 0 THEN excluded.hands_parsed ELSE bulochka_uploads.hands_parsed END,
                mistakes_count = excluded.mistakes_count,
                charged_hands = CASE WHEN excluded.charged_hands > 0 THEN excluded.charged_hands ELSE bulochka_uploads.charged_hands END,
                error_text = excluded.error_text,
                updated_at = excluded.updated_at",
            params![
                rec.remote_upload_id,
                rec.name,
                rec.subject_label,
                rec.hero_player_id as i64,
                rec.hero_nick,
                rec.status,
                rec.hands_sent as i64,
                rec.hands_parsed as i64,
                rec.mistakes_count as i64,
                rec.charged_hands as i64,
                rec.error_text,
                if rec.created_at > 0 { rec.created_at } else { now },
                if rec.updated_at > 0 { rec.updated_at } else { now },
            ],
        )?;
        Ok(())
    }

    pub fn list_bulochka_uploads(&self, limit: usize) -> Result<Vec<BulochkaUploadRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT remote_upload_id, name, subject_label, hero_player_id, hero_nick,
                    status, hands_sent, hands_parsed, mistakes_count, charged_hands,
                    error_text, created_at, updated_at
             FROM bulochka_uploads
             ORDER BY created_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit.max(1) as i64], map_bulochka_upload_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_bulochka_upload(&self, remote_upload_id: &str) -> Result<Option<BulochkaUploadRecord>> {
        let conn = self.conn();
        let row = conn
            .query_row(
                "SELECT remote_upload_id, name, subject_label, hero_player_id, hero_nick,
                        status, hands_sent, hands_parsed, mistakes_count, charged_hands,
                        error_text, created_at, updated_at
                 FROM bulochka_uploads
                 WHERE remote_upload_id = ?1",
                params![remote_upload_id],
                map_bulochka_upload_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn record_bulochka_sent_hands(
        &self,
        hero_player_id: u64,
        remote_upload_id: &str,
        items: &[(u64, String)],
    ) -> Result<usize> {
        let entries: Vec<(u64, u64, String)> = items
            .iter()
            .map(|(uid, room_hid)| (*uid, hero_player_id, room_hid.clone()))
            .collect();
        self.record_bulochka_sent_hands_entries(remote_upload_id, &entries)
    }

    /// Record sent hands with per-hand `hero_player_id` (critical for multi-room Aliases).
    pub fn record_bulochka_sent_hands_entries(
        &self,
        remote_upload_id: &str,
        entries: &[(u64, u64, String)],
    ) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn();
        let now = now_unix_secs();
        let tx = conn.transaction()?;
        let mut inserted = 0usize;
        {
            // A row owned by another live upload keeps its owner: a later failed re-send
            // must not take over (and then release) hands charged by an earlier upload.
            let mut stmt = tx.prepare_cached(
                "INSERT INTO bulochka_sent_hands (
                    hand_uid, hero_player_id, remote_upload_id, room_hand_id, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(hand_uid, hero_player_id) DO UPDATE SET
                    remote_upload_id = excluded.remote_upload_id,
                    room_hand_id = excluded.room_hand_id
                 WHERE bulochka_sent_hands.remote_upload_id = excluded.remote_upload_id
                    OR NOT EXISTS (
                        SELECT 1 FROM bulochka_uploads u
                        WHERE u.remote_upload_id = bulochka_sent_hands.remote_upload_id
                          AND NOT (
                              LOWER(u.status) = 'error'
                              AND u.charged_hands = 0
                              AND u.hands_parsed = 0
                          )
                    )",
            )?;
            for (uid, hero_pid, room_hid) in entries {
                stmt.execute(params![
                    *uid as i64,
                    *hero_pid as i64,
                    remote_upload_id,
                    room_hid,
                    now,
                ])?;
                inserted += 1;
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    pub fn delete_bulochka_sent_hands_for_upload(
        &self,
        remote_upload_id: &str,
    ) -> Result<usize> {
        let conn = self.conn();
        let deleted = conn.execute(
            "DELETE FROM bulochka_sent_hands WHERE remote_upload_id = ?1",
            params![remote_upload_id],
        )?;
        Ok(deleted)
    }

    pub fn get_bulochka_sent_hand_uids(&self, hero_player_id: u64) -> Result<HashSet<u64>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT s.hand_uid
             FROM bulochka_sent_hands s
             LEFT JOIN bulochka_uploads u ON u.remote_upload_id = s.remote_upload_id
             WHERE s.hero_player_id = ?1
               AND NOT (
                   LOWER(COALESCE(u.status, '')) = 'error'
                   AND COALESCE(u.charged_hands, 0) = 0
                   AND COALESCE(u.hands_parsed, 0) = 0
               )",
        )?;
        let rows = stmt
            .query_map(params![hero_player_id as i64], |r| {
                Ok(r.get::<_, i64>(0)?.max(0) as u64)
            })?
            .collect::<std::result::Result<HashSet<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_all_bulochka_sent_hand_uids(&self) -> Result<Vec<u64>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT s.hand_uid
             FROM bulochka_sent_hands s
             LEFT JOIN bulochka_uploads u ON u.remote_upload_id = s.remote_upload_id
             WHERE NOT (
                   LOWER(COALESCE(u.status, '')) = 'error'
                   AND COALESCE(u.charged_hands, 0) = 0
                   AND COALESCE(u.hands_parsed, 0) = 0
               )",
        )?;
        let rows = stmt
            .query_map([], |r| Ok(r.get::<_, i64>(0)?.max(0) as u64))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn lookup_bulochka_hand_uid_by_room_id(
        &self,
        hero_player_id: Option<u64>,
        room_hand_id: &str,
    ) -> Result<Option<u64>> {
        let slice_buf = hero_player_id.map(|p| [p]);
        Ok(self
            .lookup_bulochka_sent_hand_by_room_id(
                slice_buf.as_ref().map(|a| a.as_slice()),
                room_hand_id,
            )?
            .map(|(uid, _)| uid))
    }

    /// Look up `(hand_uid, hero_player_id)` for a synced remote `room_hand_id`,
    /// preferring exact matches among `hero_player_ids` (supporting multi-room Aliases).
    pub fn lookup_bulochka_sent_hand_by_room_id(
        &self,
        hero_player_ids: Option<&[u64]>,
        room_hand_id: &str,
    ) -> Result<Option<(u64, u64)>> {
        let conn = self.conn();
        if let Some(pids) = hero_player_ids.filter(|s| !s.is_empty()) {
            let mut vals: Vec<rusqlite::types::Value> =
                vec![rusqlite::types::Value::Text(room_hand_id.to_string())];
            let phs: Vec<String> = pids
                .iter()
                .map(|&p| {
                    vals.push(rusqlite::types::Value::Integer(p as i64));
                    format!("?{}", vals.len())
                })
                .collect();
            let sql = format!(
                "SELECT hand_uid, hero_player_id FROM bulochka_sent_hands
                 WHERE room_hand_id = ?1 AND hero_player_id IN ({})
                 ORDER BY created_at DESC LIMIT 1",
                phs.join(",")
            );
            let hit = conn
                .query_row(&sql, rusqlite::params_from_iter(vals.iter()), |r| {
                    Ok((
                        r.get::<_, i64>(0)?.max(0) as u64,
                        r.get::<_, i64>(1)?.max(0) as u64,
                    ))
                })
                .optional()?;
            if hit.is_some() {
                return Ok(hit);
            }
        }
        let hit = conn
            .query_row(
                "SELECT hand_uid, hero_player_id FROM bulochka_sent_hands
                 WHERE room_hand_id = ?1
                 ORDER BY created_at DESC LIMIT 1",
                params![room_hand_id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?.max(0) as u64,
                        r.get::<_, i64>(1)?.max(0) as u64,
                    ))
                },
            )
            .optional()?;
        Ok(hit)
    }

    pub fn upsert_bulochka_hand_eval(&self, rec: &BulochkaHandEvalRecord) -> Result<()> {
        self.upsert_bulochka_hand_eval_with_flags(rec, false)
    }

    pub fn upsert_bulochka_hand_eval_with_flags(
        &self,
        rec: &BulochkaHandEvalRecord,
        overwrite_flags: bool,
    ) -> Result<()> {
        let conn = self.conn();
        let now = now_unix_secs();
        let overwrite_flag_int = i64::from(overwrite_flags);
        conn.execute(
            "INSERT INTO bulochka_hand_evals (
                hand_uid, hero_player_id, source, worst_zone, primary_topic,
                primary_street, hero_dec_index, min_hero_prob, reviewed, starred,
                payload_json, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(hand_uid, hero_player_id) DO UPDATE SET
                source = CASE
                    WHEN bulochka_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate'
                        THEN bulochka_hand_evals.source
                    ELSE excluded.source
                END,
                worst_zone = CASE
                    WHEN bulochka_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate'
                        THEN bulochka_hand_evals.worst_zone
                    ELSE excluded.worst_zone
                END,
                primary_topic = CASE WHEN excluded.primary_topic != '' THEN excluded.primary_topic ELSE bulochka_hand_evals.primary_topic END,
                primary_street = CASE
                    WHEN bulochka_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate'
                        THEN bulochka_hand_evals.primary_street
                    ELSE excluded.primary_street
                END,
                hero_dec_index = CASE
                    WHEN bulochka_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate'
                        THEN bulochka_hand_evals.hero_dec_index
                    ELSE excluded.hero_dec_index
                END,
                min_hero_prob = CASE
                    WHEN bulochka_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate'
                        THEN bulochka_hand_evals.min_hero_prob
                    ELSE excluded.min_hero_prob
                END,
                reviewed = CASE
                    WHEN ?13 != 0 THEN
                        CASE WHEN bulochka_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate'
                            THEN bulochka_hand_evals.reviewed
                            ELSE excluded.reviewed
                        END
                    WHEN excluded.reviewed != 0 THEN 1
                    ELSE bulochka_hand_evals.reviewed
                END,
                starred = CASE
                    WHEN ?13 != 0 THEN
                        CASE WHEN bulochka_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate'
                            THEN bulochka_hand_evals.starred
                            ELSE excluded.starred
                        END
                    WHEN excluded.starred != 0 THEN 1
                    ELSE bulochka_hand_evals.starred
                END,
                payload_json = CASE
                    WHEN bulochka_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate'
                        THEN bulochka_hand_evals.payload_json
                    ELSE excluded.payload_json
                END,
                updated_at = MAX(bulochka_hand_evals.updated_at, excluded.updated_at)",
            params![
                rec.hand_uid as i64,
                rec.hero_player_id as i64,
                rec.source,
                rec.worst_zone,
                rec.primary_topic,
                rec.primary_street,
                rec.hero_dec_index as i64,
                rec.min_hero_prob,
                i64::from(rec.reviewed),
                i64::from(rec.starred),
                rec.payload_json,
                if rec.updated_at > 0 { rec.updated_at } else { now },
                overwrite_flag_int,
            ],
        )?;
        Ok(())
    }

    pub fn get_bulochka_hand_eval(
        &self,
        hand_uid: u64,
        hero_player_id: Option<u64>,
    ) -> Result<Option<BulochkaHandEvalRecord>> {
        let conn = self.conn();
        if let Some(pid) = hero_player_id.filter(|&p| p > 0) {
            let exact = conn
                .query_row(
                    "SELECT hand_uid, hero_player_id, source, worst_zone, primary_topic,
                            primary_street, hero_dec_index, min_hero_prob, reviewed, starred,
                            payload_json, updated_at
                     FROM bulochka_hand_evals
                     WHERE hand_uid = ?1 AND hero_player_id = ?2",
                    params![hand_uid as i64, pid as i64],
                    map_bulochka_eval_row,
                )
                .optional()?;
            if exact.is_some() {
                return Ok(exact);
            }
            // Only fall back to legacy anonymous (`hero_player_id = 0`) rows; NEVER return another player's eval!
            let legacy = conn
                .query_row(
                    "SELECT hand_uid, hero_player_id, source, worst_zone, primary_topic,
                            primary_street, hero_dec_index, min_hero_prob, reviewed, starred,
                            payload_json, updated_at
                     FROM bulochka_hand_evals
                     WHERE hand_uid = ?1 AND hero_player_id = 0
                     ORDER BY updated_at DESC LIMIT 1",
                    params![hand_uid as i64],
                    map_bulochka_eval_row,
                )
                .optional()?;
            return Ok(legacy);
        }
        let any = conn
            .query_row(
                "SELECT hand_uid, hero_player_id, source, worst_zone, primary_topic,
                        primary_street, hero_dec_index, min_hero_prob, reviewed, starred,
                        payload_json, updated_at
                 FROM bulochka_hand_evals
                 WHERE hand_uid = ?1
                 ORDER BY updated_at DESC LIMIT 1",
                params![hand_uid as i64],
                map_bulochka_eval_row,
            )
            .optional()?;
        Ok(any)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_bulochka_hand_evals(
        &self,
        hero_player_id: Option<u64>,
        zone: Option<&str>,
        topic: Option<&str>,
        street: Option<&str>,
        only_unreviewed: bool,
        only_starred: bool,
        limit: usize,
        offset: usize,
    ) -> Result<(u64, Vec<BulochkaHandEvalRecord>)> {
        let slice_buf = hero_player_id.map(|p| [p]);
        self.list_bulochka_hand_evals_for_players(
            slice_buf.as_ref().map(|a| a.as_slice()),
            zone,
            topic,
            street,
            only_unreviewed,
            only_starred,
            limit,
            offset,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_bulochka_hand_evals_for_players(
        &self,
        hero_player_ids: Option<&[u64]>,
        zone: Option<&str>,
        topic: Option<&str>,
        street: Option<&str>,
        only_unreviewed: bool,
        only_starred: bool,
        limit: usize,
        offset: usize,
    ) -> Result<(u64, Vec<BulochkaHandEvalRecord>)> {
        let conn = self.conn();
        let mut conds: Vec<String> = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(pids) = hero_player_ids {
            if pids.is_empty() {
                return Ok((0, Vec::new()));
            }
            if pids.len() == 1 {
                conds.push(format!("hero_player_id = ?{}", vals.len() + 1));
                vals.push(rusqlite::types::Value::Integer(pids[0] as i64));
            } else {
                let phs: Vec<String> = pids
                    .iter()
                    .map(|&p| {
                        vals.push(rusqlite::types::Value::Integer(p as i64));
                        format!("?{}", vals.len())
                    })
                    .collect();
                conds.push(format!("hero_player_id IN ({})", phs.join(",")));
            }
        }
        match zone {
            Some("10") | Some("<10%") => {
                conds.push("worst_zone = '<10%'".to_string());
            }
            Some("10-20") | Some("10-20%") => {
                conds.push("worst_zone = '10-20%'".to_string());
            }
            Some("20") | Some("<20%") | Some("mistakes") => {
                conds.push("worst_zone IN ('<10%', '10-20%')".to_string());
            }
            Some("all") | None => {}
            Some(other) => {
                conds.push(format!("worst_zone = ?{}", vals.len() + 1));
                vals.push(rusqlite::types::Value::Text(other.to_string()));
            }
        }
        if let Some(t) = topic.filter(|s| !s.trim().is_empty()) {
            conds.push(format!("primary_topic = ?{}", vals.len() + 1));
            vals.push(rusqlite::types::Value::Text(t.trim().to_string()));
        }
        if let Some(st) = street.filter(|s| !s.trim().is_empty()) {
            conds.push(format!("primary_street = ?{}", vals.len() + 1));
            vals.push(rusqlite::types::Value::Text(st.trim().to_string()));
        }
        if only_unreviewed {
            conds.push("reviewed = 0".to_string());
        }
        if only_starred {
            conds.push("starred = 1".to_string());
        }
        let where_sql = if conds.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conds.join(" AND "))
        };
        let count_sql = format!("SELECT COUNT(*) FROM bulochka_hand_evals {where_sql}");
        let total: i64 = conn.query_row(
            &count_sql,
            rusqlite::params_from_iter(vals.iter()),
            |r| r.get(0),
        )?;

        let lim_idx = vals.len() + 1;
        let off_idx = vals.len() + 2;
        vals.push(rusqlite::types::Value::Integer(limit.clamp(1, 10_000) as i64));
        vals.push(rusqlite::types::Value::Integer(offset as i64));
        let select_sql = format!(
            "SELECT hand_uid, hero_player_id, source, worst_zone, primary_topic,
                    primary_street, hero_dec_index, min_hero_prob, reviewed, starred,
                    payload_json, updated_at
             FROM bulochka_hand_evals
             {where_sql}
             ORDER BY starred DESC,
                      CASE worst_zone WHEN '<10%' THEN 0 WHEN '10-20%' THEN 1 ELSE 2 END ASC,
                      min_hero_prob ASC,
                      updated_at DESC
             LIMIT ?{lim_idx} OFFSET ?{off_idx}"
        );
        let mut stmt = conn.prepare(&select_sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(vals.iter()), map_bulochka_eval_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok((total.max(0) as u64, rows))
    }

    pub fn mark_bulochka_hand_eval(
        &self,
        hand_uid: u64,
        hero_player_id: Option<u64>,
        reviewed: Option<bool>,
        starred: Option<bool>,
    ) -> Result<bool> {
        let conn = self.conn();
        let now = now_unix_secs();
        let mut sets = vec!["updated_at = ?1".to_string()];
        let mut vals: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Integer(now)];
        if let Some(rv) = reviewed {
            sets.push(format!("reviewed = ?{}", vals.len() + 1));
            vals.push(rusqlite::types::Value::Integer(i64::from(rv)));
        }
        if let Some(st) = starred {
            sets.push(format!("starred = ?{}", vals.len() + 1));
            vals.push(rusqlite::types::Value::Integer(i64::from(st)));
        }
        let uid_idx = vals.len() + 1;
        vals.push(rusqlite::types::Value::Integer(hand_uid as i64));
        let sql = if let Some(pid) = hero_player_id {
            let pid_idx = vals.len() + 1;
            vals.push(rusqlite::types::Value::Integer(pid as i64));
            format!(
                "UPDATE bulochka_hand_evals SET {} WHERE hand_uid = ?{uid_idx} AND hero_player_id = ?{pid_idx}",
                sets.join(", ")
            )
        } else {
            format!(
                "UPDATE bulochka_hand_evals SET {} WHERE hand_uid = ?{uid_idx}",
                sets.join(", ")
            )
        };
        let n = conn.execute(&sql, rusqlite::params_from_iter(vals.iter()))?;
        Ok(n > 0)
    }

    /// Prune stale `source != 'evaluate'` cabinet Vychitka eval rows in this `.pddb` when synced
    /// months are refreshed (e.g. V7 -> V9.1 model upgrades remove resolved flags). Never touches
    /// `'evaluate'` or non-cabinet local uploads/Study Sets recorded in `bulochka_sent_hands`.
    pub fn prune_stale_cabinet_hand_evals(
        &self,
        months: &[String],
        hero_pids: &[u64],
        keep_pairs: &HashSet<(u64, u64)>,
        full_prune: bool,
    ) -> Result<usize> {
        if !full_prune && months.is_empty() {
            return Ok(0);
        }
        if hero_pids.is_empty() && full_prune {
            return Ok(0);
        }
        #[derive(Deserialize)]
        struct MonthOnly {
            #[serde(default)]
            month: Option<String>,
        }
        let month_set: HashSet<&str> = months
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        let mut conn = self.conn();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        let mut where_sql = String::from(
            "source != 'evaluate' AND NOT EXISTS (
                 SELECT 1 FROM bulochka_sent_hands s
                 WHERE s.hand_uid = bulochka_hand_evals.hand_uid
                   AND (s.hero_player_id = bulochka_hand_evals.hero_player_id OR bulochka_hand_evals.hero_player_id = 0)
                   AND s.remote_upload_id != ''
                   AND s.remote_upload_id != 'cabinet'
             )",
        );
        if !hero_pids.is_empty() {
            let phs: Vec<String> = hero_pids
                .iter()
                .map(|&pid| {
                    vals.push(rusqlite::types::Value::Integer(pid as i64));
                    format!("?{}", vals.len())
                })
                .collect();
            where_sql.push_str(&format!(" AND hero_player_id IN ({})", phs.join(",")));
        }
        let sql = format!(
            "SELECT hand_uid, hero_player_id, payload_json
             FROM bulochka_hand_evals
             WHERE {where_sql}"
        );
        let to_delete: Vec<(i64, i64)> = {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(vals.iter()), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            let mut del = Vec::new();
            for row_res in rows {
                let (uid_i64, pid_i64, payload_json) = row_res?;
                let uid = uid_i64.max(0) as u64;
                let pid = pid_i64.max(0) as u64;
                if keep_pairs.contains(&(uid, pid))
                    || (pid == 0 && keep_pairs.iter().any(|&(u, _)| u == uid))
                {
                    continue;
                }
                if full_prune {
                    del.push((uid_i64, pid_i64));
                } else if let Ok(parsed) = serde_json::from_str::<MonthOnly>(&payload_json) {
                    if parsed
                        .month
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|m| month_set.contains(m))
                    {
                        del.push((uid_i64, pid_i64));
                    }
                }
            }
            del
        };
        if to_delete.is_empty() {
            return Ok(0);
        }
        let tx = conn.transaction()?;
        {
            let mut del_stmt = tx.prepare(
                "DELETE FROM bulochka_hand_evals WHERE hand_uid = ?1 AND hero_player_id = ?2",
            )?;
            for &(uid_i64, pid_i64) in &to_delete {
                del_stmt.execute(params![uid_i64, pid_i64])?;
            }
        }
        tx.commit()?;
        Ok(to_delete.len())
    }

    pub fn get_bulochka_badges_for_hands(
        &self,
        hand_uids: &[u64],
        hero_player_id: Option<u64>,
    ) -> Result<Vec<BulochkaBadgeRecord>> {
        let slice_buf = hero_player_id.map(|p| [p]);
        self.get_bulochka_badges_for_hands_players(
            hand_uids,
            slice_buf.as_ref().map(|a| a.as_slice()),
        )
    }

    pub fn get_bulochka_badges_for_hands_players(
        &self,
        hand_uids: &[u64],
        hero_player_ids: Option<&[u64]>,
    ) -> Result<Vec<BulochkaBadgeRecord>> {
        Ok(self
            .get_bulochka_badges_with_meta_for_hands_players(hand_uids, hero_player_ids)?
            .into_iter()
            .map(|r| r.badge)
            .collect())
    }

    pub fn get_bulochka_badges_with_meta_for_hands_players(
        &self,
        hand_uids: &[u64],
        hero_player_ids: Option<&[u64]>,
    ) -> Result<Vec<BulochkaLocalBadgeRow>> {
        if hand_uids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn();
        let capped: Vec<u64> = hand_uids.iter().copied().take(500).collect();
        let placeholders = (0..capped.len())
            .map(|i| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(",");
        let mut vals: Vec<rusqlite::types::Value> = capped
            .iter()
            .map(|&u| rusqlite::types::Value::Integer(u as i64))
            .collect();
        let hero_clause = if let Some(pids) = hero_player_ids.filter(|s| !s.is_empty()) {
            let phs: Vec<String> = pids
                .iter()
                .map(|&p| {
                    vals.push(rusqlite::types::Value::Integer(p as i64));
                    format!("?{}", vals.len())
                })
                .collect();
            format!(
                " AND (e.hero_player_id IN ({}) OR e.hero_player_id = 0)",
                phs.join(",")
            )
        } else {
            String::new()
        };
        let sql = format!(
            "SELECT e.hand_uid, e.hero_player_id, e.worst_zone, e.primary_topic,
                    e.primary_street, e.hero_dec_index, e.min_hero_prob, e.reviewed, e.starred,
                    EXISTS(
                        SELECT 1 FROM bulochka_hand_asks a
                        WHERE a.hand_uid = e.hand_uid
                          AND a.status = 'done'
                          AND (e.hero_player_id = 0 OR a.hero_player_id = 0 OR a.hero_player_id = e.hero_player_id)
                    ) AS has_ask,
                    e.source, e.updated_at, e.payload_json
             FROM bulochka_hand_evals e
             WHERE e.hand_uid IN ({placeholders}){hero_clause}
             ORDER BY (e.hero_player_id > 0) ASC, e.updated_at ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt
            .query_map(rusqlite::params_from_iter(vals.iter()), |r| {
                let payload_str = r
                    .get_ref(12)
                    .ok()
                    .and_then(|v| v.as_str().ok());
                let model_ver = payload_str
                    .map(crate::bulochka_cabinet::extract_json_model_ver)
                    .unwrap_or(0);
                let payload_hero = payload_str
                    .and_then(crate::bulochka_cabinet::extract_json_hero_nick);
                Ok(BulochkaLocalBadgeRow {
                    badge: BulochkaBadgeRecord {
                        hand_uid: r.get::<_, i64>(0)?.max(0) as u64,
                        hero_player_id: r.get::<_, i64>(1)?.max(0) as u64,
                        worst_zone: r.get(2)?,
                        primary_topic: r.get(3)?,
                        primary_street: r.get(4)?,
                        hero_dec_index: r.get::<_, i64>(5)?.max(0) as u32,
                        min_hero_prob: r.get(6)?,
                        reviewed: r.get::<_, i64>(7)? != 0,
                        starred: r.get::<_, i64>(8)? != 0,
                        has_ask: r.get::<_, i64>(9)? != 0,
                    },
                    source: r.get(10)?,
                    updated_at: r.get(11)?,
                    model_ver,
                    payload_hero,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        // Also include hands that only have a completed Bulochka Ask thread (even without model eval),
        // keyed per `(hand_uid, hero_player_id)` so one player's eval never hides another player's ask.
        let have: HashSet<(u64, u64)> = rows
            .iter()
            .map(|b| (b.badge.hand_uid, b.badge.hero_player_id))
            .collect();
        let ask_hero_clause = hero_clause.replace("e.hero_player_id", "hero_player_id");
        let ask_sql = format!(
            "SELECT DISTINCT hand_uid, hero_player_id FROM bulochka_hand_asks
             WHERE hand_uid IN ({placeholders}) AND status = 'done'{ask_hero_clause}"
        );
        let mut ask_stmt = conn.prepare(&ask_sql)?;
        let ask_rows = ask_stmt
            .query_map(
                rusqlite::params_from_iter(vals.iter()),
                |r| Ok((r.get::<_, i64>(0)?.max(0) as u64, r.get::<_, i64>(1)?.max(0) as u64)),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (uid, pid) in ask_rows {
            if !have.contains(&(uid, pid)) {
                rows.push(BulochkaLocalBadgeRow {
                    badge: BulochkaBadgeRecord {
                        hand_uid: uid,
                        hero_player_id: pid,
                        worst_zone: "ask".to_string(),
                        primary_topic: String::new(),
                        primary_street: String::new(),
                        hero_dec_index: 0,
                        min_hero_prob: 1.0,
                        reviewed: false,
                        starred: false,
                        has_ask: true,
                    },
                    source: String::new(),
                    updated_at: 0,
                    model_ver: 0,
                    payload_hero: None,
                });
            }
        }
        Ok(rows)
    }

    pub fn upsert_bulochka_hand_ask(&self, rec: &BulochkaHandAskRecord) -> Result<()> {
        let conn = self.conn();
        let now = now_unix_secs();
        conn.execute(
            "INSERT INTO bulochka_hand_asks (
                ask_id, hand_uid, hero_player_id, thread_id, model, effort,
                prompt_text, status, answer_md, answered_by, price_credits,
                error_text, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(ask_id) DO UPDATE SET
                thread_id = CASE WHEN excluded.thread_id != '' THEN excluded.thread_id ELSE bulochka_hand_asks.thread_id END,
                status = excluded.status,
                answer_md = CASE WHEN excluded.answer_md != '' THEN excluded.answer_md ELSE bulochka_hand_asks.answer_md END,
                answered_by = CASE WHEN excluded.answered_by != '' THEN excluded.answered_by ELSE bulochka_hand_asks.answered_by END,
                error_text = excluded.error_text,
                updated_at = excluded.updated_at",
            params![
                rec.ask_id,
                rec.hand_uid as i64,
                rec.hero_player_id as i64,
                rec.thread_id,
                rec.model,
                rec.effort,
                rec.prompt_text,
                rec.status,
                rec.answer_md,
                rec.answered_by,
                rec.price_credits as i64,
                rec.error_text,
                if rec.created_at > 0 { rec.created_at } else { now },
                if rec.updated_at > 0 { rec.updated_at } else { now },
            ],
        )?;
        Ok(())
    }

    pub fn list_bulochka_hand_asks(&self, hand_uid: u64) -> Result<Vec<BulochkaHandAskRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT ask_id, hand_uid, hero_player_id, thread_id, model, effort,
                    prompt_text, status, answer_md, answered_by, price_credits,
                    error_text, created_at, updated_at
             FROM bulochka_hand_asks
             WHERE hand_uid = ?1
             ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![hand_uid as i64], map_bulochka_ask_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_bulochka_hand_ask(&self, ask_id: &str) -> Result<Option<BulochkaHandAskRecord>> {
        let conn = self.conn();
        let row = conn
            .query_row(
                "SELECT ask_id, hand_uid, hero_player_id, thread_id, model, effort,
                        prompt_text, status, answer_md, answered_by, price_credits,
                        error_text, created_at, updated_at
                 FROM bulochka_hand_asks
                 WHERE ask_id = ?1",
                params![ask_id],
                map_bulochka_ask_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_all_bulochka_hand_asks(&self, limit: usize) -> Result<Vec<BulochkaHandAskRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT ask_id, hand_uid, hero_player_id, thread_id, model, effort,
                    prompt_text, status, answer_md, answered_by, price_credits,
                    error_text, created_at, updated_at
             FROM bulochka_hand_asks
             ORDER BY created_at ASC, ask_id ASC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit.max(1) as i64], map_bulochka_ask_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_bulochka_study_set(&self, rec: &BulochkaStudySetRecord) -> Result<()> {
        if !self.has_bulochka_study_tables {
            return Ok(());
        }
        let conn = self.conn();
        let now = now_unix_secs();
        conn.execute(
            "INSERT INTO bulochka_study_sets (
                set_id, name, mode, subject_label, hero_player_id, alias_id,
                focus_street, stat_id, remote_upload_id, status,
                total_hands, done_hands, cached_hands, failed_hands, charged_hands,
                error_text, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
             ON CONFLICT(set_id) DO UPDATE SET
                name = excluded.name,
                remote_upload_id = CASE WHEN excluded.remote_upload_id != '' THEN excluded.remote_upload_id ELSE bulochka_study_sets.remote_upload_id END,
                status = excluded.status,
                total_hands = excluded.total_hands,
                done_hands = excluded.done_hands,
                cached_hands = excluded.cached_hands,
                failed_hands = excluded.failed_hands,
                charged_hands = excluded.charged_hands,
                error_text = excluded.error_text,
                updated_at = excluded.updated_at",
            params![
                rec.set_id,
                rec.name,
                rec.mode,
                rec.subject_label,
                rec.hero_player_id as i64,
                rec.alias_id,
                rec.focus_street,
                rec.stat_id,
                rec.remote_upload_id,
                rec.status,
                rec.total_hands as i64,
                rec.done_hands as i64,
                rec.cached_hands as i64,
                rec.failed_hands as i64,
                rec.charged_hands as i64,
                rec.error_text,
                if rec.created_at > 0 { rec.created_at } else { now },
                if rec.updated_at > 0 { rec.updated_at } else { now },
            ],
        )?;
        Ok(())
    }

    pub fn get_bulochka_study_set(&self, set_id: &str) -> Result<Option<BulochkaStudySetRecord>> {
        if !self.has_bulochka_study_tables {
            return Ok(None);
        }
        let conn = self.conn();
        let row = conn
            .query_row(
                "SELECT set_id, name, mode, subject_label, hero_player_id, alias_id,
                        focus_street, stat_id, remote_upload_id, status,
                        total_hands, done_hands, cached_hands, failed_hands, charged_hands,
                        error_text, created_at, updated_at
                 FROM bulochka_study_sets
                 WHERE set_id = ?1",
                params![set_id],
                map_bulochka_study_set_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_bulochka_study_sets(&self, limit: usize) -> Result<Vec<BulochkaStudySetRecord>> {
        if !self.has_bulochka_study_tables {
            return Ok(Vec::new());
        }
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT set_id, name, mode, subject_label, hero_player_id, alias_id,
                    focus_street, stat_id, remote_upload_id, status,
                    total_hands, done_hands, cached_hands, failed_hands, charged_hands,
                    error_text, created_at, updated_at
             FROM bulochka_study_sets
             ORDER BY created_at DESC, updated_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit.max(1) as i64], map_bulochka_study_set_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_bulochka_study_set(&self, set_id: &str) -> Result<bool> {
        if !self.has_bulochka_study_tables {
            return Ok(false);
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM bulochka_study_set_hands WHERE set_id = ?1",
            params![set_id],
        )?;
        let n = tx.execute(
            "DELETE FROM bulochka_study_sets WHERE set_id = ?1",
            params![set_id],
        )?;
        tx.commit()?;
        Ok(n > 0)
    }

    pub fn replace_bulochka_study_set_hands(
        &self,
        set_id: &str,
        items: &[BulochkaStudySetHandRecord],
    ) -> Result<()> {
        if !self.has_bulochka_study_tables {
            return Ok(());
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM bulochka_study_set_hands WHERE set_id = ?1",
            params![set_id],
        )?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO bulochka_study_set_hands (
                    set_id, ord, hand_uid, hero_player_id, status, error_text
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for item in items {
                stmt.execute(params![
                    item.set_id,
                    i64::from(item.ord),
                    item.hand_uid as i64,
                    item.hero_player_id as i64,
                    item.status,
                    item.error_text,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn update_bulochka_study_set_hand(
        &self,
        set_id: &str,
        hand_uid: u64,
        status: &str,
        error_text: &str,
    ) -> Result<()> {
        if !self.has_bulochka_study_tables {
            return Ok(());
        }
        let conn = self.conn();
        conn.execute(
            "UPDATE bulochka_study_set_hands
             SET status = ?3, error_text = ?4
             WHERE set_id = ?1 AND hand_uid = ?2",
            params![set_id, hand_uid as i64, status, error_text],
        )?;
        Ok(())
    }

    pub fn list_bulochka_study_set_hands(
        &self,
        set_id: &str,
    ) -> Result<Vec<BulochkaStudySetHandRecord>> {
        if !self.has_bulochka_study_tables {
            return Ok(Vec::new());
        }
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT set_id, ord, hand_uid, hero_player_id, status, error_text
             FROM bulochka_study_set_hands
             WHERE set_id = ?1
             ORDER BY ord ASC",
        )?;
        let rows = stmt
            .query_map(params![set_id], |r| {
                Ok(BulochkaStudySetHandRecord {
                    set_id: r.get(0)?,
                    ord: r.get::<_, i64>(1)?.max(0) as u32,
                    hand_uid: r.get::<_, i64>(2)?.max(0) as u64,
                    hero_player_id: r.get::<_, i64>(3)?.max(0) as u64,
                    status: r.get(4)?,
                    error_text: r.get(5)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_bulochka_hand_evals_all_for_uids(
        &self,
        hand_uids: &[u64],
        hero_player_ids: Option<&[u64]>,
    ) -> Result<HashMap<u64, Vec<BulochkaHandEvalRecord>>> {
        let mut out: HashMap<u64, Vec<BulochkaHandEvalRecord>> = HashMap::new();
        if hand_uids.is_empty() {
            return Ok(out);
        }
        let pid_set: Option<HashSet<u64>> = hero_player_ids
            .filter(|s| !s.is_empty())
            .map(|s| s.iter().copied().collect());
        let conn = self.conn();
        for chunk in hand_uids.chunks(400) {
            let placeholders = (0..chunk.len())
                .map(|i| format!("?{}", i + 1))
                .collect::<Vec<_>>()
                .join(",");
            let vals: Vec<rusqlite::types::Value> = chunk
                .iter()
                .map(|&u| rusqlite::types::Value::Integer(u as i64))
                .collect();
            let sql = format!(
                "SELECT hand_uid, hero_player_id, source, worst_zone, primary_topic,
                        primary_street, hero_dec_index, min_hero_prob, reviewed, starred,
                        payload_json, updated_at
                 FROM bulochka_hand_evals
                 WHERE hand_uid IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(vals.iter()), map_bulochka_eval_row)?;
            for row_res in rows {
                let rec = row_res?;
                if let Some(ref set) = pid_set {
                    if rec.hero_player_id != 0 && !set.contains(&rec.hero_player_id) {
                        continue;
                    }
                }
                out.entry(rec.hand_uid).or_default().push(rec);
            }
        }
        Ok(out)
    }

    pub fn get_bulochka_hand_evals_for_uids(
        &self,
        hand_uids: &[u64],
        hero_player_ids: Option<&[u64]>,
    ) -> Result<HashMap<u64, BulochkaHandEvalRecord>> {
        let pid_set: Option<HashSet<u64>> = hero_player_ids
            .filter(|s| !s.is_empty())
            .map(|s| s.iter().copied().collect());
        let all = self.get_bulochka_hand_evals_all_for_uids(hand_uids, hero_player_ids)?;
        let mut out: HashMap<u64, BulochkaHandEvalRecord> = HashMap::with_capacity(all.len());
        let rank_of = |r: &BulochkaHandEvalRecord| -> (u8, u8, i64) {
            let hero_hit = match &pid_set {
                Some(set) => u8::from(set.contains(&r.hero_player_id)),
                None => 1u8,
            };
            let eval_hit = u8::from(r.source == "evaluate");
            (hero_hit, eval_hit, r.updated_at)
        };
        for (uid, recs) in all {
            if let Some(best) = recs.into_iter().max_by_key(|r| rank_of(r)) {
                out.insert(uid, best);
            }
        }
        Ok(out)
    }

    pub fn list_bulochka_single_eval_hands(
        &self,
        hero_player_ids: Option<&[u64]>,
        limit: usize,
    ) -> Result<Vec<BulochkaHandEvalRecord>> {
        let conn = self.conn();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        let mut conds = vec!["source = 'evaluate'".to_string()];
        if let Some(pids) = hero_player_ids {
            if pids.is_empty() {
                return Ok(Vec::new());
            }
            if pids.len() == 1 {
                vals.push(rusqlite::types::Value::Integer(pids[0] as i64));
                conds.push(format!("hero_player_id = ?{}", vals.len()));
            } else {
                let phs: Vec<String> = pids
                    .iter()
                    .map(|&p| {
                        vals.push(rusqlite::types::Value::Integer(p as i64));
                        format!("?{}", vals.len())
                    })
                    .collect();
                conds.push(format!("hero_player_id IN ({})", phs.join(",")));
            }
        }
        vals.push(rusqlite::types::Value::Integer(limit.clamp(1, 5_000) as i64));
        let sql = format!(
            "SELECT hand_uid, hero_player_id, source, worst_zone, primary_topic,
                    primary_street, hero_dec_index, min_hero_prob, reviewed, starred,
                    payload_json, updated_at
             FROM bulochka_hand_evals
             WHERE {}
             ORDER BY updated_at DESC, hand_uid DESC
             LIMIT ?{}",
            conds.join(" AND "),
            vals.len()
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(vals.iter()), map_bulochka_eval_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn sync_bulochka_study_sets_for_upload(
        &self,
        remote_upload_id: &str,
        status: &str,
        done_hands: u64,
        charged_hands: u64,
        error_text: &str,
    ) -> Result<()> {
        if !self.has_bulochka_study_tables || remote_upload_id.trim().is_empty() {
            return Ok(());
        }
        let mut conn = self.conn();
        let now = now_unix_secs();
        let tx = conn.transaction()?;
        let set_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT set_id FROM bulochka_study_sets WHERE remote_upload_id = ?1",
            )?;
            stmt.query_map(params![remote_upload_id], |r| r.get::<_, String>(0))?
                .filter_map(|r| r.ok())
                .collect()
        };
        if !set_ids.is_empty() {
            tx.execute(
                "UPDATE bulochka_study_sets
                 SET status = ?2,
                     done_hands = CASE
                         WHEN ?2 = 'done' THEN total_hands
                         WHEN ?3 > 0 THEN MIN(total_hands, ?3)
                         ELSE done_hands
                     END,
                     charged_hands = CASE WHEN ?4 > 0 THEN ?4 ELSE charged_hands END,
                     error_text = ?5,
                     updated_at = ?6
                 WHERE remote_upload_id = ?1",
                params![
                    remote_upload_id,
                    status,
                    done_hands as i64,
                    charged_hands as i64,
                    error_text,
                    now,
                ],
            )?;
            if status == "done" || status == "error" {
                for sid in set_ids {
                    tx.execute(
                        "UPDATE bulochka_study_set_hands
                         SET status = ?2, error_text = ?3
                         WHERE set_id = ?1
                           AND status IN ('pending', 'running', 'queued', 'uploading', 'processing')",
                        params![sid, status, error_text],
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }
}

fn map_bulochka_study_set_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BulochkaStudySetRecord> {
    Ok(BulochkaStudySetRecord {
        set_id: r.get(0)?,
        name: r.get(1)?,
        mode: r.get(2)?,
        subject_label: r.get(3)?,
        hero_player_id: r.get::<_, i64>(4)?.max(0) as u64,
        alias_id: r.get(5)?,
        focus_street: r.get(6)?,
        stat_id: r.get(7)?,
        remote_upload_id: r.get(8)?,
        status: r.get(9)?,
        total_hands: r.get::<_, i64>(10)?.max(0) as u64,
        done_hands: r.get::<_, i64>(11)?.max(0) as u64,
        cached_hands: r.get::<_, i64>(12)?.max(0) as u64,
        failed_hands: r.get::<_, i64>(13)?.max(0) as u64,
        charged_hands: r.get::<_, i64>(14)?.max(0) as u64,
        error_text: r.get(15)?,
        created_at: r.get(16)?,
        updated_at: r.get(17)?,
    })
}

fn map_bulochka_upload_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BulochkaUploadRecord> {
    Ok(BulochkaUploadRecord {
        remote_upload_id: r.get(0)?,
        name: r.get(1)?,
        subject_label: r.get(2)?,
        hero_player_id: r.get::<_, i64>(3)?.max(0) as u64,
        hero_nick: r.get(4)?,
        status: r.get(5)?,
        hands_sent: r.get::<_, i64>(6)?.max(0) as u64,
        hands_parsed: r.get::<_, i64>(7)?.max(0) as u64,
        mistakes_count: r.get::<_, i64>(8)?.max(0) as u64,
        charged_hands: r.get::<_, i64>(9)?.max(0) as u64,
        error_text: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
    })
}

fn map_bulochka_eval_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BulochkaHandEvalRecord> {
    Ok(BulochkaHandEvalRecord {
        hand_uid: r.get::<_, i64>(0)?.max(0) as u64,
        hero_player_id: r.get::<_, i64>(1)?.max(0) as u64,
        source: r.get(2)?,
        worst_zone: r.get(3)?,
        primary_topic: r.get(4)?,
        primary_street: r.get(5)?,
        hero_dec_index: r.get::<_, i64>(6)?.max(0) as u32,
        min_hero_prob: r.get(7)?,
        reviewed: r.get::<_, i64>(8)? != 0,
        starred: r.get::<_, i64>(9)? != 0,
        payload_json: r.get(10)?,
        updated_at: r.get(11)?,
    })
}

fn map_bulochka_ask_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BulochkaHandAskRecord> {
    Ok(BulochkaHandAskRecord {
        ask_id: r.get(0)?,
        hand_uid: r.get::<_, i64>(1)?.max(0) as u64,
        hero_player_id: r.get::<_, i64>(2)?.max(0) as u64,
        thread_id: r.get(3)?,
        model: r.get(4)?,
        effort: r.get(5)?,
        prompt_text: r.get(6)?,
        status: r.get(7)?,
        answer_md: r.get(8)?,
        answered_by: r.get(9)?,
        price_credits: r.get::<_, i64>(10)?.max(0) as u32,
        error_text: r.get(11)?,
        created_at: r.get(12)?,
        updated_at: r.get(13)?,
    })
}

/// Legacy per-DB study sets & `/evaluate` payload read read-only from `<pddb>/meta.sqlite`.
#[derive(Clone, Debug, Default)]
pub struct LegacyStudyDbPayload {
    pub sets: Vec<BulochkaStudySetRecord>,
    pub set_hands: HashMap<String, Vec<BulochkaStudySetHandRecord>>,
    pub evals: Vec<BulochkaHandEvalRecord>,
    pub player_names: HashMap<u64, String>,
}

fn read_player_names_for_pids_conn(
    conn: &Connection,
    player_ids: &[u64],
) -> Result<HashMap<u64, String>> {
    let mut out = HashMap::new();
    if player_ids.is_empty() {
        return Ok(out);
    }
    let mut pids = player_ids.to_vec();
    pids.sort_unstable();
    pids.dedup();
    pids.retain(|&p| p > 0);
    for chunk in pids.chunks(400) {
        let phs = (0..chunk.len())
            .map(|i| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(",");
        let vals: Vec<rusqlite::types::Value> = chunk
            .iter()
            .map(|&p| rusqlite::types::Value::Integer(p as i64))
            .collect();
        let sql = format!("SELECT player_id, name FROM players WHERE player_id IN ({phs})");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(vals.iter()), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        for r in rows {
            if let Ok((pid, name)) = r {
                if pid > 0 {
                    out.insert(pid as u64, name);
                }
            }
        }
    }
    Ok(out)
}

/// Read-only inspection of `<db_path>/meta.sqlite` for legacy `bulochka_study_sets` and
/// `/evaluate` cache rows. Returns `Ok(None)` immediately when the DB has no study data,
/// touching ZERO segment files.
pub fn read_legacy_study_data_from_inactive_db(
    db_path: impl AsRef<Path>,
) -> Result<Option<LegacyStudyDbPayload>> {
    let meta_path = db_path.as_ref().join("meta.sqlite");
    if !meta_path.is_file() {
        return Ok(None);
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&meta_path, flags)?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(2_000));

    let table_exists = |name: &str| -> bool {
        conn.query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
            params![name],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .is_some()
    };

    let has_sets = table_exists("bulochka_study_sets");
    let has_set_hands = table_exists("bulochka_study_set_hands");
    let has_evals = table_exists("bulochka_hand_evals");
    if !has_sets && !has_evals {
        return Ok(None);
    }

    let sets: Vec<BulochkaStudySetRecord> = if has_sets {
        let mut stmt = conn.prepare(
            "SELECT set_id, name, mode, subject_label, hero_player_id, alias_id,
                    focus_street, stat_id, remote_upload_id, status,
                    total_hands, done_hands, cached_hands, failed_hands, charged_hands,
                    error_text, created_at, updated_at
             FROM bulochka_study_sets
             ORDER BY created_at DESC, updated_at DESC",
        )?;
        stmt.query_map([], map_bulochka_study_set_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };

    let mut set_hands: HashMap<String, Vec<BulochkaStudySetHandRecord>> = HashMap::new();
    let mut ref_uids: HashSet<u64> = HashSet::new();
    let mut pids: HashSet<u64> = HashSet::new();
    for s in &sets {
        if s.hero_player_id > 0 {
            pids.insert(s.hero_player_id);
        }
        if has_set_hands {
            let mut stmt = conn.prepare(
                "SELECT set_id, ord, hand_uid, hero_player_id, status, error_text
                 FROM bulochka_study_set_hands
                 WHERE set_id = ?1
                 ORDER BY ord ASC",
            )?;
            let rows: Vec<BulochkaStudySetHandRecord> = stmt
                .query_map(params![s.set_id], |r| {
                    Ok(BulochkaStudySetHandRecord {
                        set_id: r.get(0)?,
                        ord: r.get::<_, i64>(1)?.max(0) as u32,
                        hand_uid: r.get::<_, i64>(2)?.max(0) as u64,
                        hero_player_id: r.get::<_, i64>(3)?.max(0) as u64,
                        status: r.get(4)?,
                        error_text: r.get(5)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for hr in &rows {
                ref_uids.insert(hr.hand_uid);
                if hr.hero_player_id > 0 {
                    pids.insert(hr.hero_player_id);
                }
            }
            set_hands.insert(s.set_id.clone(), rows);
        }
    }

    let mut evals: Vec<BulochkaHandEvalRecord> = Vec::new();
    let mut seen_eval_keys: HashSet<(u64, u64)> = HashSet::new();
    if has_evals {
        let mut stmt = conn.prepare(
            "SELECT hand_uid, hero_player_id, source, worst_zone, primary_topic,
                    primary_street, hero_dec_index, min_hero_prob, reviewed, starred,
                    payload_json, updated_at
             FROM bulochka_hand_evals
             WHERE source = 'evaluate'
             ORDER BY updated_at DESC, hand_uid DESC
             LIMIT 5000",
        )?;
        let rows = stmt
            .query_map([], map_bulochka_eval_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for rec in rows {
            if seen_eval_keys.insert((rec.hand_uid, rec.hero_player_id)) {
                if rec.hero_player_id > 0 {
                    pids.insert(rec.hero_player_id);
                }
                evals.push(rec);
            }
        }

        if !ref_uids.is_empty() {
            let ref_vec: Vec<u64> = ref_uids.into_iter().collect();
            for chunk in ref_vec.chunks(400) {
                let phs = (0..chunk.len())
                    .map(|i| format!("?{}", i + 1))
                    .collect::<Vec<_>>()
                    .join(",");
                let vals: Vec<rusqlite::types::Value> = chunk
                    .iter()
                    .map(|&u| rusqlite::types::Value::Integer(u as i64))
                    .collect();
                let sql = format!(
                    "SELECT hand_uid, hero_player_id, source, worst_zone, primary_topic,
                            primary_street, hero_dec_index, min_hero_prob, reviewed, starred,
                            payload_json, updated_at
                     FROM bulochka_hand_evals
                     WHERE hand_uid IN ({phs})"
                );
                let mut st = conn.prepare(&sql)?;
                let rows = st.query_map(rusqlite::params_from_iter(vals.iter()), map_bulochka_eval_row)?;
                for r in rows {
                    let rec = r?;
                    if seen_eval_keys.insert((rec.hand_uid, rec.hero_player_id)) {
                        if rec.hero_player_id > 0 {
                            pids.insert(rec.hero_player_id);
                        }
                        evals.push(rec);
                    }
                }
            }
        }
    }

    if sets.is_empty() && evals.is_empty() {
        return Ok(None);
    }

    let pid_vec: Vec<u64> = pids.into_iter().collect();
    let player_names = read_player_names_for_pids_conn(&conn, &pid_vec).unwrap_or_default();

    Ok(Some(LegacyStudyDbPayload {
        sets,
        set_hands,
        evals,
        player_names,
    }))
}

/// Read all `bulochka_hand_asks` rows from another database's `meta.sqlite` (strictly read-only).
pub fn read_legacy_asks_from_inactive_db(
    db_path: impl AsRef<Path>,
) -> Result<Vec<BulochkaHandAskRecord>> {
    let meta_path = db_path.as_ref().join("meta.sqlite");
    if !meta_path.is_file() {
        return Ok(Vec::new());
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&meta_path, flags)?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(2_000));
    let has_asks: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='bulochka_hand_asks'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .is_some();
    if !has_asks {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT ask_id, hand_uid, hero_player_id, thread_id, model, effort,
                prompt_text, status, answer_md, answered_by, price_credits,
                error_text, created_at, updated_at
         FROM bulochka_hand_asks
         ORDER BY created_at ASC, ask_id ASC
         LIMIT 10000",
    )?;
    let rows = stmt
        .query_map([], map_bulochka_ask_row)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Read `player_id -> name` from an inactive database's `meta.sqlite::players` (strictly read-only).
pub fn read_player_names_from_inactive_db(
    db_path: impl AsRef<Path>,
    player_ids: &[u64],
) -> Result<HashMap<u64, String>> {
    if player_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let meta_path = db_path.as_ref().join("meta.sqlite");
    if !meta_path.is_file() {
        return Ok(HashMap::new());
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&meta_path, flags)?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(2_000));
    read_player_names_for_pids_conn(&conn, player_ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hand_bookmarks_crud_preserves_notes_and_orders_desc() {
        let dir = std::env::temp_dir().join(format!(
            "pd_meta_bookmarks_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("meta.sqlite");

        {
            let mut store = MetaStore::open_or_create(&db_path, false).unwrap();
            assert!(store.list_hand_bookmarks().unwrap().is_empty());

            // 1. Insert with note (no folder yet -> None)
            let b1 = store.upsert_hand_bookmark(101, Some(7), Some("Check river bluff"), None).unwrap();
            assert_eq!(b1.hand_uid, 101);
            assert_eq!(b1.target_player_id, Some(7));
            assert_eq!(b1.note, "Check river bluff");
            assert_eq!(b1.folder_id, None);

            // 2. Re-upsert with note=None preserves existing note and existing target_player_id
            let b1_pres = store.upsert_hand_bookmark(101, None, None, None).unwrap();
            assert_eq!(b1_pres.target_player_id, Some(7));
            assert_eq!(b1_pres.note, "Check river bluff");

            // 3. Explicit Some("") clears note; Some("updated") sets it
            let b1_upd = store.upsert_hand_bookmark(101, Some(9), Some("Updated note"), None).unwrap();
            assert_eq!(b1_upd.target_player_id, Some(9));
            assert_eq!(b1_upd.note, "Updated note");
            let b1_clr = store.upsert_hand_bookmark(101, None, Some(""), None).unwrap();
            assert_eq!(b1_clr.note, "");

            // 4. Insert second bookmark (higher hand_uid -> sorts first on equal timestamp)
            store.upsert_hand_bookmark(205, None, Some("Second spot"), None).unwrap();
            let listed = store.list_hand_bookmarks().unwrap();
            assert_eq!(listed.len(), 2);
            assert_eq!(listed[0].hand_uid, 205);
            assert_eq!(listed[1].hand_uid, 101);
            assert_eq!(store.get_hand_bookmark(101).unwrap().unwrap().target_player_id, Some(9));

            // 5. Folder CRUD: create, duplicate error, rename, assign/move, and delete-preserves-bookmarks
            let f1 = store.create_hand_bookmark_folder("Лишний второй баррель", "#e8b873").unwrap();
            assert!(store.create_hand_bookmark_folder("лишний второй баррель", "").is_err());
            let f1_ren = store.rename_hand_bookmark_folder(f1.folder_id, "Второй баррель на ривере", None).unwrap().unwrap();
            assert_eq!(f1_ren.name, "Второй баррель на ривере");

            let b1_f = store.upsert_hand_bookmark(101, None, None, Some(Some(f1.folder_id))).unwrap();
            assert_eq!(b1_f.folder_id, Some(f1.folder_id));
            // Re-upserting with folder_id=None MUST preserve existing folder assignment
            let b1_keep = store.upsert_hand_bookmark(101, None, Some("Updated again"), None).unwrap();
            assert_eq!(b1_keep.folder_id, Some(f1.folder_id));
            assert_eq!(store.move_hand_bookmarks_to_folder(&[205], Some(f1.folder_id)).unwrap(), 1);
            let folders = store.list_hand_bookmark_folders().unwrap();
            assert_eq!(folders.len(), 1);
            assert_eq!(folders[0].1, 2);

            // Deleting the folder MUST keep both bookmarks as Unfiled (`None`)
            assert!(store.delete_hand_bookmark_folder(f1.folder_id).unwrap());
            assert!(store.list_hand_bookmark_folders().unwrap().is_empty());
            assert_eq!(store.get_hand_bookmark(101).unwrap().unwrap().folder_id, None);
            assert_eq!(store.get_hand_bookmark(205).unwrap().unwrap().folder_id, None);
        }

        // 6. Reopen read-only and read-write: bookmarks persist across restarts
        {
            let ro = MetaStore::open_or_create(&db_path, true).unwrap();
            assert_eq!(ro.list_hand_bookmarks().unwrap().len(), 2);
        }
        {
            let mut rw = MetaStore::open_or_create(&db_path, false).unwrap();
            assert!(rw.delete_hand_bookmark(101).unwrap());
            assert!(!rw.delete_hand_bookmark(101).unwrap());
            assert_eq!(rw.list_hand_bookmarks().unwrap().len(), 1);
            assert_eq!(rw.clear_hand_bookmarks().unwrap(), 1);
            assert!(rw.list_hand_bookmarks().unwrap().is_empty());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_pre_v5066_hand_bookmarks_db_upgrades_safely() {
        let dir = std::env::temp_dir().join(format!(
            "pd_meta_legacy_bookmarks_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("meta.sqlite");

        // Simulate a v5.0.65 database where `hand_bookmarks` lacks `folder_id` and `hand_bookmark_folders` does not exist.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE hand_bookmarks (
                    hand_uid         INTEGER PRIMARY KEY,
                    target_player_id INTEGER,
                    note             TEXT NOT NULL DEFAULT '',
                    created_at       INTEGER NOT NULL,
                    updated_at       INTEGER NOT NULL
                );
                CREATE INDEX idx_hand_bookmarks_created ON hand_bookmarks(created_at DESC);
                INSERT INTO hand_bookmarks (hand_uid, target_player_id, note, created_at, updated_at)
                VALUES (42, 7, 'Legacy note', 1700000000, 1700000000);",
            )
            .unwrap();
        }

        // 1. Opening read-only on the legacy schema must succeed and expose legacy bookmark cleanly
        {
            let ro = MetaStore::open_or_create(&db_path, true).unwrap();
            assert!(ro.list_hand_bookmark_folders().unwrap().is_empty());
            let items = ro.list_hand_bookmarks().unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].hand_uid, 42);
            assert_eq!(items[0].target_player_id, Some(7));
            assert_eq!(items[0].note, "Legacy note");
            assert_eq!(items[0].folder_id, None);
        }

        // 2. Opening read-write must migrate `folder_id` + `idx_hand_bookmarks_folder` without crashing on SCHEMA_SQL
        {
            let mut rw = MetaStore::open_or_create(&db_path, false).unwrap();
            let items = rw.list_hand_bookmarks().unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].hand_uid, 42);
            assert_eq!(items[0].folder_id, None);

            let f = rw.create_hand_bookmark_folder("Migrated Folder", "#e8b873").unwrap();
            assert_eq!(rw.move_hand_bookmarks_to_folder(&[42], Some(f.folder_id)).unwrap(), 1);
            assert_eq!(rw.get_hand_bookmark(42).unwrap().unwrap().folder_id, Some(f.folder_id));

            let has_idx: bool = rw
                .conn()
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_hand_bookmarks_folder' LIMIT 1",
                    [],
                    |_| Ok(true),
                )
                .optional()
                .unwrap()
                .unwrap_or(false);
            assert!(has_idx, "idx_hand_bookmarks_folder must exist after migration");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn evaluate_hand_eval_is_never_overwritten_by_vychitka_resync() {
        let dir = std::env::temp_dir().join(format!(
            "pd_meta_eval_protect_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("meta.sqlite");
        let store = MetaStore::open_or_create(&db_path, false).unwrap();

        let vychitka_1 = BulochkaHandEvalRecord {
            hand_uid: 101,
            hero_player_id: 7,
            source: "vychitka".into(),
            worst_zone: "<10%".into(),
            primary_topic: "".into(),
            primary_street: "river".into(),
            hero_dec_index: 3,
            min_hero_prob: 0.04,
            reviewed: false,
            starred: false,
            payload_json: "{\"source\":\"vychitka\",\"decisions\":[{\"street\":\"river\"}]}".into(),
            updated_at: 100,
        };
        store.upsert_bulochka_hand_eval(&vychitka_1).unwrap();

        // Upgrading vychitka -> evaluate succeeds and replaces payload_json
        let full_eval = BulochkaHandEvalRecord {
            hand_uid: 101,
            hero_player_id: 7,
            source: "evaluate".into(),
            worst_zone: "10-20%".into(),
            primary_topic: "".into(),
            primary_street: "flop".into(),
            hero_dec_index: 1,
            min_hero_prob: 0.14,
            reviewed: false,
            starred: false,
            payload_json: "{\"source\":\"evaluate\",\"decisions\":[{\"street\":\"preflop\"},{\"street\":\"flop\"},{\"street\":\"river\"}]}".into(),
            updated_at: 200,
        };
        store.upsert_bulochka_hand_eval(&full_eval).unwrap();
        let got_after_upgrade = store.get_bulochka_hand_eval(101, Some(7)).unwrap().unwrap();
        assert_eq!(got_after_upgrade.source, "evaluate");
        assert!(got_after_upgrade.payload_json.contains("\"preflop\""));

        // Re-syncing partial vychitka must NOT overwrite full evaluate payload/source/zone/street,
        // while still merging non-empty topic + reviewed/starred flags.
        let vychitka_2 = BulochkaHandEvalRecord {
            hand_uid: 101,
            hero_player_id: 7,
            source: "vychitka".into(),
            worst_zone: "<10%".into(),
            primary_topic: "River Bluff".into(),
            primary_street: "river".into(),
            hero_dec_index: 3,
            min_hero_prob: 0.04,
            reviewed: true,
            starred: true,
            payload_json: "{\"source\":\"vychitka\",\"decisions\":[{\"street\":\"river\"}]}".into(),
            updated_at: 300,
        };
        store.upsert_bulochka_hand_eval(&vychitka_2).unwrap();

        let preserved = store.get_bulochka_hand_eval(101, Some(7)).unwrap().unwrap();
        assert_eq!(preserved.source, "evaluate");
        assert_eq!(preserved.worst_zone, "10-20%");
        assert_eq!(preserved.primary_street, "flop");
        assert_eq!(preserved.hero_dec_index, 1);
        assert!((preserved.min_hero_prob - 0.14).abs() < 1e-9);
        assert!(preserved.payload_json.contains("\"source\":\"evaluate\""));
        assert_eq!(preserved.primary_topic, "River Bluff");
        assert!(preserved.reviewed);
        assert!(preserved.starred);
        assert_eq!(preserved.updated_at, 300);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn meta_v5089_has_ask_isolated_by_hero_player_id() {
        let dir = std::env::temp_dir().join(format!(
            "pd_meta_v5089_ask_iso_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = MetaStore::open_or_create(&dir.join("meta.sqlite"), false).unwrap();

        for (pid, zone) in [(10u64, "10-20%"), (20u64, "<10%")] {
            store
                .upsert_bulochka_hand_eval(&BulochkaHandEvalRecord {
                    hand_uid: 201,
                    hero_player_id: pid,
                    source: "evaluate".into(),
                    worst_zone: zone.into(),
                    primary_topic: "vs3Bet".into(),
                    primary_street: "preflop".into(),
                    hero_dec_index: 0,
                    min_hero_prob: 0.08,
                    reviewed: false,
                    starred: false,
                    payload_json: "{\"model_ver\":9,\"source\":\"evaluate\",\"decisions\":[]}"
                        .into(),
                    updated_at: 500,
                })
                .unwrap();
        }
        store
            .upsert_bulochka_hand_ask(&BulochkaHandAskRecord {
                ask_id: "ask_hero_20".into(),
                hand_uid: 201,
                hero_player_id: 20,
                thread_id: "th_20".into(),
                model: "neon".into(),
                effort: "medium".into(),
                prompt_text: "check".into(),
                status: "done".into(),
                answer_md: "ok".into(),
                answered_by: "bulochka".into(),
                price_credits: 1,
                error_text: String::new(),
                created_at: 600,
                updated_at: 600,
            })
            .unwrap();

        let villain_badges = store
            .get_bulochka_badges_with_meta_for_hands_players(&[201], Some(&[10]))
            .unwrap();
        assert_eq!(villain_badges.len(), 1);
        assert!(
            !villain_badges[0].badge.has_ask,
            "Hero ask (pid=20) must not mark villain eval (pid=10) as has_ask"
        );

        let hero_badges = store
            .get_bulochka_badges_with_meta_for_hands_players(&[201], Some(&[20]))
            .unwrap();
        assert_eq!(hero_badges.len(), 1);
        assert!(hero_badges[0].badge.has_ask);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5091_cohort_folders_summaries_batch_and_all_hero_evals() {
        let dir = std::env::temp_dir().join(format!(
            "pd_meta_v5091_cohorts_fld_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = MetaStore::open_or_create(&dir.join("meta.sqlite"), false).unwrap();

        let c1 = store
            .create_cohort_in_folder("G | First", "explicit", "", "", "[10,20,30]", "GroupG")
            .unwrap();
        let c2 = store
            .create_cohort_in_folder("G | Second", "explicit", "", "", "[40,50]", "")
            .unwrap();
        assert_eq!(c1.folder, "GroupG");

        let summaries = store.list_cohort_summaries().unwrap();
        assert_eq!(summaries.len(), 2);
        let s1 = summaries.iter().find(|s| s.cohort_id == c1.cohort_id).unwrap();
        assert_eq!(s1.member_count, 3);
        assert_eq!(s1.folder, "GroupG");

        store.create_cohort_folder("GroupH").unwrap();
        assert_eq!(store.set_cohorts_folder_batch(&[c2.cohort_id], "GroupH").unwrap(), 1);
        let renamed = store.rename_cohort_folder("GroupH", "GroupH2").unwrap();
        assert!(renamed.contains(&"GroupH2".to_string()));
        assert_eq!(
            store
                .list_cohort_summaries()
                .unwrap()
                .iter()
                .find(|s| s.cohort_id == c2.cohort_id)
                .unwrap()
                .folder,
            "GroupH2"
        );

        store.delete_cohort_folder("GroupH2").unwrap();
        assert_eq!(
            store
                .list_cohort_summaries()
                .unwrap()
                .iter()
                .find(|s| s.cohort_id == c2.cohort_id)
                .unwrap()
                .folder,
            ""
        );
        assert_eq!(store.delete_cohorts_batch(&[c1.cohort_id, c2.cohort_id]).unwrap(), 2);
        assert!(store.list_cohort_summaries().unwrap().is_empty());

        for (pid, zone) in [(11u64, "<10%"), (22u64, "10-20%")] {
            store
                .upsert_bulochka_hand_eval(&BulochkaHandEvalRecord {
                    hand_uid: 901,
                    hero_player_id: pid,
                    source: "evaluate".into(),
                    worst_zone: zone.into(),
                    primary_topic: "".into(),
                    primary_street: "flop".into(),
                    hero_dec_index: 1,
                    min_hero_prob: 0.08,
                    reviewed: false,
                    starred: false,
                    payload_json: "{\"model_ver\":91,\"source\":\"evaluate\",\"decisions\":[]}".into(),
                    updated_at: 700,
                })
                .unwrap();
        }
        let all_rows = store.get_bulochka_hand_evals_all_for_uids(&[901], None).unwrap();
        assert_eq!(all_rows.get(&901).map(|v| v.len()), Some(2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5092_batch_resolve_summaries_marks_and_skip_count() {
        let dir = std::env::temp_dir().join(format!(
            "pd_meta_v5092_batch_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = MetaStore::open_or_create(&dir.join("meta.sqlite"), false).unwrap();

        let ensured = store
            .ensure_players_batch(&[
                (1, "AlicePro".to_string()),
                (1, "BobFish".to_string()),
                (2, "AlicePro".to_string()),
            ])
            .unwrap();
        assert_eq!(ensured.len(), 3);
        let pid_a1 = ensured.iter().find(|r| r.0 == 1 && r.1 == "AlicePro").unwrap().2;
        let pid_b1 = ensured.iter().find(|r| r.0 == 1 && r.1 == "BobFish").unwrap().2;
        let pid_a2 = ensured.iter().find(|r| r.0 == 2 && r.1 == "AlicePro").unwrap().2;

        // Batch resolve supports exact match, case-insensitive match, trimming & skips missing
        let resolved = store
            .resolve_players_batch(&[
                (1, "  alicepro ".to_string()),
                (1, "BobFish".to_string()),
                (2, "ALICEPRO".to_string()),
                (1, "NoSuchPlayer".to_string()),
            ])
            .unwrap();
        assert_eq!(resolved.get(&(1, "alicepro".to_string())), Some(&pid_a1));
        assert_eq!(resolved.get(&(1, "bobfish".to_string())), Some(&pid_b1));
        assert_eq!(resolved.get(&(2, "alicepro".to_string())), Some(&pid_a2));
        assert!(!resolved.contains_key(&(1, "nosuchplayer".to_string())));

        store
            .replace_all_player_summaries(&[
                (
                    pid_a1,
                    PlayerSummaryDelta {
                        hands: 250,
                        vpip_opps: 250,
                        vpip_count: 60,
                        ..Default::default()
                    },
                ),
                (
                    pid_b1,
                    PlayerSummaryDelta {
                        hands: 40,
                        vpip_opps: 40,
                        vpip_count: 20,
                        ..Default::default()
                    },
                ),
                (
                    pid_a2,
                    PlayerSummaryDelta {
                        hands: 150,
                        vpip_opps: 150,
                        vpip_count: 35,
                        ..Default::default()
                    },
                ),
            ])
            .unwrap();

        let batch_sums = store.get_player_summaries_batch(&[pid_a1, pid_a2, 99999]).unwrap();
        assert_eq!(batch_sums.len(), 2);
        assert_eq!(batch_sums[&pid_a1].hands, 250);
        assert_eq!(batch_sums[&pid_a2].hands, 150);

        let all_raw = store.list_all_player_summaries_raw().unwrap();
        assert_eq!(all_raw.len(), 3);

        let mut min100 = store.list_player_ids_by_min_hands(100).unwrap();
        min100.sort_unstable();
        let mut exp_min = vec![pid_a1, pid_a2];
        exp_min.sort_unstable();
        assert_eq!(min100, exp_min);

        store.upsert_player_mark(1, "AlicePro", "shark", "good").unwrap();
        store.upsert_player_mark(2, "AlicePro", "reg", "").unwrap();
        let page_marks = store
            .get_player_marks_for_players(&[(1, "AlicePro".to_string()), (1, "BobFish".to_string())])
            .unwrap();
        assert_eq!(page_marks.len(), 1);
        assert_eq!(page_marks[0].mark, "shark");

        // `query_player_summaries`: `offset == 0 && rows.len() < limit` (skips COUNT) AND `rows.len() == limit` (runs COUNT)
        let page_short = store
            .query_player_summaries(&PlayerSummaryQuery {
                room_id: None,
                name_contains: Some("alice"),
                min_hands: Some(100),
                sort_by: "hands",
                limit: 10,
                offset: 0,
            })
            .unwrap();
        assert_eq!(page_short.total, 2);
        assert_eq!(page_short.rows.len(), 2);

        let page_full = store
            .query_player_summaries(&PlayerSummaryQuery {
                room_id: None,
                name_contains: Some("alice"),
                min_hands: Some(100),
                sort_by: "hands",
                limit: 1,
                offset: 0,
            })
            .unwrap();
        assert_eq!(page_full.total, 2);
        assert_eq!(page_full.rows.len(), 1);
        assert_eq!(page_full.rows[0].player_id, pid_a1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
