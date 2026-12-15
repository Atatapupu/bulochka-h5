//! Global SQLite WAL store for Bulochka.gg Vychitka cabinet state, synced mistakes,
//! hand histories, and Ask Bulochka discussions.
//!
//! Stored once per desktop installation (`bulochka_cabinet.sqlite` next to `config.sqlite`)
//! so switching between `.pddb` hand databases, selecting any opponent in the top bar, or
//! opening the desktop app with no database loaded still shows the user's cabinet state.

use crate::error::{now_unix_secs, Result};
use crate::meta::BulochkaStudySetRecord;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const CABINET_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS cabinet_state (
    scope_key   TEXT PRIMARY KEY,
    state_json  TEXT NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS cabinet_mistakes (
    scope_key       TEXT NOT NULL,
    remote_hand_id  TEXT NOT NULL,
    room_hand_id    TEXT NOT NULL DEFAULT '',
    room            TEXT NOT NULL DEFAULT '',
    hero_nick       TEXT NOT NULL DEFAULT '',
    position        TEXT NOT NULL DEFAULT '',
    hole_cards      TEXT NOT NULL DEFAULT '',
    board_cards     TEXT NOT NULL DEFAULT '',
    timestamp_utc   INTEGER NOT NULL DEFAULT 0,
    net_bb          REAL NOT NULL DEFAULT 0.0,
    worst_zone      TEXT NOT NULL DEFAULT 'ok',
    primary_topic   TEXT NOT NULL DEFAULT '',
    primary_street  TEXT NOT NULL DEFAULT '',
    hero_dec_index  INTEGER NOT NULL DEFAULT 0,
    min_hero_prob   REAL NOT NULL DEFAULT 1.0,
    reviewed        INTEGER NOT NULL DEFAULT 0,
    starred         INTEGER NOT NULL DEFAULT 0,
    payload_json    TEXT NOT NULL,
    raw_text        TEXT NOT NULL DEFAULT '',
    dedup_key       INTEGER NOT NULL DEFAULT 0,
    updated_at      INTEGER NOT NULL,
    PRIMARY KEY (scope_key, remote_hand_id)
);
CREATE INDEX IF NOT EXISTS idx_cab_mistakes_list
    ON cabinet_mistakes(scope_key, worst_zone, reviewed, timestamp_utc DESC, min_hero_prob ASC);
CREATE INDEX IF NOT EXISTS idx_cab_mistakes_room_hid
    ON cabinet_mistakes(scope_key, room_hand_id);
CREATE INDEX IF NOT EXISTS idx_cab_mistakes_dedup
    ON cabinet_mistakes(scope_key, dedup_key);

CREATE TABLE IF NOT EXISTS cabinet_asks (
    ask_id          TEXT PRIMARY KEY,
    scope_key       TEXT NOT NULL,
    remote_hand_id  TEXT NOT NULL,
    eval_key        TEXT NOT NULL DEFAULT '',
    dedup_key       INTEGER NOT NULL DEFAULT 0,
    room_hand_id    TEXT NOT NULL DEFAULT '',
    hero_nick       TEXT NOT NULL DEFAULT '',
    thread_id       TEXT NOT NULL DEFAULT '',
    model           TEXT NOT NULL DEFAULT 'neon',
    effort          TEXT NOT NULL DEFAULT 'high',
    prompt_text     TEXT NOT NULL,
    status          TEXT NOT NULL,
    answer_md       TEXT NOT NULL DEFAULT '',
    answered_by     TEXT NOT NULL DEFAULT '',
    price_credits   INTEGER NOT NULL DEFAULT 1,
    error_text      TEXT NOT NULL DEFAULT '',
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cab_asks_hand
    ON cabinet_asks(scope_key, remote_hand_id, created_at ASC);

CREATE TABLE IF NOT EXISTS global_hand_evals (
    eval_key         TEXT PRIMARY KEY,
    dedup_key        INTEGER NOT NULL DEFAULT 0,
    room_hand_id     TEXT NOT NULL DEFAULT '',
    room             TEXT NOT NULL DEFAULT '',
    hero_nick        TEXT NOT NULL DEFAULT '',
    position         TEXT NOT NULL DEFAULT '',
    hole_cards       TEXT NOT NULL DEFAULT '',
    board_cards      TEXT NOT NULL DEFAULT '',
    timestamp_utc    INTEGER NOT NULL DEFAULT 0,
    net_bb           REAL NOT NULL DEFAULT 0.0,
    source           TEXT NOT NULL DEFAULT 'evaluate',
    worst_zone       TEXT NOT NULL DEFAULT 'ok',
    primary_topic    TEXT NOT NULL DEFAULT '',
    primary_street   TEXT NOT NULL DEFAULT '',
    hero_dec_index   INTEGER NOT NULL DEFAULT 0,
    min_hero_prob    REAL NOT NULL DEFAULT 1.0,
    reviewed         INTEGER NOT NULL DEFAULT 0,
    starred          INTEGER NOT NULL DEFAULT 0,
    payload_json     TEXT NOT NULL,
    raw_text         TEXT NOT NULL DEFAULT '',
    source_db_path   TEXT NOT NULL DEFAULT '',
    source_hand_uid  INTEGER NOT NULL DEFAULT 0,
    source_hero_pid  INTEGER NOT NULL DEFAULT 0,
    updated_at       INTEGER NOT NULL,
    pay_key          TEXT NOT NULL DEFAULT '',
    remote_updated_at_ms INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_global_evals_source_upd
    ON global_hand_evals(source, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_global_evals_dedup
    ON global_hand_evals(dedup_key, LOWER(hero_nick));

CREATE TABLE IF NOT EXISTS global_study_sets (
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
    updated_at       INTEGER NOT NULL,
    source_db_path   TEXT NOT NULL DEFAULT '',
    folder           TEXT NOT NULL DEFAULT '',
    remote_updated_at_ms INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_global_study_sets_created
    ON global_study_sets(created_at DESC, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_global_study_sets_upload
    ON global_study_sets(remote_upload_id);

CREATE TABLE IF NOT EXISTS global_study_folders (
    name          TEXT PRIMARY KEY,
    created_at_ms INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS bulochka_cloud_sync_state (
    scope_key  TEXT NOT NULL,
    key        TEXT NOT NULL,
    value      TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (scope_key, key)
);

CREATE TABLE IF NOT EXISTS global_study_set_hands (
    set_id         TEXT NOT NULL,
    ord            INTEGER NOT NULL,
    eval_key       TEXT NOT NULL,
    hand_uid       INTEGER NOT NULL DEFAULT 0,
    hero_player_id INTEGER NOT NULL DEFAULT 0,
    dedup_key      INTEGER NOT NULL DEFAULT 0,
    room_hand_id   TEXT NOT NULL DEFAULT '',
    room           TEXT NOT NULL DEFAULT '',
    hero_nick      TEXT NOT NULL DEFAULT '',
    position       TEXT NOT NULL DEFAULT '',
    hole_cards     TEXT NOT NULL DEFAULT '',
    board_cards    TEXT NOT NULL DEFAULT '',
    timestamp_utc  INTEGER NOT NULL DEFAULT 0,
    net_bb         REAL NOT NULL DEFAULT 0.0,
    raw_text       TEXT NOT NULL DEFAULT '',
    status         TEXT NOT NULL DEFAULT 'pending',
    error_text     TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (set_id, eval_key)
);
CREATE INDEX IF NOT EXISTS idx_global_study_set_hands_ord
    ON global_study_set_hands(set_id, ord ASC);
CREATE INDEX IF NOT EXISTS idx_global_study_set_hands_key
    ON global_study_set_hands(eval_key);

CREATE TABLE IF NOT EXISTS migrated_legacy_study_dbs (
    db_path_key TEXT PRIMARY KEY,
    sets_count  INTEGER NOT NULL DEFAULT 0,
    evals_count INTEGER NOT NULL DEFAULT 0,
    migrated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS pending_study_set_deletes (
    set_id        TEXT PRIMARY KEY,
    deleted_at_ms INTEGER NOT NULL
);
"#;

/// Synced mistake record kept globally per `(base_url, api_key)` scope.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BulochkaCabinetMistakeRecord {
    pub scope_key: String,
    pub remote_hand_id: String,
    pub room_hand_id: String,
    pub room: String,
    pub hero_nick: String,
    pub position: String,
    pub hole_cards: String,
    pub board_cards: String,
    pub timestamp_utc: i64,
    pub net_bb: f64,
    pub worst_zone: String,
    pub primary_topic: String,
    pub primary_street: String,
    pub hero_dec_index: u32,
    pub min_hero_prob: f64,
    pub reviewed: bool,
    pub starred: bool,
    pub payload_json: String,
    pub raw_text: String,
    pub dedup_key: u64,
    pub updated_at: i64,
}

/// Normalize a room hand ID for cross-screen ask linking (trims whitespace/# and lowercases ASCII;
/// returns empty string if shorter than 6 characters to avoid degenerate collisions).
pub fn normalize_room_hand_id_for_link(raw: &str) -> String {
    let s = raw.trim().trim_start_matches('#').trim().to_ascii_lowercase();
    if s.len() >= 6 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        s
    } else {
        String::new()
    }
}

/// Global Ask Bulochka discussion item bound to a hand across local DB, study sets, cabinet, and cloud.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BulochkaCabinetAskRecord {
    pub ask_id: String,
    pub scope_key: String,
    pub remote_hand_id: String,
    #[serde(default)]
    pub eval_key: String,
    #[serde(default)]
    pub dedup_key: u64,
    #[serde(default)]
    pub room_hand_id: String,
    pub hero_nick: String,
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

#[derive(Clone, Debug, Default)]
pub struct AskPresenceSet {
    pub remote_hand_ids: HashSet<String>,
    pub eval_keys: HashSet<String>,
    pub dedup_keys: HashSet<u64>,
    pub norm_room_hand_ids: HashSet<String>,
    remote_hid_heroes: HashMap<String, Vec<String>>,
    eval_key_heroes: HashMap<String, Vec<String>>,
    dedup_heroes: HashMap<u64, Vec<String>>,
    room_hid_heroes: HashMap<String, Vec<String>>,
}

fn ask_row_matches_hero_strict(
    row_nick: &str,
    want_hn: Option<&str>,
    allow_hero_alias: bool,
    other_seat_nicks: &[String],
) -> bool {
    let row_hn = row_nick.trim();
    match want_hn {
        Some(w) if row_hn.eq_ignore_ascii_case(w) => true,
        Some(_)
            if !row_hn.is_empty()
                && other_seat_nicks
                    .iter()
                    .any(|s| s.trim().eq_ignore_ascii_case(row_hn)) =>
        {
            false
        }
        Some(w)
            if allow_hero_alias
                && (row_hn.is_empty()
                    || w.eq_ignore_ascii_case("Hero")
                    || row_hn.eq_ignore_ascii_case("Hero")) =>
        {
            true
        }
        Some(_) => false,
        None => {
            if !row_hn.is_empty()
                && other_seat_nicks
                    .iter()
                    .any(|s| s.trim().eq_ignore_ascii_case(row_hn))
            {
                return false;
            }
            !row_hn.is_empty() || allow_hero_alias
        }
    }
}

impl AskPresenceSet {
    pub fn is_empty(&self) -> bool {
        self.remote_hand_ids.is_empty()
            && self.eval_keys.is_empty()
            && self.dedup_keys.is_empty()
            && self.norm_room_hand_ids.is_empty()
    }

    pub fn matches_hand(
        &self,
        remote_hand_id: Option<&str>,
        eval_key: Option<&str>,
        dedup_keys: &[u64],
        room_hand_id: Option<&str>,
    ) -> bool {
        self.matches_hand_strict(
            remote_hand_id,
            eval_key,
            dedup_keys,
            room_hand_id,
            None,
            false,
            &[],
        )
    }

    pub fn matches_hand_for_hero(
        &self,
        remote_hand_id: Option<&str>,
        eval_key: Option<&str>,
        dedup_keys: &[u64],
        room_hand_id: Option<&str>,
        hero_nick: Option<&str>,
    ) -> bool {
        let allow_hero_alias = hero_nick
            .map(str::trim)
            .is_some_and(|n| n.eq_ignore_ascii_case("Hero"));
        self.matches_hand_strict(
            remote_hand_id,
            eval_key,
            dedup_keys,
            room_hand_id,
            hero_nick,
            allow_hero_alias,
            &[],
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn matches_hand_strict(
        &self,
        remote_hand_id: Option<&str>,
        eval_key: Option<&str>,
        dedup_keys: &[u64],
        room_hand_id: Option<&str>,
        hero_nick: Option<&str>,
        allow_hero_alias: bool,
        other_seat_nicks: &[String],
    ) -> bool {
        let want_hn = hero_nick.map(str::trim).filter(|s| !s.is_empty());
        let list_allows = |stored_nicks: Option<&Vec<String>>| -> bool {
            let Some(list) = stored_nicks else {
                return ask_row_matches_hero_strict(
                    "",
                    want_hn,
                    allow_hero_alias,
                    other_seat_nicks,
                );
            };
            list.iter()
                .any(|s| ask_row_matches_hero_strict(s, want_hn, allow_hero_alias, other_seat_nicks))
        };
        if let Some(ek) = eval_key.map(str::trim).filter(|s| !s.is_empty()) {
            if (self.eval_keys.contains(ek) && list_allows(self.eval_key_heroes.get(ek)))
                || (self.remote_hand_ids.contains(ek) && list_allows(self.remote_hid_heroes.get(ek)))
            {
                return true;
            }
        }
        if let Some(rh) = remote_hand_id.map(str::trim).filter(|s| !s.is_empty()) {
            if (self.remote_hand_ids.contains(rh) && list_allows(self.remote_hid_heroes.get(rh)))
                || (self.eval_keys.contains(rh) && list_allows(self.eval_key_heroes.get(rh)))
            {
                return true;
            }
        }
        for &dk in dedup_keys {
            if dk != 0
                && self.dedup_keys.contains(&dk)
                && list_allows(self.dedup_heroes.get(&dk))
            {
                return true;
            }
        }
        if let Some(rid) = room_hand_id {
            let norm = normalize_room_hand_id_for_link(rid);
            if !norm.is_empty()
                && self.norm_room_hand_ids.contains(&norm)
                && list_allows(self.room_hid_heroes.get(&norm))
            {
                return true;
            }
        }
        false
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GlobalEvalBadgeRow {
    pub dedup_key: u64,
    pub hero_nick: String,
    pub payload_hero: Option<String>,
    pub source: String,
    pub worst_zone: String,
    pub primary_topic: String,
    pub primary_street: String,
    pub hero_dec_index: u32,
    pub min_hero_prob: f64,
    pub reviewed: bool,
    pub starred: bool,
    pub updated_at: i64,
    pub model_ver: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CabinetMistakeBadgeRow {
    pub dedup_key: u64,
    pub remote_hand_id: String,
    pub hero_nick: String,
    pub payload_hero: Option<String>,
    pub worst_zone: String,
    pub primary_topic: String,
    pub primary_street: String,
    pub hero_dec_index: u32,
    pub min_hero_prob: f64,
    pub reviewed: bool,
    pub starred: bool,
    pub has_ask: bool,
    pub updated_at: i64,
    pub model_ver: u32,
}

pub(crate) fn extract_json_model_ver(json: &str) -> u32 {
    let bytes = json.as_bytes();
    let needle = b"\"model_ver\"";
    let Some(pos) = bytes.windows(needle.len()).position(|w| w == needle) else {
        return 0;
    };
    let mut i = pos + needle.len();
    while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b':') {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start {
        return 0;
    }
    json[start..i].parse::<u32>().unwrap_or(0)
}

pub fn extract_json_hero_nick(json: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct HeroOnly {
        #[serde(default)]
        hero: Option<String>,
    }
    if !json.contains("\"hero\"") {
        return None;
    }
    serde_json::from_str::<HeroOnly>(json)
        .ok()
        .and_then(|h| h.hero)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CabinetEvalFilterRow {
    pub dedup_key: u64,
    pub room_hand_id: String,
    pub room: String,
    pub hero_nick: String,
    pub source_hand_uid: u64,
}

fn push_eval_zone_sql_cond(
    conds: &mut Vec<String>,
    vals: &mut Vec<rusqlite::types::Value>,
    col_prefix: &str,
    zone: Option<&str>,
) {
    match zone {
        Some("10") | Some("<10%") => {
            conds.push(format!("{col_prefix}worst_zone = '<10%'"));
        }
        Some("10-20") | Some("10-20%") => {
            conds.push(format!("{col_prefix}worst_zone = '10-20%'"));
        }
        Some("20") | Some("<20%") | Some("mistakes") => {
            conds.push(format!("{col_prefix}worst_zone IN ('<10%', '10-20%')"));
        }
        Some("all") | Some("evaluated") | None => {}
        Some(other) => {
            conds.push(format!("{col_prefix}worst_zone = ?{}", vals.len() + 1));
            vals.push(rusqlite::types::Value::Text(other.to_string()));
        }
    }
}

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Deterministic URL-safe ASCII `eval_key` (`[a-z0-9:]`) identifying a hero's hand globally across DBs.
pub fn compute_global_eval_key(
    dedup_key: u64,
    room_hand_id: &str,
    hero_nick: &str,
    source_db_key: &str,
    hand_uid: u64,
    hero_player_id: u64,
) -> String {
    compute_global_eval_key_for_room(
        dedup_key,
        "",
        room_hand_id,
        hero_nick,
        source_db_key,
        hand_uid,
        hero_player_id,
    )
}

/// Room-aware deterministic `eval_key` ensuring two different rooms sharing the same
/// hand ID and hero nick with `dedup_key == 0` never collide on `rh:` keys.
pub fn compute_global_eval_key_for_room(
    dedup_key: u64,
    room: &str,
    room_hand_id: &str,
    hero_nick: &str,
    source_db_key: &str,
    hand_uid: u64,
    hero_player_id: u64,
) -> String {
    let nick_norm = hero_nick.trim().to_lowercase();
    let nick_hash = fnv1a_64(nick_norm.as_bytes());
    if dedup_key != 0 {
        format!("dk:{dedup_key:016x}:{nick_hash:016x}")
    } else {
        let rid = room_hand_id.trim();
        if !rid.is_empty() {
            let rid_hash = fnv1a_64(rid.as_bytes());
            let room_norm = room.trim().to_ascii_lowercase();
            if !room_norm.is_empty() && room_norm != "unknown" {
                let room_hash = fnv1a_64(room_norm.as_bytes());
                format!("rh:{room_hash:016x}:{rid_hash:016x}:{nick_hash:016x}")
            } else {
                format!("rh:{rid_hash:016x}:{nick_hash:016x}")
            }
        } else {
            let db_hash = fnv1a_64(source_db_key.as_bytes());
            format!("db:{db_hash:016x}:{hand_uid}:{hero_player_id}")
        }
    }
}

/// Database-independent cached Bulochka `/evaluate` or study hand evaluation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BulochkaGlobalEvalRecord {
    pub eval_key: String,
    pub dedup_key: u64,
    pub room_hand_id: String,
    pub room: String,
    pub hero_nick: String,
    pub position: String,
    pub hole_cards: String,
    pub board_cards: String,
    pub timestamp_utc: i64,
    pub net_bb: f64,
    pub source: String,
    pub worst_zone: String,
    pub primary_topic: String,
    pub primary_street: String,
    pub hero_dec_index: u32,
    pub min_hero_prob: f64,
    pub reviewed: bool,
    pub starred: bool,
    pub payload_json: String,
    pub raw_text: String,
    pub source_db_path: String,
    pub source_hand_uid: u64,
    pub source_hero_pid: u64,
    pub updated_at: i64,
}

/// Self-contained study-set hand entry stored globally in `bulochka_cabinet.sqlite`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BulochkaGlobalStudySetHandRecord {
    pub set_id: String,
    pub ord: u32,
    pub eval_key: String,
    pub hand_uid: u64,
    pub hero_player_id: u64,
    pub dedup_key: u64,
    pub room_hand_id: String,
    pub room: String,
    pub hero_nick: String,
    pub position: String,
    pub hole_cards: String,
    pub board_cards: String,
    pub timestamp_utc: i64,
    pub net_bb: f64,
    pub raw_text: String,
    pub status: String,
    pub error_text: String,
}

/// Global SQLite WAL store backing database-independent Vychitka Cabinet state.
pub struct BulochkaCabinetStore {
    path: PathBuf,
    conn: Connection,
}

fn escape_sql_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

impl BulochkaCabinetStore {
    /// Open or initialize `bulochka_cabinet.sqlite` at `path` (creating parent dirs if needed).
    pub fn open_or_create(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags)?;
        conn.busy_timeout(std::time::Duration::from_millis(5_000))?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;",
        )?;
        conn.execute_batch(CABINET_SCHEMA_SQL)?;
        ensure_cabinet_column(
            &conn,
            "global_hand_evals",
            "pay_key",
            "ALTER TABLE global_hand_evals ADD COLUMN pay_key TEXT NOT NULL DEFAULT ''",
        )?;
        ensure_cabinet_column(
            &conn,
            "global_hand_evals",
            "remote_updated_at_ms",
            "ALTER TABLE global_hand_evals ADD COLUMN remote_updated_at_ms INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_cabinet_column(
            &conn,
            "global_study_sets",
            "folder",
            "ALTER TABLE global_study_sets ADD COLUMN folder TEXT NOT NULL DEFAULT ''",
        )?;
        ensure_cabinet_column(
            &conn,
            "global_study_sets",
            "remote_updated_at_ms",
            "ALTER TABLE global_study_sets ADD COLUMN remote_updated_at_ms INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_cabinet_column(
            &conn,
            "cabinet_asks",
            "eval_key",
            "ALTER TABLE cabinet_asks ADD COLUMN eval_key TEXT NOT NULL DEFAULT ''",
        )?;
        ensure_cabinet_column(
            &conn,
            "cabinet_asks",
            "dedup_key",
            "ALTER TABLE cabinet_asks ADD COLUMN dedup_key INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_cabinet_column(
            &conn,
            "cabinet_asks",
            "room_hand_id",
            "ALTER TABLE cabinet_asks ADD COLUMN room_hand_id TEXT NOT NULL DEFAULT ''",
        )?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_global_evals_pay_key ON global_hand_evals(pay_key);
             CREATE INDEX IF NOT EXISTS idx_cab_asks_eval_key ON cabinet_asks(eval_key, created_at ASC);
             CREATE INDEX IF NOT EXISTS idx_cab_asks_dedup_key ON cabinet_asks(dedup_key, created_at ASC);
             CREATE INDEX IF NOT EXISTS idx_cab_asks_room_hid ON cabinet_asks(room_hand_id, created_at ASC);
             CREATE INDEX IF NOT EXISTS idx_cab_asks_thread_id ON cabinet_asks(thread_id, created_at ASC);",
        )?;
        Ok(Self { path, conn })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get_cabinet_state_json(&self, scope_key: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT state_json FROM cabinet_state WHERE scope_key = ?1",
                params![scope_key],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn save_cabinet_state_json(&self, scope_key: &str, state_json: &str) -> Result<()> {
        let now = now_unix_secs();
        self.conn.execute(
            "INSERT INTO cabinet_state (scope_key, state_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(scope_key) DO UPDATE SET
                state_json = excluded.state_json,
                updated_at = excluded.updated_at",
            params![scope_key, state_json, now],
        )?;
        Ok(())
    }

    pub fn count_cabinet_mistakes(&self, scope_key: &str) -> Result<u64> {
        let cnt: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM cabinet_mistakes WHERE scope_key = ?1",
            params![scope_key],
            |r| r.get(0),
        )?;
        Ok(cnt.max(0) as u64)
    }

    /// Insert or refresh synced cabinet mistakes while preserving local review flags,
    /// raw hand histories, and derived hand metadata when newer payloads omit them.
    pub fn upsert_cabinet_mistakes(
        &mut self,
        recs: &[BulochkaCabinetMistakeRecord],
    ) -> Result<usize> {
        self.upsert_cabinet_mistakes_with_flags(recs, false)
    }

    /// Insert or refresh synced cabinet mistakes. When `overwrite_flags` is `true`
    /// (full remote cabinet sync), remote `reviewed`/`starred` booleans authoritatively
    /// replace local flags so `1 -> 0` un-star/un-review changes propagate cleanly.
    pub fn upsert_cabinet_mistakes_with_flags(
        &mut self,
        recs: &[BulochkaCabinetMistakeRecord],
        overwrite_flags: bool,
    ) -> Result<usize> {
        if recs.is_empty() {
            return Ok(0);
        }
        let now = now_unix_secs();
        let overwrite_flag_int = i64::from(overwrite_flags);
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO cabinet_mistakes (
                    scope_key, remote_hand_id, room_hand_id, room, hero_nick,
                    position, hole_cards, board_cards, timestamp_utc, net_bb,
                    worst_zone, primary_topic, primary_street, hero_dec_index, min_hero_prob,
                    reviewed, starred, payload_json, raw_text, dedup_key, updated_at
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5,
                    ?6, ?7, ?8, ?9, ?10,
                    ?11, ?12, ?13, ?14, ?15,
                    ?16, ?17, ?18, ?19, ?20, ?21
                 )
                 ON CONFLICT(scope_key, remote_hand_id) DO UPDATE SET
                    room_hand_id = CASE WHEN excluded.room_hand_id != '' THEN excluded.room_hand_id ELSE cabinet_mistakes.room_hand_id END,
                    room = CASE WHEN excluded.room != '' THEN excluded.room ELSE cabinet_mistakes.room END,
                    hero_nick = CASE WHEN excluded.hero_nick != '' THEN excluded.hero_nick ELSE cabinet_mistakes.hero_nick END,
                    position = CASE WHEN excluded.position != '' THEN excluded.position ELSE cabinet_mistakes.position END,
                    hole_cards = CASE WHEN excluded.hole_cards != '' THEN excluded.hole_cards ELSE cabinet_mistakes.hole_cards END,
                    board_cards = CASE WHEN excluded.board_cards != '' THEN excluded.board_cards ELSE cabinet_mistakes.board_cards END,
                    timestamp_utc = CASE WHEN excluded.timestamp_utc > 0 THEN excluded.timestamp_utc ELSE cabinet_mistakes.timestamp_utc END,
                    net_bb = CASE WHEN excluded.raw_text != '' OR cabinet_mistakes.raw_text = '' THEN excluded.net_bb ELSE cabinet_mistakes.net_bb END,
                    worst_zone = excluded.worst_zone,
                    primary_topic = CASE WHEN excluded.primary_topic != '' THEN excluded.primary_topic ELSE cabinet_mistakes.primary_topic END,
                    primary_street = excluded.primary_street,
                    hero_dec_index = excluded.hero_dec_index,
                    min_hero_prob = excluded.min_hero_prob,
                    reviewed = CASE WHEN ?22 != 0 OR excluded.reviewed != 0 THEN excluded.reviewed ELSE cabinet_mistakes.reviewed END,
                    starred = CASE WHEN ?22 != 0 OR excluded.starred != 0 THEN excluded.starred ELSE cabinet_mistakes.starred END,
                    payload_json = excluded.payload_json,
                    raw_text = CASE WHEN excluded.raw_text != '' THEN excluded.raw_text ELSE cabinet_mistakes.raw_text END,
                    dedup_key = CASE WHEN excluded.dedup_key != 0 THEN excluded.dedup_key ELSE cabinet_mistakes.dedup_key END,
                    updated_at = excluded.updated_at",
            )?;
            for rec in recs {
                stmt.execute(params![
                    rec.scope_key,
                    rec.remote_hand_id,
                    rec.room_hand_id,
                    rec.room,
                    rec.hero_nick,
                    rec.position,
                    rec.hole_cards,
                    rec.board_cards,
                    rec.timestamp_utc,
                    rec.net_bb,
                    rec.worst_zone,
                    rec.primary_topic,
                    rec.primary_street,
                    rec.hero_dec_index as i64,
                    rec.min_hero_prob,
                    i64::from(rec.reviewed),
                    i64::from(rec.starred),
                    rec.payload_json,
                    rec.raw_text,
                    rec.dedup_key as i64,
                    if rec.updated_at > 0 { rec.updated_at } else { now },
                    overwrite_flag_int,
                ])?;
            }
        }
        tx.commit()?;
        Ok(recs.len())
    }

    /// Delete stale local cabinet mistakes in `month` (`YYYY-MM`) that are absent from `keep_remote_ids`.
    pub fn prune_cabinet_mistakes_for_month(
        &mut self,
        scope_key: &str,
        month: &str,
        keep_remote_ids: &HashSet<String>,
    ) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let to_delete: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT remote_hand_id, payload_json, timestamp_utc
                 FROM cabinet_mistakes
                 WHERE scope_key = ?1",
            )?;
            let rows = stmt.query_map(params![scope_key], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            let mut doomed = Vec::new();
            for row in rows {
                let (rid, payload_json, ts) = row?;
                if !keep_remote_ids.contains(&rid)
                    && mistake_row_month(&payload_json, ts).as_deref() == Some(month)
                {
                    doomed.push(rid);
                }
            }
            doomed
        };
        if !to_delete.is_empty() {
            let mut del = tx.prepare_cached(
                "DELETE FROM cabinet_mistakes WHERE scope_key = ?1 AND remote_hand_id = ?2",
            )?;
            for rid in &to_delete {
                del.execute(params![scope_key, rid])?;
            }
        }
        tx.commit()?;
        Ok(to_delete.len())
    }

    /// Delete all local cabinet mistakes for `scope_key` absent from a complete remote snapshot `keep_remote_ids`.
    pub fn prune_cabinet_mistakes_not_in(
        &mut self,
        scope_key: &str,
        keep_remote_ids: &HashSet<String>,
    ) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let to_delete: Vec<String> = {
            let mut stmt =
                tx.prepare("SELECT remote_hand_id FROM cabinet_mistakes WHERE scope_key = ?1")?;
            let rows = stmt.query_map(params![scope_key], |r| r.get::<_, String>(0))?;
            let mut doomed = Vec::new();
            for row in rows {
                let rid = row?;
                if !keep_remote_ids.contains(&rid) {
                    doomed.push(rid);
                }
            }
            doomed
        };
        if !to_delete.is_empty() {
            let mut del = tx.prepare_cached(
                "DELETE FROM cabinet_mistakes WHERE scope_key = ?1 AND remote_hand_id = ?2",
            )?;
            for rid in &to_delete {
                del.execute(params![scope_key, rid])?;
            }
        }
        tx.commit()?;
        Ok(to_delete.len())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_cabinet_mistakes(
        &self,
        scope_key: &str,
        zone: Option<&str>,
        topic: Option<&str>,
        street: Option<&str>,
        hero_nick: Option<&str>,
        only_unreviewed: bool,
        only_starred: bool,
        limit: usize,
        offset: usize,
    ) -> Result<(u64, Vec<(BulochkaCabinetMistakeRecord, bool)>)> {
        let mut conds: Vec<String> = vec!["m.scope_key = ?1".to_string()];
        let mut vals: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Text(scope_key.to_string())];

        push_eval_zone_sql_cond(&mut conds, &mut vals, "m.", zone);
        if let Some(t) = topic.filter(|s| !s.trim().is_empty()) {
            conds.push(format!("m.primary_topic = ?{}", vals.len() + 1));
            vals.push(rusqlite::types::Value::Text(t.trim().to_string()));
        }
        if let Some(st) = street.filter(|s| !s.trim().is_empty()) {
            conds.push(format!("m.primary_street = ?{}", vals.len() + 1));
            vals.push(rusqlite::types::Value::Text(st.trim().to_string()));
        }
        if let Some(nick) = hero_nick.filter(|s| !s.trim().is_empty()) {
            conds.push(format!("LOWER(m.hero_nick) = LOWER(?{})", vals.len() + 1));
            vals.push(rusqlite::types::Value::Text(nick.trim().to_string()));
        }
        if only_unreviewed {
            conds.push("m.reviewed = 0".to_string());
        }
        if only_starred {
            conds.push("m.starred = 1".to_string());
        }

        let where_sql = format!("WHERE {}", conds.join(" AND "));
        let count_sql = format!("SELECT COUNT(*) FROM cabinet_mistakes m {where_sql}");
        let total: i64 = self.conn.query_row(
            &count_sql,
            rusqlite::params_from_iter(vals.iter()),
            |r| r.get(0),
        )?;

        let lim_idx = vals.len() + 1;
        let off_idx = vals.len() + 2;
        vals.push(rusqlite::types::Value::Integer(
            limit.clamp(1, 10_000) as i64,
        ));
        vals.push(rusqlite::types::Value::Integer(offset as i64));

        let select_sql = format!(
            "SELECT m.scope_key, m.remote_hand_id, m.room_hand_id, m.room, m.hero_nick,
                    m.position, m.hole_cards, m.board_cards, m.timestamp_utc, m.net_bb,
                    m.worst_zone, m.primary_topic, m.primary_street, m.hero_dec_index, m.min_hero_prob,
                    m.reviewed, m.starred, m.payload_json, m.raw_text, m.dedup_key, m.updated_at,
                    EXISTS(
                        SELECT 1 FROM cabinet_asks a
                        WHERE a.scope_key = m.scope_key
                          AND a.remote_hand_id = m.remote_hand_id
                          AND a.status = 'done'
                    ) AS has_ask
             FROM cabinet_mistakes m
             {where_sql}
             ORDER BY m.timestamp_utc DESC, m.min_hero_prob ASC, m.remote_hand_id DESC
             LIMIT ?{lim_idx} OFFSET ?{off_idx}"
        );
        let mut stmt = self.conn.prepare(&select_sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(vals.iter()), |r| {
                let rec = map_cabinet_mistake_row(r)?;
                let has_ask = r.get::<_, i64>(21)? != 0;
                Ok((rec, has_ask))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok((total.max(0) as u64, rows))
    }

    /// Collect lightweight `(dedup_key, room_hand_id, room, hero_nick, source_hand_uid)` descriptors
    /// from both `global_hand_evals` and (optionally) `cabinet_mistakes` matching Vychitka filters.
    #[allow(clippy::too_many_arguments)]
    pub fn list_eval_filter_rows(
        &self,
        scope_key: Option<&str>,
        zone: Option<&str>,
        topic: Option<&str>,
        street: Option<&str>,
        hero_nick: Option<&str>,
        only_unreviewed: bool,
        only_starred: bool,
    ) -> Result<Vec<CabinetEvalFilterRow>> {
        let mut out = Vec::new();
        let append_extra = |conds: &mut Vec<String>, vals: &mut Vec<rusqlite::types::Value>| {
            if let Some(t) = topic.filter(|s| !s.trim().is_empty()) {
                conds.push(format!("primary_topic = ?{}", vals.len() + 1));
                vals.push(rusqlite::types::Value::Text(t.trim().to_string()));
            }
            if let Some(st) = street.filter(|s| !s.trim().is_empty()) {
                conds.push(format!("primary_street = ?{}", vals.len() + 1));
                vals.push(rusqlite::types::Value::Text(st.trim().to_string()));
            }
            if let Some(nick) = hero_nick.filter(|s| !s.trim().is_empty()) {
                conds.push(format!("LOWER(hero_nick) = LOWER(?{})", vals.len() + 1));
                vals.push(rusqlite::types::Value::Text(nick.trim().to_string()));
            }
            if only_unreviewed {
                conds.push("reviewed = 0".to_string());
            }
            if only_starred {
                conds.push("starred = 1".to_string());
            }
        };

        {
            let mut conds: Vec<String> = Vec::new();
            let mut vals: Vec<rusqlite::types::Value> = Vec::new();
            push_eval_zone_sql_cond(&mut conds, &mut vals, "", zone);
            append_extra(&mut conds, &mut vals);
            let where_sql = if conds.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", conds.join(" AND "))
            };
            let sql = format!(
                "SELECT dedup_key, room_hand_id, room, hero_nick, source_hand_uid
                 FROM global_hand_evals
                 {where_sql}"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(vals.iter()), |r| {
                Ok(CabinetEvalFilterRow {
                    dedup_key: r.get::<_, i64>(0)? as u64,
                    room_hand_id: r.get(1)?,
                    room: r.get(2)?,
                    hero_nick: r.get(3)?,
                    source_hand_uid: r.get::<_, i64>(4)?.max(0) as u64,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        }

        if let Some(sk) = scope_key.filter(|s| !s.trim().is_empty()) {
            let mut conds: Vec<String> = vec!["scope_key = ?1".to_string()];
            let mut vals: Vec<rusqlite::types::Value> =
                vec![rusqlite::types::Value::Text(sk.to_string())];
            push_eval_zone_sql_cond(&mut conds, &mut vals, "", zone);
            append_extra(&mut conds, &mut vals);
            let where_sql = format!("WHERE {}", conds.join(" AND "));
            let sql = format!(
                "SELECT dedup_key, room_hand_id, room, hero_nick
                 FROM cabinet_mistakes
                 {where_sql}"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(vals.iter()), |r| {
                Ok(CabinetEvalFilterRow {
                    dedup_key: r.get::<_, i64>(0)? as u64,
                    room_hand_id: r.get(1)?,
                    room: r.get(2)?,
                    hero_nick: r.get(3)?,
                    source_hand_uid: 0,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        }

        Ok(out)
    }

    /// O(1) existence check whether any evaluated hands exist globally or inside `scope_key`.
    pub fn has_any_evals(&self, scope_key: Option<&str>) -> bool {
        let has_global = self
            .conn
            .query_row("SELECT 1 FROM global_hand_evals LIMIT 1", [], |_| Ok(1i64))
            .optional()
            .ok()
            .flatten()
            .is_some();
        if has_global {
            return true;
        }
        if let Some(sk) = scope_key.filter(|s| !s.trim().is_empty()) {
            return self
                .conn
                .query_row(
                    "SELECT 1 FROM cabinet_mistakes WHERE scope_key = ?1 LIMIT 1",
                    params![sk],
                    |_| Ok(1i64),
                )
                .optional()
                .ok()
                .flatten()
                .is_some();
        }
        false
    }

    pub fn get_cabinet_mistake(
        &self,
        scope_key: &str,
        remote_hand_id: &str,
    ) -> Result<Option<BulochkaCabinetMistakeRecord>> {
        self.conn
            .query_row(
                "SELECT scope_key, remote_hand_id, room_hand_id, room, hero_nick,
                        position, hole_cards, board_cards, timestamp_utc, net_bb,
                        worst_zone, primary_topic, primary_street, hero_dec_index, min_hero_prob,
                        reviewed, starred, payload_json, raw_text, dedup_key, updated_at
                 FROM cabinet_mistakes
                 WHERE scope_key = ?1 AND remote_hand_id = ?2",
                params![scope_key, remote_hand_id],
                map_cabinet_mistake_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Find a synced cabinet mistake matching a local DB hand by `dedup_key` or `room_hand_id`.
    pub fn find_cabinet_mistake_by_room_or_dedup(
        &self,
        scope_key: &str,
        room_hand_id: Option<&str>,
        dedup_key: Option<u64>,
        hero_nick: Option<&str>,
    ) -> Result<Option<BulochkaCabinetMistakeRecord>> {
        let nick = hero_nick.map(str::trim).filter(|s| !s.is_empty());
        if let Some(dk) = dedup_key.filter(|&k| k != 0) {
            if let Some(n) = nick {
                let hit = self
                    .conn
                    .query_row(
                        "SELECT scope_key, remote_hand_id, room_hand_id, room, hero_nick,
                                position, hole_cards, board_cards, timestamp_utc, net_bb,
                                worst_zone, primary_topic, primary_street, hero_dec_index, min_hero_prob,
                                reviewed, starred, payload_json, raw_text, dedup_key, updated_at
                         FROM cabinet_mistakes
                         WHERE scope_key = ?1 AND dedup_key = ?2 AND LOWER(hero_nick) = LOWER(?3)
                         ORDER BY updated_at DESC LIMIT 1",
                        params![scope_key, dk as i64, n],
                        map_cabinet_mistake_row,
                    )
                    .optional()?;
                if hit.is_some() {
                    return Ok(hit);
                }
            }
            let hit = self
                .conn
                .query_row(
                    "SELECT scope_key, remote_hand_id, room_hand_id, room, hero_nick,
                            position, hole_cards, board_cards, timestamp_utc, net_bb,
                            worst_zone, primary_topic, primary_street, hero_dec_index, min_hero_prob,
                            reviewed, starred, payload_json, raw_text, dedup_key, updated_at
                     FROM cabinet_mistakes
                     WHERE scope_key = ?1 AND dedup_key = ?2
                     ORDER BY updated_at DESC LIMIT 1",
                    params![scope_key, dk as i64],
                    map_cabinet_mistake_row,
                )
                .optional()?;
            if hit.is_some() {
                return Ok(hit);
            }
        }
        if let Some(rid) = room_hand_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(n) = nick {
                let hit = self
                    .conn
                    .query_row(
                        "SELECT scope_key, remote_hand_id, room_hand_id, room, hero_nick,
                                position, hole_cards, board_cards, timestamp_utc, net_bb,
                                worst_zone, primary_topic, primary_street, hero_dec_index, min_hero_prob,
                                reviewed, starred, payload_json, raw_text, dedup_key, updated_at
                         FROM cabinet_mistakes
                         WHERE scope_key = ?1 AND room_hand_id = ?2 AND LOWER(hero_nick) = LOWER(?3)
                         ORDER BY updated_at DESC LIMIT 1",
                        params![scope_key, rid, n],
                        map_cabinet_mistake_row,
                    )
                    .optional()?;
                if hit.is_some() {
                    return Ok(hit);
                }
            }
            let hit = self
                .conn
                .query_row(
                    "SELECT scope_key, remote_hand_id, room_hand_id, room, hero_nick,
                            position, hole_cards, board_cards, timestamp_utc, net_bb,
                            worst_zone, primary_topic, primary_street, hero_dec_index, min_hero_prob,
                            reviewed, starred, payload_json, raw_text, dedup_key, updated_at
                     FROM cabinet_mistakes
                     WHERE scope_key = ?1 AND room_hand_id = ?2
                     ORDER BY updated_at DESC LIMIT 1",
                    params![scope_key, rid],
                    map_cabinet_mistake_row,
                )
                .optional()?;
            if hit.is_some() {
                return Ok(hit);
            }
        }
        Ok(None)
    }

    /// Strict cross-DB lookup in `cabinet_mistakes` matching any candidate `dedup_key`, `room_hand_id`,
    /// or `remote_hand_id`, while preventing Hero's mistakes from leaking onto a Villain seat.
    pub fn find_cabinet_mistake_for_local_hand(
        &self,
        scope_key: &str,
        dedup_keys: &[u64],
        room_hand_ids: &[String],
        hero_nick: Option<&str>,
        allow_hero_alias: bool,
        other_seat_nicks: &[String],
    ) -> Result<Option<BulochkaCabinetMistakeRecord>> {
        let mut clean_dedups: Vec<u64> = Vec::with_capacity(dedup_keys.len());
        for &dk in dedup_keys {
            if dk != 0 && !clean_dedups.contains(&dk) {
                clean_dedups.push(dk);
            }
        }
        let mut clean_rids: Vec<&str> = Vec::with_capacity(room_hand_ids.len());
        for r in room_hand_ids {
            let t = r.trim();
            if !t.is_empty() && !clean_rids.contains(&t) {
                clean_rids.push(t);
            }
        }
        if clean_dedups.is_empty() && clean_rids.is_empty() {
            return Ok(None);
        }

        let mut vals: Vec<rusqlite::types::Value> = Vec::with_capacity(1 + clean_dedups.len() + clean_rids.len() * 2);
        vals.push(rusqlite::types::Value::Text(scope_key.to_string()));
        let mut ors: Vec<String> = Vec::new();
        if !clean_dedups.is_empty() {
            let phs: Vec<String> = clean_dedups
                .iter()
                .map(|&dk| {
                    vals.push(rusqlite::types::Value::Integer(dk as i64));
                    format!("?{}", vals.len())
                })
                .collect();
            ors.push(format!("dedup_key IN ({})", phs.join(",")));
        }
        if !clean_rids.is_empty() {
            let mut rid_phs: Vec<String> = Vec::with_capacity(clean_rids.len());
            for rid in &clean_rids {
                vals.push(rusqlite::types::Value::Text((*rid).to_string()));
                rid_phs.push(format!("?{}", vals.len()));
            }
            let joined = rid_phs.join(",");
            ors.push(format!("room_hand_id IN ({joined})"));
            ors.push(format!("remote_hand_id IN ({joined})"));
        }

        let sql = format!(
            "SELECT scope_key, remote_hand_id, room_hand_id, room, hero_nick,
                    position, hole_cards, board_cards, timestamp_utc, net_bb,
                    worst_zone, primary_topic, primary_street, hero_dec_index, min_hero_prob,
                    reviewed, starred, payload_json, raw_text, dedup_key, updated_at
             FROM cabinet_mistakes
             WHERE scope_key = ?1 AND ({})
             ORDER BY updated_at DESC
             LIMIT 32",
            ors.join(" OR ")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(vals.iter()), map_cabinet_mistake_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let want_hn = hero_nick.map(str::trim).filter(|s| !s.is_empty());
        let mut best: Option<(u8, BulochkaCabinetMistakeRecord)> = None;
        for row in rows {
            let row_hn = row.hero_nick.trim();
            let is_other_seat = !row_hn.is_empty()
                && other_seat_nicks
                    .iter()
                    .any(|s| s.trim().eq_ignore_ascii_case(row_hn));
            let tier = match want_hn {
                Some(w) if row_hn.eq_ignore_ascii_case(w) => 0u8,
                Some(_) if is_other_seat => continue,
                Some(w)
                    if allow_hero_alias
                        && (w.eq_ignore_ascii_case("Hero") || row_hn.eq_ignore_ascii_case("Hero")) =>
                {
                    1u8
                }
                Some(_) if row_hn.is_empty() && allow_hero_alias => 2u8,
                Some(_) => continue,
                None => {
                    if is_other_seat {
                        continue;
                    }
                    if row_hn.is_empty() {
                        2u8
                    } else {
                        1u8
                    }
                }
            };
            let dk_bonus: u8 = if row.dedup_key != 0 && clean_dedups.contains(&row.dedup_key) {
                0
            } else {
                3
            };
            let rank = tier + dk_bonus;
            if best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank) {
                best = Some((rank, row));
            }
        }
        Ok(best.map(|(_, r)| r))
    }

    pub fn list_cabinet_mistake_badges_by_dedups(
        &self,
        scope_key: &str,
        dedup_keys: &[u64],
    ) -> Result<HashMap<u64, Vec<CabinetMistakeBadgeRow>>> {
        let mut out: HashMap<u64, Vec<CabinetMistakeBadgeRow>> = HashMap::new();
        let mut seen: HashSet<u64> = HashSet::new();
        let mut clean: Vec<u64> = Vec::with_capacity(dedup_keys.len().min(500));
        for &dk in dedup_keys {
            if dk != 0 && seen.insert(dk) {
                clean.push(dk);
                if clean.len() >= 500 {
                    break;
                }
            }
        }
        if clean.is_empty() {
            return Ok(out);
        }
        let mut vals: Vec<rusqlite::types::Value> = Vec::with_capacity(1 + clean.len());
        vals.push(rusqlite::types::Value::Text(scope_key.to_string()));
        let phs: Vec<String> = clean
            .iter()
            .map(|&dk| {
                vals.push(rusqlite::types::Value::Integer(dk as i64));
                format!("?{}", vals.len())
            })
            .collect();
        let sql = format!(
            "SELECT m.dedup_key, m.remote_hand_id, m.hero_nick, m.worst_zone, m.primary_topic,
                    m.primary_street, m.hero_dec_index, m.min_hero_prob, m.reviewed, m.starred,
                    EXISTS(
                        SELECT 1 FROM cabinet_asks a
                        WHERE a.scope_key = m.scope_key
                          AND a.remote_hand_id = m.remote_hand_id
                          AND a.status = 'done'
                    ) AS has_ask,
                    m.updated_at, m.payload_json
             FROM cabinet_mistakes m
             WHERE m.scope_key = ?1 AND m.dedup_key IN ({})
             ORDER BY m.updated_at DESC",
            phs.join(",")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(vals.iter()), |r| {
                let payload_str = r.get_ref(12).ok().and_then(|v| v.as_str().ok());
                let model_ver = payload_str.map(extract_json_model_ver).unwrap_or(0);
                let payload_hero = payload_str.and_then(extract_json_hero_nick);
                Ok(CabinetMistakeBadgeRow {
                    dedup_key: r.get::<_, i64>(0)? as u64,
                    remote_hand_id: r.get(1)?,
                    hero_nick: r.get(2)?,
                    payload_hero,
                    worst_zone: r.get(3)?,
                    primary_topic: r.get(4)?,
                    primary_street: r.get(5)?,
                    hero_dec_index: r.get::<_, i64>(6)?.max(0) as u32,
                    min_hero_prob: r.get(7)?,
                    reviewed: r.get::<_, i64>(8)? != 0,
                    starred: r.get::<_, i64>(9)? != 0,
                    has_ask: r.get::<_, i64>(10)? != 0,
                    updated_at: r.get(11)?,
                    model_ver,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for row in rows {
            out.entry(row.dedup_key).or_default().push(row);
        }
        Ok(out)
    }

    pub fn mark_cabinet_mistake(
        &self,
        scope_key: &str,
        remote_hand_id: &str,
        reviewed: Option<bool>,
        starred: Option<bool>,
    ) -> Result<bool> {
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
        let sk_idx = vals.len() + 1;
        vals.push(rusqlite::types::Value::Text(scope_key.to_string()));
        let rid_idx = vals.len() + 1;
        vals.push(rusqlite::types::Value::Text(remote_hand_id.to_string()));
        let sql = format!(
            "UPDATE cabinet_mistakes SET {} WHERE scope_key = ?{sk_idx} AND remote_hand_id = ?{rid_idx}",
            sets.join(", ")
        );
        let n = self
            .conn
            .execute(&sql, rusqlite::params_from_iter(vals.iter()))?;
        Ok(n > 0)
    }

    pub fn upsert_cabinet_ask(&self, rec: &BulochkaCabinetAskRecord) -> Result<()> {
        let now = now_unix_secs();
        let clean_rid = rec.room_hand_id.trim().trim_start_matches('#').trim();
        self.conn.execute(
            "INSERT INTO cabinet_asks (
                ask_id, scope_key, remote_hand_id, eval_key, dedup_key, room_hand_id,
                hero_nick, thread_id, model, effort, prompt_text, status, answer_md,
                answered_by, price_credits, error_text, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
             ON CONFLICT(ask_id) DO UPDATE SET
                eval_key = CASE WHEN excluded.eval_key != '' THEN excluded.eval_key ELSE cabinet_asks.eval_key END,
                dedup_key = CASE WHEN excluded.dedup_key != 0 THEN excluded.dedup_key ELSE cabinet_asks.dedup_key END,
                room_hand_id = CASE WHEN excluded.room_hand_id != '' THEN excluded.room_hand_id ELSE cabinet_asks.room_hand_id END,
                hero_nick = CASE WHEN excluded.hero_nick != '' THEN excluded.hero_nick ELSE cabinet_asks.hero_nick END,
                thread_id = CASE WHEN excluded.thread_id != '' THEN excluded.thread_id ELSE cabinet_asks.thread_id END,
                status = CASE
                    WHEN cabinet_asks.status IN ('done', 'refused') AND excluded.status = 'running' THEN cabinet_asks.status
                    ELSE excluded.status
                END,
                answer_md = CASE WHEN excluded.answer_md != '' THEN excluded.answer_md ELSE cabinet_asks.answer_md END,
                answered_by = CASE WHEN excluded.answered_by != '' THEN excluded.answered_by ELSE cabinet_asks.answered_by END,
                price_credits = excluded.price_credits,
                error_text = CASE
                    WHEN cabinet_asks.status IN ('done', 'refused') AND excluded.status = 'running' THEN cabinet_asks.error_text
                    ELSE excluded.error_text
                END,
                updated_at = MAX(cabinet_asks.updated_at, excluded.updated_at)",
            params![
                rec.ask_id,
                rec.scope_key,
                rec.remote_hand_id,
                rec.eval_key.trim(),
                rec.dedup_key as i64,
                clean_rid,
                rec.hero_nick.trim(),
                rec.thread_id.trim(),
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

    pub fn list_cabinet_asks(
        &self,
        scope_key: &str,
        remote_hand_id: &str,
    ) -> Result<Vec<BulochkaCabinetAskRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT ask_id, scope_key, remote_hand_id, eval_key, dedup_key, room_hand_id,
                    hero_nick, thread_id, model, effort, prompt_text, status, answer_md,
                    answered_by, price_credits, error_text, created_at, updated_at
             FROM cabinet_asks
             WHERE scope_key = ?1 AND remote_hand_id = ?2
             ORDER BY created_at ASC, ask_id ASC",
        )?;
        let rows = stmt
            .query_map(params![scope_key, remote_hand_id], map_cabinet_ask_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_cabinet_ask(&self, ask_id: &str) -> Result<Option<BulochkaCabinetAskRecord>> {
        self.conn
            .query_row(
                "SELECT ask_id, scope_key, remote_hand_id, eval_key, dedup_key, room_hand_id,
                        hero_nick, thread_id, model, effort, prompt_text, status, answer_md,
                        answered_by, price_credits, error_text, created_at, updated_at
                 FROM cabinet_asks
                 WHERE ask_id = ?1",
                params![ask_id],
                map_cabinet_ask_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Unified cross-view query returning all ask records for a hand matched by
    /// `(scope_key, remote_hand_id)`, `eval_key`, `dedup_keys`, or normalized `room_hand_id`
    /// with a hero-nick guard when both stored and query hero names are known.
    pub fn list_asks_for_hand(
        &self,
        scope_key: Option<&str>,
        remote_hand_id: Option<&str>,
        eval_key: Option<&str>,
        dedup_keys: &[u64],
        room_hand_id: Option<&str>,
        hero_nick: Option<&str>,
    ) -> Result<Vec<BulochkaCabinetAskRecord>> {
        let allow_hero_alias = hero_nick
            .map(str::trim)
            .is_some_and(|n| n.eq_ignore_ascii_case("Hero"));
        self.list_asks_for_hand_strict(
            scope_key,
            remote_hand_id,
            eval_key,
            dedup_keys,
            room_hand_id,
            hero_nick,
            allow_hero_alias,
            &[],
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_asks_for_hand_strict(
        &self,
        scope_key: Option<&str>,
        remote_hand_id: Option<&str>,
        eval_key: Option<&str>,
        dedup_keys: &[u64],
        room_hand_id: Option<&str>,
        hero_nick: Option<&str>,
        allow_hero_alias: bool,
        other_seat_nicks: &[String],
    ) -> Result<Vec<BulochkaCabinetAskRecord>> {
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        let mut ors: Vec<String> = Vec::new();

        let sk_clean = scope_key.map(str::trim).filter(|s| !s.is_empty());
        let rh_clean = remote_hand_id.map(str::trim).filter(|s| !s.is_empty());
        if let (Some(sk), Some(rh)) = (sk_clean, rh_clean) {
            vals.push(rusqlite::types::Value::Text(sk.to_string()));
            let p_sk = vals.len();
            vals.push(rusqlite::types::Value::Text(rh.to_string()));
            let p_rh = vals.len();
            ors.push(format!("(scope_key = ?{p_sk} AND remote_hand_id = ?{p_rh})"));
        }

        let ek_clean = eval_key.map(str::trim).filter(|s| !s.is_empty());
        if let Some(ek) = ek_clean {
            vals.push(rusqlite::types::Value::Text(ek.to_string()));
            let p_ek = vals.len();
            ors.push(format!(
                "((eval_key != '' AND eval_key = ?{p_ek}) OR (scope_key = 'global_study' AND remote_hand_id = ?{p_ek}))"
            ));
        }

        let mut clean_dedups: Vec<u64> = Vec::new();
        for &dk in dedup_keys {
            if dk != 0 && !clean_dedups.contains(&dk) {
                clean_dedups.push(dk);
                if clean_dedups.len() >= 32 {
                    break;
                }
            }
        }
        if !clean_dedups.is_empty() {
            let mut phs = Vec::with_capacity(clean_dedups.len());
            for &dk in &clean_dedups {
                vals.push(rusqlite::types::Value::Integer(dk as i64));
                phs.push(format!("?{}", vals.len()));
            }
            ors.push(format!("(dedup_key != 0 AND dedup_key IN ({}))", phs.join(",")));
        }

        let norm_rid = room_hand_id
            .map(normalize_room_hand_id_for_link)
            .filter(|s| !s.is_empty());
        if let Some(ref nr) = norm_rid {
            vals.push(rusqlite::types::Value::Text(nr.clone()));
            let p_nr = vals.len();
            ors.push(format!(
                "(room_hand_id != '' AND LTRIM(TRIM(LOWER(room_hand_id)), '#') = ?{p_nr})"
            ));
        }

        if ors.is_empty() {
            return Ok(Vec::new());
        }

        let sql = format!(
            "SELECT ask_id, scope_key, remote_hand_id, eval_key, dedup_key, room_hand_id,
                    hero_nick, thread_id, model, effort, prompt_text, status, answer_md,
                    answered_by, price_credits, error_text, created_at, updated_at
             FROM cabinet_asks
             WHERE {}
             ORDER BY created_at ASC, ask_id ASC",
            ors.join(" OR ")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(vals.iter()), map_cabinet_ask_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let want_hn = hero_nick.map(str::trim).filter(|s| !s.is_empty());
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut out: Vec<BulochkaCabinetAskRecord> = Vec::with_capacity(rows.len());
        for row in rows {
            if !seen_ids.insert(row.ask_id.clone()) {
                continue;
            }
            // Reject cross-room room_hand_id collisions whenever both query and row carry non-zero dedup keys.
            if !clean_dedups.is_empty() && row.dedup_key != 0 && !clean_dedups.contains(&row.dedup_key) {
                let exact_eval = ek_clean.is_some_and(|ek| {
                    row.eval_key == ek
                        || (row.scope_key == "global_study" && row.remote_hand_id == ek)
                });
                if !exact_eval {
                    continue;
                }
            }
            if !ask_row_matches_hero_strict(
                &row.hero_nick,
                want_hn,
                allow_hero_alias,
                other_seat_nicks,
            ) {
                continue;
            }
            out.push(row);
        }
        Ok(out)
    }

    pub fn find_ask_by_thread_id(&self, thread_id: &str) -> Result<Option<BulochkaCabinetAskRecord>> {
        let tid = thread_id.trim();
        if tid.is_empty() {
            return Ok(None);
        }
        self.conn
            .query_row(
                "SELECT ask_id, scope_key, remote_hand_id, eval_key, dedup_key, room_hand_id,
                        hero_nick, thread_id, model, effort, prompt_text, status, answer_md,
                        answered_by, price_credits, error_text, created_at, updated_at
                 FROM cabinet_asks
                 WHERE thread_id = ?1
                 ORDER BY CASE WHEN eval_key != '' OR dedup_key != 0 OR room_hand_id != '' THEN 0 ELSE 1 END,
                          created_at ASC, ask_id ASC
                 LIMIT 1",
                params![tid],
                map_cabinet_ask_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Look up `(eval_key, dedup_key, hero_nick, remote_hand_id)` from synced `global_hand_evals`,
    /// `global_study_set_hands`, or `cabinet_mistakes` matching `room_hand_id`.
    pub fn find_hand_link_by_room_hand_id(
        &self,
        room_hand_id: &str,
        hero_nick: Option<&str>,
    ) -> Result<Option<(String, u64, String, String)>> {
        let norm = normalize_room_hand_id_for_link(room_hand_id);
        if norm.is_empty() {
            return Ok(None);
        }
        let want_hn = hero_nick.map(str::trim).filter(|s| !s.is_empty());
        let pick_best = |candidates: Vec<(String, u64, String, String)>| -> Option<(String, u64, String, String)> {
            if let Some(want) = want_hn {
                if let Some(exact) = candidates
                    .iter()
                    .find(|(_, _, hn, _)| !hn.trim().is_empty() && hn.trim().eq_ignore_ascii_case(want))
                {
                    return Some(exact.clone());
                }
                if let Some(empty_hn) = candidates.iter().find(|(_, _, hn, _)| hn.trim().is_empty()) {
                    return Some(empty_hn.clone());
                }
                return None;
            }
            candidates.into_iter().next()
        };

        {
            let mut stmt = self.conn.prepare(
                "SELECT eval_key, dedup_key, hero_nick
                 FROM global_hand_evals
                 WHERE room_hand_id != '' AND LTRIM(TRIM(LOWER(room_hand_id)), '#') = ?1
                 ORDER BY (source = 'evaluate') DESC, updated_at DESC
                 LIMIT 8",
            )?;
            let rows = stmt
                .query_map(params![norm], |r| {
                    let ek: String = r.get(0)?;
                    let dk = r.get::<_, i64>(1)? as u64;
                    let hn: String = r.get(2)?;
                    Ok((ek.clone(), dk, hn, ek))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if let Some(hit) = pick_best(rows) {
                return Ok(Some(hit));
            }
        }
        {
            let mut stmt = self.conn.prepare(
                "SELECT eval_key, dedup_key, hero_nick
                 FROM global_study_set_hands
                 WHERE room_hand_id != '' AND LTRIM(TRIM(LOWER(room_hand_id)), '#') = ?1
                 LIMIT 8",
            )?;
            let rows = stmt
                .query_map(params![norm], |r| {
                    let ek: String = r.get(0)?;
                    let dk = r.get::<_, i64>(1)? as u64;
                    let hn: String = r.get(2)?;
                    Ok((ek.clone(), dk, hn, ek))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if let Some(hit) = pick_best(rows) {
                return Ok(Some(hit));
            }
        }
        {
            let mut stmt = self.conn.prepare(
                "SELECT remote_hand_id, dedup_key, hero_nick, room_hand_id
                 FROM cabinet_mistakes
                 WHERE room_hand_id != '' AND LTRIM(TRIM(LOWER(room_hand_id)), '#') = ?1
                 ORDER BY updated_at DESC
                 LIMIT 8",
            )?;
            let rows = stmt
                .query_map(params![norm], |r| {
                    let remote_hid: String = r.get(0)?;
                    let dk = r.get::<_, i64>(1)? as u64;
                    let hn: String = r.get(2)?;
                    let rid: String = r.get(3)?;
                    let ek = compute_global_eval_key(dk, &rid, &hn, "cabinet", 0, 0);
                    Ok((ek, dk, hn, remote_hid))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if let Some(hit) = pick_best(rows) {
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    /// Fast O(asks) scan returning all known ask identifiers for list badges (`status != 'error'`).
    pub fn load_ask_presence(&self) -> Result<AskPresenceSet> {
        let mut stmt = self.conn.prepare(
            "SELECT remote_hand_id, eval_key, dedup_key, room_hand_id, hero_nick
             FROM cabinet_asks
             WHERE status != 'error'",
        )?;
        let mut out = AskPresenceSet::default();
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? as u64,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        for r in rows {
            let (rh, ek, dk, rid, hn) = r?;
            let hn_norm = hn.trim().to_string();
            let rh_t = rh.trim();
            if !rh_t.is_empty() {
                out.remote_hand_ids.insert(rh_t.to_string());
                let vec = out.remote_hid_heroes.entry(rh_t.to_string()).or_default();
                if !vec.iter().any(|s| s.eq_ignore_ascii_case(&hn_norm)) {
                    vec.push(hn_norm.clone());
                }
            }
            let ek_t = ek.trim();
            if !ek_t.is_empty() {
                out.eval_keys.insert(ek_t.to_string());
                let vec = out.eval_key_heroes.entry(ek_t.to_string()).or_default();
                if !vec.iter().any(|s| s.eq_ignore_ascii_case(&hn_norm)) {
                    vec.push(hn_norm.clone());
                }
            }
            if dk != 0 {
                out.dedup_keys.insert(dk);
                let vec = out.dedup_heroes.entry(dk).or_default();
                if !vec.iter().any(|s| s.eq_ignore_ascii_case(&hn_norm)) {
                    vec.push(hn_norm.clone());
                }
            }
            let nr = normalize_room_hand_id_for_link(&rid);
            if !nr.is_empty() {
                out.norm_room_hand_ids.insert(nr.clone());
                let vec = out.room_hid_heroes.entry(nr).or_default();
                if !vec.iter().any(|s| s.eq_ignore_ascii_case(&hn_norm)) {
                    vec.push(hn_norm);
                }
            }
        }
        Ok(out)
    }

    // ------------------------------------------------------------------------
    // Global Study Sets & `/evaluate` Cache
    // ------------------------------------------------------------------------

    pub fn upsert_global_hand_eval(&self, rec: &BulochkaGlobalEvalRecord) -> Result<()> {
        let now = now_unix_secs();
        self.conn.execute(
            GLOBAL_EVAL_UPSERT_SQL,
            params![
                rec.eval_key,
                rec.dedup_key as i64,
                rec.room_hand_id,
                rec.room,
                rec.hero_nick,
                rec.position,
                rec.hole_cards,
                rec.board_cards,
                rec.timestamp_utc,
                rec.net_bb,
                rec.source,
                rec.worst_zone,
                rec.primary_topic,
                rec.primary_street,
                rec.hero_dec_index as i64,
                rec.min_hero_prob,
                i64::from(rec.reviewed),
                i64::from(rec.starred),
                rec.payload_json,
                rec.raw_text,
                rec.source_db_path,
                rec.source_hand_uid as i64,
                rec.source_hero_pid as i64,
                if rec.updated_at > 0 { rec.updated_at } else { now },
            ],
        )?;
        Ok(())
    }

    pub fn upsert_global_hand_evals(&mut self, recs: &[BulochkaGlobalEvalRecord]) -> Result<usize> {
        if recs.is_empty() {
            return Ok(0);
        }
        let now = now_unix_secs();
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(GLOBAL_EVAL_UPSERT_SQL)?;
            for rec in recs {
                stmt.execute(params![
                    rec.eval_key,
                    rec.dedup_key as i64,
                    rec.room_hand_id,
                    rec.room,
                    rec.hero_nick,
                    rec.position,
                    rec.hole_cards,
                    rec.board_cards,
                    rec.timestamp_utc,
                    rec.net_bb,
                    rec.source,
                    rec.worst_zone,
                    rec.primary_topic,
                    rec.primary_street,
                    rec.hero_dec_index as i64,
                    rec.min_hero_prob,
                    i64::from(rec.reviewed),
                    i64::from(rec.starred),
                    rec.payload_json,
                    rec.raw_text,
                    rec.source_db_path,
                    rec.source_hand_uid as i64,
                    rec.source_hero_pid as i64,
                    if rec.updated_at > 0 { rec.updated_at } else { now },
                ])?;
            }
        }
        tx.commit()?;
        Ok(recs.len())
    }

    pub fn get_global_hand_eval(&self, eval_key: &str) -> Result<Option<BulochkaGlobalEvalRecord>> {
        self.conn
            .query_row(
                "SELECT eval_key, dedup_key, room_hand_id, room, hero_nick, position,
                        hole_cards, board_cards, timestamp_utc, net_bb, source, worst_zone,
                        primary_topic, primary_street, hero_dec_index, min_hero_prob,
                        reviewed, starred, payload_json, raw_text, source_db_path,
                        source_hand_uid, source_hero_pid, updated_at
                 FROM global_hand_evals
                 WHERE eval_key = ?1",
                params![eval_key],
                map_global_eval_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn get_global_hand_evals_by_keys(
        &self,
        keys: &[String],
    ) -> Result<HashMap<String, BulochkaGlobalEvalRecord>> {
        let mut out = HashMap::new();
        if keys.is_empty() {
            return Ok(out);
        }
        for chunk in keys.chunks(400) {
            let phs = (0..chunk.len())
                .map(|i| format!("?{}", i + 1))
                .collect::<Vec<_>>()
                .join(",");
            let vals: Vec<rusqlite::types::Value> = chunk
                .iter()
                .map(|k| rusqlite::types::Value::Text(k.clone()))
                .collect();
            let sql = format!(
                "SELECT eval_key, dedup_key, room_hand_id, room, hero_nick, position,
                        hole_cards, board_cards, timestamp_utc, net_bb, source, worst_zone,
                        primary_topic, primary_street, hero_dec_index, min_hero_prob,
                        reviewed, starred, payload_json, raw_text, source_db_path,
                        source_hand_uid, source_hero_pid, updated_at
                 FROM global_hand_evals
                 WHERE eval_key IN ({phs})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(vals.iter()), map_global_eval_row)?;
            for r in rows {
                let rec = r?;
                out.insert(rec.eval_key.clone(), rec);
            }
        }
        Ok(out)
    }

    pub fn find_global_hand_eval_by_dedup(
        &self,
        dedup_key: u64,
        hero_nick: Option<&str>,
        only_evaluate: bool,
    ) -> Result<Option<BulochkaGlobalEvalRecord>> {
        if dedup_key == 0 {
            return Ok(None);
        }
        let nick = hero_nick.map(str::trim).filter(|s| !s.is_empty());
        let src_clause = if only_evaluate {
            " AND source = 'evaluate'"
        } else {
            ""
        };
        if let Some(n) = nick {
            let sql = format!(
                "SELECT eval_key, dedup_key, room_hand_id, room, hero_nick, position,
                        hole_cards, board_cards, timestamp_utc, net_bb, source, worst_zone,
                        primary_topic, primary_street, hero_dec_index, min_hero_prob,
                        reviewed, starred, payload_json, raw_text, source_db_path,
                        source_hand_uid, source_hero_pid, updated_at
                 FROM global_hand_evals
                 WHERE dedup_key = ?1 AND (LOWER(hero_nick) = LOWER(?2) OR hero_nick = ''){src_clause}
                 ORDER BY CASE WHEN LOWER(hero_nick) = LOWER(?2) THEN 0 ELSE 1 END,
                          (source = 'evaluate') DESC,
                          updated_at DESC
                 LIMIT 1"
            );
            return self
                .conn
                .query_row(&sql, params![dedup_key as i64, n], map_global_eval_row)
                .optional()
                .map_err(Into::into);
        }
        let sql = format!(
            "SELECT eval_key, dedup_key, room_hand_id, room, hero_nick, position,
                    hole_cards, board_cards, timestamp_utc, net_bb, source, worst_zone,
                    primary_topic, primary_street, hero_dec_index, min_hero_prob,
                    reviewed, starred, payload_json, raw_text, source_db_path,
                    source_hand_uid, source_hero_pid, updated_at
             FROM global_hand_evals
             WHERE dedup_key = ?1{src_clause}
             ORDER BY (source = 'evaluate') DESC, updated_at DESC
             LIMIT 1"
        );
        self.conn
            .query_row(&sql, params![dedup_key as i64], map_global_eval_row)
            .optional()
            .map_err(Into::into)
    }

    /// All global evaluation rows for a `dedup_key` regardless of nick (`evaluate` rows first, newest first).
    pub fn list_global_hand_evals_by_dedup(
        &self,
        dedup_key: u64,
    ) -> Result<Vec<BulochkaGlobalEvalRecord>> {
        if dedup_key == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT eval_key, dedup_key, room_hand_id, room, hero_nick, position,
                    hole_cards, board_cards, timestamp_utc, net_bb, source, worst_zone,
                    primary_topic, primary_street, hero_dec_index, min_hero_prob,
                    reviewed, starred, payload_json, raw_text, source_db_path,
                    source_hand_uid, source_hero_pid, updated_at
             FROM global_hand_evals
             WHERE dedup_key = ?1
             ORDER BY (source = 'evaluate') DESC, updated_at DESC",
        )?;
        let rows = stmt.query_map(params![dedup_key as i64], map_global_eval_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_global_single_eval_hands(
        &self,
        hero_nicks: Option<&[String]>,
        limit: usize,
    ) -> Result<Vec<BulochkaGlobalEvalRecord>> {
        let scopes: Option<Vec<(Option<String>, String)>> =
            hero_nicks.map(|nicks| nicks.iter().map(|n| (None, n.clone())).collect());
        let (rows, _) = self.list_global_single_eval_hands_scoped(scopes.as_deref(), limit)?;
        Ok(rows)
    }

    pub fn list_global_single_eval_hands_scoped(
        &self,
        hero_scopes: Option<&[(Option<String>, String)]>,
        limit: usize,
    ) -> Result<(Vec<BulochkaGlobalEvalRecord>, u64)> {
        let mut conds = vec!["source = 'evaluate'".to_string()];
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(scopes) = hero_scopes {
            let mut scope_parts: Vec<String> = Vec::new();
            for (rm_opt, nick_raw) in scopes {
                let n = nick_raw.trim();
                if n.is_empty() {
                    continue;
                }
                vals.push(rusqlite::types::Value::Text(n.to_string()));
                let nick_idx = vals.len();
                let rm_clean = rm_opt
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"));
                if let Some(rm) = rm_clean {
                    vals.push(rusqlite::types::Value::Text(rm.to_string()));
                    let rm_idx = vals.len();
                    scope_parts.push(format!(
                        "(LOWER(hero_nick) = LOWER(?{nick_idx}) AND LOWER(room) = LOWER(?{rm_idx}))"
                    ));
                } else {
                    scope_parts.push(format!("LOWER(hero_nick) = LOWER(?{nick_idx})"));
                }
            }
            if scope_parts.is_empty() {
                return Ok((Vec::new(), 0));
            }
            conds.push(format!("({})", scope_parts.join(" OR ")));
        }
        let where_sql = conds.join(" AND ");
        let total_sql = format!("SELECT COUNT(*) FROM global_hand_evals WHERE {where_sql}");
        let total_matched: u64 = self
            .conn
            .query_row(&total_sql, rusqlite::params_from_iter(vals.iter()), |r| {
                r.get::<_, i64>(0)
            })?
            .max(0) as u64;

        vals.push(rusqlite::types::Value::Integer(limit.clamp(1, 5_000) as i64));
        let sql = format!(
            "SELECT eval_key, dedup_key, room_hand_id, room, hero_nick, position,
                    hole_cards, board_cards, timestamp_utc, net_bb, source, worst_zone,
                    primary_topic, primary_street, hero_dec_index, min_hero_prob,
                    reviewed, starred, payload_json, raw_text, source_db_path,
                    source_hand_uid, source_hero_pid, updated_at
             FROM global_hand_evals
             WHERE {where_sql}
             ORDER BY updated_at DESC, timestamp_utc DESC
             LIMIT ?{}",
            vals.len()
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(vals.iter()), map_global_eval_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok((rows, total_matched))
    }

    pub fn list_global_eval_badges_by_dedups(
        &self,
        dedup_keys: &[u64],
    ) -> Result<HashMap<u64, Vec<GlobalEvalBadgeRow>>> {
        let mut out: HashMap<u64, Vec<GlobalEvalBadgeRow>> = HashMap::new();
        let mut seen: HashSet<u64> = HashSet::new();
        let mut clean: Vec<u64> = Vec::with_capacity(dedup_keys.len().min(500));
        for &dk in dedup_keys {
            if dk != 0 && seen.insert(dk) {
                clean.push(dk);
                if clean.len() >= 500 {
                    break;
                }
            }
        }
        if clean.is_empty() {
            return Ok(out);
        }
        let mut vals: Vec<rusqlite::types::Value> = Vec::with_capacity(clean.len());
        let phs: Vec<String> = clean
            .iter()
            .map(|&dk| {
                vals.push(rusqlite::types::Value::Integer(dk as i64));
                format!("?{}", vals.len())
            })
            .collect();
        let sql = format!(
            "SELECT dedup_key, hero_nick, source, worst_zone, primary_topic,
                    primary_street, hero_dec_index, min_hero_prob, reviewed, starred,
                    updated_at, payload_json
             FROM global_hand_evals
             WHERE dedup_key IN ({})
             ORDER BY (source = 'evaluate') DESC, updated_at DESC",
            phs.join(",")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(vals.iter()), |r| {
                let payload_str = r.get_ref(11).ok().and_then(|v| v.as_str().ok());
                let model_ver = payload_str.map(extract_json_model_ver).unwrap_or(0);
                let payload_hero = payload_str.and_then(extract_json_hero_nick);
                Ok(GlobalEvalBadgeRow {
                    dedup_key: r.get::<_, i64>(0)? as u64,
                    hero_nick: r.get(1)?,
                    payload_hero,
                    source: r.get(2)?,
                    worst_zone: r.get(3)?,
                    primary_topic: r.get(4)?,
                    primary_street: r.get(5)?,
                    hero_dec_index: r.get::<_, i64>(6)?.max(0) as u32,
                    min_hero_prob: r.get(7)?,
                    reviewed: r.get::<_, i64>(8)? != 0,
                    starred: r.get::<_, i64>(9)? != 0,
                    updated_at: r.get(10)?,
                    model_ver,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for row in rows {
            out.entry(row.dedup_key).or_default().push(row);
        }
        Ok(out)
    }

    pub fn mark_global_hand_eval(
        &self,
        eval_key: &str,
        reviewed: Option<bool>,
        starred: Option<bool>,
    ) -> Result<bool> {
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
        let k_idx = vals.len() + 1;
        vals.push(rusqlite::types::Value::Text(eval_key.to_string()));
        let sql = format!(
            "UPDATE global_hand_evals SET {} WHERE eval_key = ?{k_idx}",
            sets.join(", ")
        );
        let n = self
            .conn
            .execute(&sql, rusqlite::params_from_iter(vals.iter()))?;
        Ok(n > 0)
    }

    pub fn mark_global_hand_eval_by_dedup(
        &self,
        dedup_key: u64,
        hero_nick: Option<&str>,
        reviewed: Option<bool>,
        starred: Option<bool>,
    ) -> Result<bool> {
        if dedup_key == 0 {
            return Ok(false);
        }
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
        let dk_idx = vals.len() + 1;
        vals.push(rusqlite::types::Value::Integer(dedup_key as i64));
        let sql = if let Some(n) = hero_nick.map(str::trim).filter(|s| !s.is_empty()) {
            let n_idx = vals.len() + 1;
            vals.push(rusqlite::types::Value::Text(n.to_string()));
            format!(
                "UPDATE global_hand_evals SET {} WHERE dedup_key = ?{dk_idx} AND LOWER(hero_nick) = LOWER(?{n_idx})",
                sets.join(", ")
            )
        } else {
            format!(
                "UPDATE global_hand_evals SET {} WHERE dedup_key = ?{dk_idx}",
                sets.join(", ")
            )
        };
        let n = self
            .conn
            .execute(&sql, rusqlite::params_from_iter(vals.iter()))?;
        Ok(n > 0)
    }

    pub fn upsert_global_study_set(
        &self,
        rec: &BulochkaStudySetRecord,
        source_db_path: &str,
    ) -> Result<()> {
        let _ = self
            .conn
            .execute("DELETE FROM pending_study_set_deletes WHERE set_id = ?1", params![rec.set_id]);
        let now = now_unix_secs();
        self.conn.execute(
            "INSERT INTO global_study_sets (
                set_id, name, mode, subject_label, hero_player_id, alias_id,
                focus_street, stat_id, remote_upload_id, status,
                total_hands, done_hands, cached_hands, failed_hands, charged_hands,
                error_text, created_at, updated_at, source_db_path
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
             ON CONFLICT(set_id) DO UPDATE SET
                name = excluded.name,
                remote_upload_id = CASE WHEN excluded.remote_upload_id != '' THEN excluded.remote_upload_id ELSE global_study_sets.remote_upload_id END,
                status = excluded.status,
                total_hands = excluded.total_hands,
                done_hands = excluded.done_hands,
                cached_hands = excluded.cached_hands,
                failed_hands = excluded.failed_hands,
                charged_hands = excluded.charged_hands,
                error_text = excluded.error_text,
                updated_at = excluded.updated_at,
                source_db_path = CASE WHEN excluded.source_db_path != '' THEN excluded.source_db_path ELSE global_study_sets.source_db_path END",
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
                source_db_path,
            ],
        )?;
        Ok(())
    }

    pub fn get_global_study_set(
        &self,
        set_id: &str,
    ) -> Result<Option<(BulochkaStudySetRecord, String)>> {
        self.conn
            .query_row(
                "SELECT set_id, name, mode, subject_label, hero_player_id, alias_id,
                        focus_street, stat_id, remote_upload_id, status,
                        total_hands, done_hands, cached_hands, failed_hands, charged_hands,
                        error_text, created_at, updated_at, source_db_path
                 FROM global_study_sets
                 WHERE set_id = ?1",
                params![set_id],
                |r| {
                    let rec = map_global_study_set_row(r)?;
                    let src: String = r.get(18)?;
                    Ok((rec, src))
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_global_study_sets(&self, limit: usize) -> Result<Vec<BulochkaStudySetRecord>> {
        if limit == 0 {
            let mut stmt = self.conn.prepare(
                "SELECT set_id, name, mode, subject_label, hero_player_id, alias_id,
                        focus_street, stat_id, remote_upload_id, status,
                        total_hands, done_hands, cached_hands, failed_hands, charged_hands,
                        error_text, created_at, updated_at
                 FROM global_study_sets
                 ORDER BY created_at DESC, updated_at DESC",
            )?;
            let rows = stmt
                .query_map([], map_global_study_set_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            return Ok(rows);
        }
        let mut stmt = self.conn.prepare(
            "SELECT set_id, name, mode, subject_label, hero_player_id, alias_id,
                    focus_street, stat_id, remote_upload_id, status,
                    total_hands, done_hands, cached_hands, failed_hands, charged_hands,
                    error_text, created_at, updated_at
             FROM global_study_sets
             ORDER BY created_at DESC, updated_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64], map_global_study_set_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_global_study_set(&mut self, set_id: &str) -> Result<bool> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM global_study_set_hands WHERE set_id = ?1",
            params![set_id],
        )?;
        let n = tx.execute(
            "DELETE FROM global_study_sets WHERE set_id = ?1",
            params![set_id],
        )?;
        tx.commit()?;
        Ok(n > 0)
    }

    pub fn enqueue_pending_study_set_delete(&self, set_id: &str, deleted_at_ms: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO pending_study_set_deletes (set_id, deleted_at_ms)
             VALUES (?1, ?2)
             ON CONFLICT(set_id) DO UPDATE SET deleted_at_ms = excluded.deleted_at_ms",
            params![set_id, deleted_at_ms],
        )?;
        Ok(())
    }

    pub fn remove_pending_study_set_delete(&self, set_id: &str) -> Result<bool> {
        let n = self.conn.execute(
            "DELETE FROM pending_study_set_deletes WHERE set_id = ?1",
            params![set_id],
        )?;
        Ok(n > 0)
    }

    pub fn list_pending_study_set_deletes(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT set_id FROM pending_study_set_deletes ORDER BY deleted_at_ms ASC, set_id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn replace_global_study_set_hands(
        &mut self,
        set_id: &str,
        items: &[BulochkaGlobalStudySetHandRecord],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM global_study_set_hands WHERE set_id = ?1",
            params![set_id],
        )?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO global_study_set_hands (
                    set_id, ord, eval_key, hand_uid, hero_player_id, dedup_key,
                    room_hand_id, room, hero_nick, position, hole_cards, board_cards,
                    timestamp_utc, net_bb, raw_text, status, error_text
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            )?;
            for item in items {
                stmt.execute(params![
                    item.set_id,
                    i64::from(item.ord),
                    item.eval_key,
                    item.hand_uid as i64,
                    item.hero_player_id as i64,
                    item.dedup_key as i64,
                    item.room_hand_id,
                    item.room,
                    item.hero_nick,
                    item.position,
                    item.hole_cards,
                    item.board_cards,
                    item.timestamp_utc,
                    item.net_bb,
                    item.raw_text,
                    item.status,
                    item.error_text,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn update_global_study_set_hand(
        &self,
        set_id: &str,
        eval_key: &str,
        status: &str,
        error_text: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE global_study_set_hands
             SET status = ?3, error_text = ?4
             WHERE set_id = ?1 AND eval_key = ?2",
            params![set_id, eval_key, status, error_text],
        )?;
        Ok(())
    }

    pub fn list_global_study_set_hands(
        &self,
        set_id: &str,
    ) -> Result<Vec<BulochkaGlobalStudySetHandRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT set_id, ord, eval_key, hand_uid, hero_player_id, dedup_key,
                    room_hand_id, room, hero_nick, position, hole_cards, board_cards,
                    timestamp_utc, net_bb, raw_text, status, error_text
             FROM global_study_set_hands
             WHERE set_id = ?1
             ORDER BY ord ASC",
        )?;
        let rows = stmt
            .query_map(params![set_id], map_global_study_set_hand_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_global_study_set_hand_by_eval_key(
        &self,
        eval_key: &str,
    ) -> Result<Option<BulochkaGlobalStudySetHandRecord>> {
        self.conn
            .query_row(
                "SELECT set_id, ord, eval_key, hand_uid, hero_player_id, dedup_key,
                        room_hand_id, room, hero_nick, position, hole_cards, board_cards,
                        timestamp_utc, net_bb, raw_text, status, error_text
                 FROM global_study_set_hands
                 WHERE eval_key = ?1
                 ORDER BY CASE WHEN raw_text != '' THEN 0 ELSE 1 END, ord ASC
                 LIMIT 1",
                params![eval_key],
                map_global_study_set_hand_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn sync_global_study_sets_for_upload(
        &mut self,
        remote_upload_id: &str,
        status: &str,
        done_hands: u64,
        charged_hands: u64,
        error_text: &str,
    ) -> Result<()> {
        if remote_upload_id.trim().is_empty() {
            return Ok(());
        }
        let now = now_unix_secs();
        let tx = self.conn.transaction()?;
        let set_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT set_id FROM global_study_sets WHERE remote_upload_id = ?1",
            )?;
            stmt.query_map(params![remote_upload_id], |r| r.get::<_, String>(0))?
                .filter_map(|r| r.ok())
                .collect()
        };
        if !set_ids.is_empty() {
            tx.execute(
                "UPDATE global_study_sets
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
                        "UPDATE global_study_set_hands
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

    pub fn is_legacy_study_db_migrated(&self, db_path_key: &str) -> Result<bool> {
        let hit: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM migrated_legacy_study_dbs WHERE db_path_key = ?1",
                params![db_path_key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(hit.is_some())
    }

    pub fn mark_legacy_study_db_migrated(
        &self,
        db_path_key: &str,
        sets_count: usize,
        evals_count: usize,
    ) -> Result<()> {
        let now = now_unix_secs();
        self.conn.execute(
            "INSERT INTO migrated_legacy_study_dbs (db_path_key, sets_count, evals_count, migrated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(db_path_key) DO UPDATE SET
                sets_count = excluded.sets_count,
                evals_count = excluded.evals_count,
                migrated_at = excluded.migrated_at",
            params![db_path_key, sets_count as i64, evals_count as i64, now],
        )?;
        Ok(())
    }

    pub fn list_study_folders(&self) -> Result<Vec<String>> {
        let mut folders = std::collections::BTreeSet::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT name FROM global_study_folders WHERE name != ''")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                let norm = normalize_study_folder_name(&r?);
                if !norm.is_empty() {
                    folders.insert(norm);
                }
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare("SELECT DISTINCT folder FROM global_study_sets WHERE folder != ''")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                let norm = normalize_study_folder_name(&r?);
                if !norm.is_empty() {
                    folders.insert(norm);
                }
            }
        }
        Ok(folders.into_iter().collect())
    }

    pub fn create_study_folder(&self, name: &str) -> Result<bool> {
        let norm = normalize_study_folder_name(name);
        if norm.is_empty() {
            return Ok(false);
        }
        let now_ms = now_unix_secs() * 1000;
        let mut acc = String::new();
        for seg in norm.split('/') {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(seg);
            self.conn.execute(
                "INSERT OR IGNORE INTO global_study_folders (name, created_at_ms) VALUES (?1, ?2)",
                params![acc, now_ms],
            )?;
        }
        Ok(true)
    }

    pub fn rename_study_folder(&mut self, old_name: &str, new_name: &str) -> Result<usize> {
        let old_norm = normalize_study_folder_name(old_name);
        let new_norm = normalize_study_folder_name(new_name);
        if old_norm.is_empty() || new_norm.is_empty() || old_norm == new_norm {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let old_prefix = format!("{old_norm}/");
        let escaped_old_prefix = escape_sql_like(&old_prefix);
        let like = format!("{escaped_old_prefix}%");
        let existing_folders: Vec<(String, i64)> = {
            let mut stmt = tx.prepare(
                "SELECT name, created_at_ms FROM global_study_folders WHERE name = ?1 OR name LIKE ?2 ESCAPE '\\'",
            )?;
            stmt.query_map(params![old_norm, like], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let now_ms = now_unix_secs() * 1000;
        // Ensure target ancestors exist too
        let mut acc = String::new();
        for seg in new_norm.split('/') {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(seg);
            tx.execute(
                "INSERT OR IGNORE INTO global_study_folders (name, created_at_ms) VALUES (?1, ?2)",
                params![acc, now_ms],
            )?;
        }
        let mut changed = 0usize;
        for (fname, created_ms) in &existing_folders {
            let updated_name = if fname == &old_norm {
                new_norm.clone()
            } else if let Some(rest) = fname.strip_prefix(&old_prefix) {
                format!("{new_norm}/{rest}")
            } else {
                continue;
            };
            tx.execute(
                "INSERT OR IGNORE INTO global_study_folders (name, created_at_ms) VALUES (?1, ?2)",
                params![updated_name, created_ms],
            )?;
            changed += tx.execute(
                "DELETE FROM global_study_folders WHERE name = ?1",
                params![fname],
            )?;
        }
        let affected_sets: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT set_id, folder FROM global_study_sets WHERE folder = ?1 OR folder LIKE ?2 ESCAPE '\\'",
            )?;
            let like = format!("{escaped_old_prefix}%");
            stmt.query_map(params![old_norm, like], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        for (sid, sfolder) in affected_sets {
            let updated_folder = if sfolder == old_norm {
                new_norm.clone()
            } else if let Some(rest) = sfolder.strip_prefix(&old_prefix) {
                format!("{new_norm}/{rest}")
            } else {
                continue;
            };
            changed += tx.execute(
                "UPDATE global_study_sets SET folder = ?2 WHERE set_id = ?1",
                params![sid, updated_folder],
            )?;
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn delete_study_folder(&mut self, name: &str) -> Result<usize> {
        let norm = normalize_study_folder_name(name);
        if norm.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let prefix = format!("{norm}/");
        // substr compare is case-sensitive and has no wildcards, unlike LIKE.
        let n_sets = tx.execute(
            "UPDATE global_study_sets SET folder = '' WHERE folder = ?1 OR substr(folder, 1, length(?2)) = ?2",
            params![norm, prefix],
        )?;
        let n_folders = tx.execute(
            "DELETE FROM global_study_folders WHERE name = ?1 OR substr(name, 1, length(?2)) = ?2",
            params![norm, prefix],
        )?;
        tx.commit()?;
        Ok(n_sets + n_folders)
    }

    pub fn set_study_set_folder(&self, set_id: &str, folder: &str) -> Result<bool> {
        let norm = normalize_study_folder_name(folder);
        if !norm.is_empty() {
            let _ = self.create_study_folder(&norm)?;
        }
        let n = self.conn.execute(
            "UPDATE global_study_sets SET folder = ?2 WHERE set_id = ?1",
            params![set_id, norm],
        )?;
        Ok(n > 0)
    }

    pub fn list_study_set_folders_map(&self) -> Result<HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT set_id, folder FROM global_study_sets WHERE folder != ''")?;
        let mut out = HashMap::new();
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for r in rows {
            let (sid, folder) = r?;
            let norm = normalize_study_folder_name(&folder);
            if !norm.is_empty() {
                out.insert(sid, norm);
            }
        }
        Ok(out)
    }

    pub fn set_global_eval_pay_key(
        &self,
        eval_key: &str,
        pay_key: &str,
        remote_updated_at_ms: i64,
    ) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE global_hand_evals
             SET pay_key = CASE WHEN ?2 != '' THEN ?2 ELSE pay_key END,
                 remote_updated_at_ms = CASE WHEN ?3 > remote_updated_at_ms THEN ?3 ELSE remote_updated_at_ms END
             WHERE eval_key = ?1",
            params![eval_key, pay_key.trim(), remote_updated_at_ms],
        )?;
        Ok(n > 0)
    }

    pub fn get_global_eval_by_pay_key(
        &self,
        pay_key: &str,
    ) -> Result<Option<BulochkaGlobalEvalRecord>> {
        let k = pay_key.trim();
        if k.is_empty() {
            return Ok(None);
        }
        self.conn
            .query_row(
                "SELECT eval_key, dedup_key, room_hand_id, room, hero_nick, position,
                        hole_cards, board_cards, timestamp_utc, net_bb, source, worst_zone,
                        primary_topic, primary_street, hero_dec_index, min_hero_prob,
                        reviewed, starred, payload_json, raw_text, source_db_path,
                        source_hand_uid, source_hero_pid, updated_at
                 FROM global_hand_evals
                 WHERE pay_key = ?1
                 LIMIT 1",
                params![k],
                map_global_eval_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_global_eval_pay_keys(&self) -> Result<HashMap<String, String>> {
        let mut stmt = self.conn.prepare(
            "SELECT pay_key, eval_key FROM global_hand_evals WHERE pay_key != ''",
        )?;
        let mut out = HashMap::new();
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for r in rows {
            let (pk, ek) = r?;
            out.insert(pk, ek);
        }
        Ok(out)
    }

    pub fn get_global_eval_pay_key(&self, eval_key: &str) -> Result<Option<String>> {
        let k = eval_key.trim();
        if k.is_empty() {
            return Ok(None);
        }
        let res: Option<String> = self
            .conn
            .query_row(
                "SELECT pay_key FROM global_hand_evals WHERE eval_key = ?1 AND pay_key != ''",
                params![k],
                |r| r.get(0),
            )
            .optional()?;
        Ok(res.filter(|s| !s.trim().is_empty()))
    }

    pub fn get_global_eval_remote_updated_at(&self, eval_key: &str) -> Result<i64> {
        let k = eval_key.trim();
        if k.is_empty() {
            return Ok(0);
        }
        let ts: Option<i64> = self
            .conn
            .query_row(
                "SELECT remote_updated_at_ms FROM global_hand_evals WHERE eval_key = ?1",
                params![k],
                |r| r.get(0),
            )
            .optional()?;
        Ok(ts.unwrap_or(0))
    }

    pub fn find_global_eval_by_room_hand_and_hero(
        &self,
        room_hand_id: &str,
        hero_nick: &str,
    ) -> Result<Option<BulochkaGlobalEvalRecord>> {
        let rid = room_hand_id.trim();
        if rid.is_empty() {
            return Ok(None);
        }
        let nick = hero_nick.trim();
        if nick.is_empty() {
            return self
                .conn
                .query_row(
                    "SELECT eval_key, dedup_key, room_hand_id, room, hero_nick, position,
                            hole_cards, board_cards, timestamp_utc, net_bb, source, worst_zone,
                            primary_topic, primary_street, hero_dec_index, min_hero_prob,
                            reviewed, starred, payload_json, raw_text, source_db_path,
                            source_hand_uid, source_hero_pid, updated_at
                     FROM global_hand_evals
                     WHERE room_hand_id = ?1
                     ORDER BY (source = 'evaluate') DESC, updated_at DESC
                     LIMIT 1",
                    params![rid],
                    map_global_eval_row,
                )
                .optional()
                .map_err(Into::into);
        }
        self.conn
            .query_row(
                "SELECT eval_key, dedup_key, room_hand_id, room, hero_nick, position,
                        hole_cards, board_cards, timestamp_utc, net_bb, source, worst_zone,
                        primary_topic, primary_street, hero_dec_index, min_hero_prob,
                        reviewed, starred, payload_json, raw_text, source_db_path,
                        source_hand_uid, source_hero_pid, updated_at
                 FROM global_hand_evals
                 WHERE room_hand_id = ?1 AND (LOWER(hero_nick) = LOWER(?2) OR hero_nick = '')
                 ORDER BY CASE WHEN LOWER(hero_nick) = LOWER(?2) THEN 0 ELSE 1 END,
                          (source = 'evaluate') DESC,
                          updated_at DESC
                 LIMIT 1",
                params![rid, nick],
                map_global_eval_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn find_global_eval_by_room_hand_and_hero_scoped(
        &self,
        room: &str,
        room_hand_id: &str,
        hero_nick: &str,
        dedup_key: u64,
    ) -> Result<Option<BulochkaGlobalEvalRecord>> {
        let rid = room_hand_id.trim();
        if rid.is_empty() {
            return Ok(None);
        }
        let room_norm = room.trim();
        let room_filter = if room_norm.eq_ignore_ascii_case("unknown") {
            ""
        } else {
            room_norm
        };
        let nick = hero_nick.trim();
        let dk_i64 = dedup_key as i64;
        if nick.is_empty() {
            let sql = "SELECT eval_key, dedup_key, room_hand_id, room, hero_nick, position,
                              hole_cards, board_cards, timestamp_utc, net_bb, source, worst_zone,
                              primary_topic, primary_street, hero_dec_index, min_hero_prob,
                              reviewed, starred, payload_json, raw_text, source_db_path,
                              source_hand_uid, source_hero_pid, updated_at
                       FROM global_hand_evals
                       WHERE room_hand_id = ?1
                         AND hero_nick = ''
                         AND (?2 = '' OR LOWER(room) = LOWER(?2))
                         AND (?3 = 0 OR dedup_key = 0 OR dedup_key = ?3)
                       ORDER BY (LOWER(room) = LOWER(?2)) DESC,
                                (source = 'evaluate') DESC,
                                updated_at DESC";
            if room_filter.is_empty() && dedup_key == 0 {
                let mut stmt = self.conn.prepare(sql)?;
                let mut rows = Vec::new();
                let mut rooms = std::collections::HashSet::new();
                for r in stmt.query_map(params![rid, room_filter, dk_i64], map_global_eval_row)? {
                    let rec = r?;
                    rooms.insert(rec.room.trim().to_ascii_lowercase());
                    rows.push(rec);
                }
                if rooms.len() > 1 {
                    return Ok(None);
                }
                return Ok(rows.into_iter().next());
            }
            let limited = format!("{sql}\nLIMIT 1");
            return self
                .conn
                .query_row(&limited, params![rid, room_filter, dk_i64], map_global_eval_row)
                .optional()
                .map_err(Into::into);
        }
        let sql = "SELECT eval_key, dedup_key, room_hand_id, room, hero_nick, position,
                          hole_cards, board_cards, timestamp_utc, net_bb, source, worst_zone,
                          primary_topic, primary_street, hero_dec_index, min_hero_prob,
                          reviewed, starred, payload_json, raw_text, source_db_path,
                          source_hand_uid, source_hero_pid, updated_at
                   FROM global_hand_evals
                   WHERE room_hand_id = ?1
                     AND (LOWER(hero_nick) = LOWER(?2) OR (hero_nick = '' AND ?3 != '' AND LOWER(room) = LOWER(?3)))
                     AND (?3 = '' OR room = '' OR LOWER(room) = LOWER(?3))
                     AND (?4 = 0 OR dedup_key = 0 OR dedup_key = ?4)
                   ORDER BY CASE WHEN LOWER(room) = LOWER(?3) AND LOWER(hero_nick) = LOWER(?2) THEN 0
                                 WHEN LOWER(hero_nick) = LOWER(?2) THEN 1
                                 ELSE 2 END,
                            (source = 'evaluate') DESC,
                            updated_at DESC";
        if room_filter.is_empty() && dedup_key == 0 {
            let mut stmt = self.conn.prepare(sql)?;
            let mut rows = Vec::new();
            let mut rooms = std::collections::HashSet::new();
            for r in stmt.query_map(params![rid, nick, room_filter, dk_i64], map_global_eval_row)? {
                let rec = r?;
                rooms.insert(rec.room.trim().to_ascii_lowercase());
                rows.push(rec);
            }
            if rooms.len() > 1 {
                return Ok(None);
            }
            return Ok(rows.into_iter().next());
        }
        let limited = format!("{sql}\nLIMIT 1");
        self.conn
            .query_row(
                &limited,
                params![rid, nick, room_filter, dk_i64],
                map_global_eval_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn set_study_set_remote_updated_at(
        &self,
        set_id: &str,
        remote_updated_at_ms: i64,
    ) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE global_study_sets SET remote_updated_at_ms = ?2 WHERE set_id = ?1",
            params![set_id, remote_updated_at_ms],
        )?;
        Ok(n > 0)
    }

    pub fn list_study_set_remote_timestamps(&self) -> Result<HashMap<String, i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT set_id, remote_updated_at_ms FROM global_study_sets")?;
        let mut out = HashMap::new();
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for r in rows {
            let (sid, ts) = r?;
            out.insert(sid, ts);
        }
        Ok(out)
    }

    pub fn get_cloud_sync_value(&self, scope_key: &str, key: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT value FROM bulochka_cloud_sync_state WHERE scope_key = ?1 AND key = ?2",
                params![scope_key, key],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn set_cloud_sync_value(&self, scope_key: &str, key: &str, value: &str) -> Result<()> {
        let now = now_unix_secs();
        self.conn.execute(
            "INSERT INTO bulochka_cloud_sync_state (scope_key, key, value, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(scope_key, key) DO UPDATE SET
                value = excluded.value,
                updated_at = excluded.updated_at",
            params![scope_key, key, value, now],
        )?;
        Ok(())
    }
}

fn ensure_cabinet_column(
    conn: &Connection,
    table: &str,
    col: &str,
    alter_sql: &str,
) -> Result<()> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&pragma)?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .collect();
    if !cols.iter().any(|c| c == col) {
        conn.execute(alter_sql, [])?;
    }
    Ok(())
}

fn normalize_study_folder_name(raw: &str) -> String {
    raw.split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

const GLOBAL_EVAL_UPSERT_SQL: &str = "
INSERT INTO global_hand_evals (
    eval_key, dedup_key, room_hand_id, room, hero_nick, position,
    hole_cards, board_cards, timestamp_utc, net_bb, source, worst_zone,
    primary_topic, primary_street, hero_dec_index, min_hero_prob,
    reviewed, starred, payload_json, raw_text, source_db_path,
    source_hand_uid, source_hero_pid, updated_at
) VALUES (
    ?1, ?2, ?3, ?4, ?5, ?6,
    ?7, ?8, ?9, ?10, ?11, ?12,
    ?13, ?14, ?15, ?16,
    ?17, ?18, ?19, ?20, ?21,
    ?22, ?23, ?24
)
ON CONFLICT(eval_key) DO UPDATE SET
    dedup_key = CASE WHEN excluded.dedup_key != 0 THEN excluded.dedup_key ELSE global_hand_evals.dedup_key END,
    room_hand_id = CASE WHEN excluded.room_hand_id != '' THEN excluded.room_hand_id ELSE global_hand_evals.room_hand_id END,
    room = CASE WHEN excluded.room != '' THEN excluded.room ELSE global_hand_evals.room END,
    hero_nick = CASE WHEN excluded.hero_nick != '' THEN excluded.hero_nick ELSE global_hand_evals.hero_nick END,
    position = CASE WHEN excluded.position != '' THEN excluded.position ELSE global_hand_evals.position END,
    hole_cards = CASE WHEN excluded.hole_cards != '' THEN excluded.hole_cards ELSE global_hand_evals.hole_cards END,
    board_cards = CASE WHEN excluded.board_cards != '' THEN excluded.board_cards ELSE global_hand_evals.board_cards END,
    timestamp_utc = CASE WHEN excluded.timestamp_utc > 0 THEN excluded.timestamp_utc ELSE global_hand_evals.timestamp_utc END,
    net_bb = CASE WHEN excluded.raw_text != '' OR global_hand_evals.raw_text = '' THEN excluded.net_bb ELSE global_hand_evals.net_bb END,
    source = CASE WHEN global_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate' THEN global_hand_evals.source ELSE excluded.source END,
    worst_zone = CASE WHEN global_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate' THEN global_hand_evals.worst_zone ELSE excluded.worst_zone END,
    primary_topic = CASE
        WHEN global_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate' THEN global_hand_evals.primary_topic
        WHEN excluded.primary_topic != '' THEN excluded.primary_topic
        ELSE global_hand_evals.primary_topic
    END,
    primary_street = CASE WHEN global_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate' THEN global_hand_evals.primary_street ELSE excluded.primary_street END,
    hero_dec_index = CASE WHEN global_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate' THEN global_hand_evals.hero_dec_index ELSE excluded.hero_dec_index END,
    min_hero_prob = CASE WHEN global_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate' THEN global_hand_evals.min_hero_prob ELSE excluded.min_hero_prob END,
    reviewed = CASE WHEN excluded.reviewed != 0 THEN 1 ELSE global_hand_evals.reviewed END,
    starred = CASE WHEN excluded.starred != 0 THEN 1 ELSE global_hand_evals.starred END,
    payload_json = CASE WHEN global_hand_evals.source = 'evaluate' AND excluded.source != 'evaluate' THEN global_hand_evals.payload_json ELSE excluded.payload_json END,
    raw_text = CASE WHEN excluded.raw_text != '' THEN excluded.raw_text ELSE global_hand_evals.raw_text END,
    source_db_path = CASE WHEN excluded.source_db_path != '' THEN excluded.source_db_path ELSE global_hand_evals.source_db_path END,
    source_hand_uid = CASE WHEN excluded.source_hand_uid != 0 THEN excluded.source_hand_uid ELSE global_hand_evals.source_hand_uid END,
    source_hero_pid = CASE WHEN excluded.source_hero_pid != 0 THEN excluded.source_hero_pid ELSE global_hand_evals.source_hero_pid END,
    updated_at = MAX(global_hand_evals.updated_at, excluded.updated_at)
";

fn map_cabinet_mistake_row(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<BulochkaCabinetMistakeRecord> {
    Ok(BulochkaCabinetMistakeRecord {
        scope_key: r.get(0)?,
        remote_hand_id: r.get(1)?,
        room_hand_id: r.get(2)?,
        room: r.get(3)?,
        hero_nick: r.get(4)?,
        position: r.get(5)?,
        hole_cards: r.get(6)?,
        board_cards: r.get(7)?,
        timestamp_utc: r.get(8)?,
        net_bb: r.get(9)?,
        worst_zone: r.get(10)?,
        primary_topic: r.get(11)?,
        primary_street: r.get(12)?,
        hero_dec_index: r.get::<_, i64>(13)?.max(0) as u32,
        min_hero_prob: r.get(14)?,
        reviewed: r.get::<_, i64>(15)? != 0,
        starred: r.get::<_, i64>(16)? != 0,
        payload_json: r.get(17)?,
        raw_text: r.get(18)?,
        dedup_key: r.get::<_, i64>(19)? as u64,
        updated_at: r.get(20)?,
    })
}

fn map_cabinet_ask_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BulochkaCabinetAskRecord> {
    Ok(BulochkaCabinetAskRecord {
        ask_id: r.get(0)?,
        scope_key: r.get(1)?,
        remote_hand_id: r.get(2)?,
        eval_key: r.get(3)?,
        dedup_key: r.get::<_, i64>(4)? as u64,
        room_hand_id: r.get(5)?,
        hero_nick: r.get(6)?,
        thread_id: r.get(7)?,
        model: r.get(8)?,
        effort: r.get(9)?,
        prompt_text: r.get(10)?,
        status: r.get(11)?,
        answer_md: r.get(12)?,
        answered_by: r.get(13)?,
        price_credits: r.get::<_, i64>(14)?.max(0) as u32,
        error_text: r.get(15)?,
        created_at: r.get(16)?,
        updated_at: r.get(17)?,
    })
}

fn map_global_eval_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BulochkaGlobalEvalRecord> {
    Ok(BulochkaGlobalEvalRecord {
        eval_key: r.get(0)?,
        dedup_key: r.get::<_, i64>(1)? as u64,
        room_hand_id: r.get(2)?,
        room: r.get(3)?,
        hero_nick: r.get(4)?,
        position: r.get(5)?,
        hole_cards: r.get(6)?,
        board_cards: r.get(7)?,
        timestamp_utc: r.get(8)?,
        net_bb: r.get(9)?,
        source: r.get(10)?,
        worst_zone: r.get(11)?,
        primary_topic: r.get(12)?,
        primary_street: r.get(13)?,
        hero_dec_index: r.get::<_, i64>(14)?.max(0) as u32,
        min_hero_prob: r.get(15)?,
        reviewed: r.get::<_, i64>(16)? != 0,
        starred: r.get::<_, i64>(17)? != 0,
        payload_json: r.get(18)?,
        raw_text: r.get(19)?,
        source_db_path: r.get(20)?,
        source_hand_uid: r.get::<_, i64>(21)?.max(0) as u64,
        source_hero_pid: r.get::<_, i64>(22)?.max(0) as u64,
        updated_at: r.get(23)?,
    })
}

fn map_global_study_set_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BulochkaStudySetRecord> {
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

fn map_global_study_set_hand_row(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<BulochkaGlobalStudySetHandRecord> {
    Ok(BulochkaGlobalStudySetHandRecord {
        set_id: r.get(0)?,
        ord: r.get::<_, i64>(1)?.max(0) as u32,
        eval_key: r.get(2)?,
        hand_uid: r.get::<_, i64>(3)?.max(0) as u64,
        hero_player_id: r.get::<_, i64>(4)?.max(0) as u64,
        dedup_key: r.get::<_, i64>(5)? as u64,
        room_hand_id: r.get(6)?,
        room: r.get(7)?,
        hero_nick: r.get(8)?,
        position: r.get(9)?,
        hole_cards: r.get(10)?,
        board_cards: r.get(11)?,
        timestamp_utc: r.get(12)?,
        net_bb: r.get(13)?,
        raw_text: r.get(14)?,
        status: r.get(15)?,
        error_text: r.get(16)?,
    })
}

fn utc_month_from_ts(ts_sec: i64) -> Option<String> {
    if ts_sec <= 0 {
        return None;
    }
    let days = ts_sec.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    Some(format!("{year:04}-{m:02}"))
}

fn mistake_row_month(payload_json: &str, timestamp_utc: i64) -> Option<String> {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(payload_json) {
        if let Some(m) = v
            .get("month")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| s.len() == 7 && s.as_bytes().get(4) == Some(&b'-'))
        {
            return Some(m.to_string());
        }
    }
    utc_month_from_ts(timestamp_utc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pd_bulochka_cabinet_test_{}_{}_{}",
                label,
                std::process::id(),
                n
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create test dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_rec(
        scope: &str,
        remote_id: &str,
        room_hid: &str,
        hero: &str,
        ts: i64,
        prob: f64,
    ) -> BulochkaCabinetMistakeRecord {
        BulochkaCabinetMistakeRecord {
            scope_key: scope.to_string(),
            remote_hand_id: remote_id.to_string(),
            room_hand_id: room_hid.to_string(),
            room: "888poker".to_string(),
            hero_nick: hero.to_string(),
            position: "BTN".to_string(),
            hole_cards: "AhKd".to_string(),
            board_cards: "As Kc 2d".to_string(),
            timestamp_utc: ts,
            net_bb: 12.5,
            worst_zone: "<10%".to_string(),
            primary_topic: "C-Bet Flop".to_string(),
            primary_street: "flop".to_string(),
            hero_dec_index: 2,
            min_hero_prob: prob,
            reviewed: false,
            starred: false,
            payload_json: "{\"decisions\":[]}".to_string(),
            raw_text: "PokerStars Hand #1001: Tournament #55".to_string(),
            dedup_key: 0xDEAD_BEEF_CAFE_0001u64,
            updated_at: 1_700_000_100,
        }
    }

    #[test]
    fn upsert_preserves_flags_and_raw_text_across_resync() {
        let dir = TestDir::new("preserve");
        let mut store = BulochkaCabinetStore::open_or_create(dir.path().join("cabinet.sqlite"))
            .expect("open store");

        store
            .save_cabinet_state_json("scopeA", "{\"synced_at\":123}")
            .expect("save state");
        assert_eq!(
            store.get_cabinet_state_json("scopeA").expect("get state"),
            Some("{\"synced_at\":123}".to_string())
        );

        let initial = sample_rec("scopeA", "h1", "999111", "HeroAlpha", 1_700_000_500, 0.04);
        let scope_b = sample_rec("scopeB", "h1", "999111", "Other", 1_700_000_500, 0.09);
        assert_eq!(
            store
                .upsert_cabinet_mistakes(&[initial.clone(), scope_b])
                .expect("upsert"),
            2
        );

        assert!(store
            .mark_cabinet_mistake("scopeA", "h1", Some(true), Some(true))
            .expect("mark"));

        // Resync without raw_text / cards / timestamps must preserve existing metadata and marks.
        let lighter = BulochkaCabinetMistakeRecord {
            scope_key: "scopeA".to_string(),
            remote_hand_id: "h1".to_string(),
            room_hand_id: String::new(),
            room: String::new(),
            hero_nick: String::new(),
            position: String::new(),
            hole_cards: String::new(),
            board_cards: String::new(),
            timestamp_utc: 0,
            net_bb: 0.0,
            worst_zone: "<10%".to_string(),
            primary_topic: String::new(),
            primary_street: "flop".to_string(),
            hero_dec_index: 2,
            min_hero_prob: 0.03,
            reviewed: false,
            starred: false,
            payload_json: "{\"decisions\":[1]}".to_string(),
            raw_text: String::new(),
            dedup_key: 0,
            updated_at: 1_700_000_999,
        };
        store
            .upsert_cabinet_mistakes(&[lighter])
            .expect("upsert lighter");

        let got = store
            .get_cabinet_mistake("scopeA", "h1")
            .expect("get")
            .expect("present");
        assert!(got.reviewed);
        assert!(got.starred);
        assert_eq!(got.raw_text, "PokerStars Hand #1001: Tournament #55");
        assert_eq!(got.hole_cards, "AhKd");
        assert_eq!(got.hero_nick, "HeroAlpha");
        assert_eq!(got.dedup_key, 0xDEAD_BEEF_CAFE_0001u64);
        assert_eq!(got.min_hero_prob, 0.03);
        assert_eq!(got.payload_json, "{\"decisions\":[1]}");

        // Scope isolation check.
        let (cnt_b, rows_b) = store
            .list_cabinet_mistakes("scopeB", None, None, None, None, false, false, 50, 0)
            .expect("list b");
        assert_eq!(cnt_b, 1);
        assert!(!rows_b[0].0.reviewed);
    }

    #[test]
    fn list_filters_sort_lookup_and_asks_work() {
        let dir = TestDir::new("filters");
        let mut store = BulochkaCabinetStore::open_or_create(dir.path().join("cabinet.sqlite"))
            .expect("open");
        let mut r1 = sample_rec("s1", "rh1", "111", "heroalpha", 1000, 0.05);
        r1.dedup_key = u64::MAX - 5; // tests high-bit u64 round-trip
        let mut r2 = sample_rec("s1", "rh2", "222", "HeroGG", 2000, 0.14);
        r2.worst_zone = "10-20%".to_string();
        r2.primary_street = "river".to_string();
        r2.primary_topic = "Bluff Catch".to_string();
        r2.dedup_key = 42;
        store
            .upsert_cabinet_mistakes(&[r1, r2])
            .expect("upsert two");

        store
            .upsert_cabinet_ask(&BulochkaCabinetAskRecord {
                ask_id: "ask_1".to_string(),
                scope_key: "s1".to_string(),
                remote_hand_id: "rh2".to_string(),
                eval_key: String::new(),
                dedup_key: 42,
                room_hand_id: "222".to_string(),
                hero_nick: "HeroGG".to_string(),
                thread_id: "thr_1".to_string(),
                model: "neon".to_string(),
                effort: "high".to_string(),
                prompt_text: "Why call?".to_string(),
                status: "done".to_string(),
                answer_md: "Good call".to_string(),
                answered_by: "neon".to_string(),
                price_credits: 1,
                error_text: String::new(),
                created_at: 2001,
                updated_at: 2002,
            })
            .expect("upsert ask");

        let (total, rows) = store
            .list_cabinet_mistakes("s1", Some("20"), None, None, None, false, false, 50, 0)
            .expect("list all mistakes");
        assert_eq!(total, 2);
        assert_eq!(rows[0].0.remote_hand_id, "rh2");
        assert!(rows[0].1); // has_ask == true
        assert_eq!(rows[1].0.remote_hand_id, "rh1");
        assert!(!rows[1].1);

        // Case-insensitive hero_nick filter
        let (nick_cnt, nick_rows) = store
            .list_cabinet_mistakes("s1", None, None, None, Some("HEROALPHA"), false, false, 50, 0)
            .expect("nick filter");
        assert_eq!(nick_cnt, 1);
        assert_eq!(nick_rows[0].0.dedup_key, u64::MAX - 5);

        // Dedup lookup with high-bit u64
        let by_dedup = store
            .find_cabinet_mistake_by_room_or_dedup("s1", None, Some(u64::MAX - 5), None)
            .expect("find")
            .expect("hit");
        assert_eq!(by_dedup.remote_hand_id, "rh1");

        // Asks lookup by ask_id and list
        let ask = store.get_cabinet_ask("ask_1").expect("ask").expect("some");
        assert_eq!(ask.answer_md, "Good call");
        assert_eq!(
            store
                .list_cabinet_asks("s1", "rh2")
                .expect("list asks")
                .len(),
            1
        );
    }

    #[test]
    fn global_study_sets_evals_marks_and_migration_markers_work() {
        let dir = TestDir::new("global_study");
        let mut store = BulochkaCabinetStore::open_or_create(dir.path().join("cabinet.sqlite"))
            .expect("open store");

        let k1 = compute_global_eval_key(0xABC0_1111_2222_3333, "1001", "Hero/One?", "dbA", 5, 10);
        let k2 = compute_global_eval_key(0, "2002", "Hero/One?", "dbA", 6, 10);
        let k3 = compute_global_eval_key(0, "", "", "D:\\db\\alpha.pddb", 7, 11);
        for k in [&k1, &k2, &k3] {
            assert!(k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b':'));
        }

        let e1 = BulochkaGlobalEvalRecord {
            eval_key: k1.clone(),
            dedup_key: 0xABC0_1111_2222_3333,
            room_hand_id: "1001".to_string(),
            room: "pokerstars".to_string(),
            hero_nick: "Hero/One?".to_string(),
            position: "BTN".to_string(),
            hole_cards: "Ah Kd".to_string(),
            board_cards: "As Kc 2d 7h 9s".to_string(),
            timestamp_utc: 1_700_001_000,
            net_bb: 14.2,
            source: "evaluate".to_string(),
            worst_zone: "<10%".to_string(),
            primary_topic: "River C-Bet".to_string(),
            primary_street: "river".to_string(),
            hero_dec_index: 3,
            min_hero_prob: 0.04,
            reviewed: false,
            starred: false,
            payload_json: "{\"source\":\"evaluate\",\"decisions\":[]}".to_string(),
            raw_text: "PokerStars Hand #1001: ...".to_string(),
            source_db_path: "d:\\db\\alpha.pddb".to_string(),
            source_hand_uid: 5,
            source_hero_pid: 10,
            updated_at: 1_700_002_000,
        };
        let mut e2 = e1.clone();
        e2.eval_key = k2.clone();
        e2.dedup_key = 0;
        e2.room_hand_id = "2002".to_string();
        e2.hero_nick = "SecondHero".to_string();
        e2.worst_zone = "ok".to_string();
        e2.min_hero_prob = 0.88;
        e2.updated_at = 1_700_002_100;

        assert_eq!(store.upsert_global_hand_evals(&[e1.clone(), e2]).unwrap(), 2);

        // Upserting lighter vychitka payload must NOT clobber evaluate payload or raw_text.
        let mut lighter_vy = e1.clone();
        lighter_vy.source = "vychitka".to_string();
        lighter_vy.payload_json = "{\"source\":\"vychitka\"}".to_string();
        lighter_vy.raw_text = String::new();
        lighter_vy.reviewed = true;
        store.upsert_global_hand_eval(&lighter_vy).unwrap();

        let got = store.get_global_hand_eval(&k1).unwrap().unwrap();
        assert_eq!(got.source, "evaluate");
        assert!(got.payload_json.contains("\"evaluate\""));
        assert_eq!(got.raw_text, "PokerStars Hand #1001: ...");
        assert!(got.reviewed);

        assert!(store
            .mark_global_hand_eval_by_dedup(0xABC0_1111_2222_3333, Some("hero/one?"), None, Some(true))
            .unwrap());
        let got_marked = store.get_global_hand_eval(&k1).unwrap().unwrap();
        assert!(got_marked.starred);

        let all_singles = store.list_global_single_eval_hands(None, 50).unwrap();
        assert_eq!(all_singles.len(), 2);
        let filtered_singles = store
            .list_global_single_eval_hands(Some(&["secondhero".to_string()]), 50)
            .unwrap();
        assert_eq!(filtered_singles.len(), 1);
        assert_eq!(filtered_singles[0].eval_key, k2);

        let dedup_hit = store
            .find_global_hand_eval_by_dedup(0xABC0_1111_2222_3333, Some("HERO/ONE?"), true)
            .unwrap()
            .unwrap();
        assert_eq!(dedup_hit.eval_key, k1);

        let set_rec = BulochkaStudySetRecord {
            set_id: "study_test_1".to_string(),
            name: "River CBet".to_string(),
            mode: "mistakes".to_string(),
            subject_label: "Hero/One?".to_string(),
            hero_player_id: 10,
            alias_id: None,
            focus_street: "river".to_string(),
            stat_id: "cbet_r".to_string(),
            remote_upload_id: "up_1".to_string(),
            status: "processing".to_string(),
            total_hands: 1,
            done_hands: 0,
            cached_hands: 0,
            failed_hands: 0,
            charged_hands: 0,
            error_text: String::new(),
            created_at: 100,
            updated_at: 100,
        };
        store.upsert_global_study_set(&set_rec, "d:\\db\\alpha.pddb").unwrap();
        store
            .replace_global_study_set_hands(
                "study_test_1",
                &[BulochkaGlobalStudySetHandRecord {
                    set_id: "study_test_1".to_string(),
                    ord: 0,
                    eval_key: k1.clone(),
                    hand_uid: 5,
                    hero_player_id: 10,
                    dedup_key: 0xABC0_1111_2222_3333,
                    room_hand_id: "1001".to_string(),
                    room: "pokerstars".to_string(),
                    hero_nick: "Hero/One?".to_string(),
                    position: "BTN".to_string(),
                    hole_cards: "Ah Kd".to_string(),
                    board_cards: "As Kc 2d 7h 9s".to_string(),
                    timestamp_utc: 1_700_001_000,
                    net_bb: 14.2,
                    raw_text: "PokerStars Hand #1001: ...".to_string(),
                    status: "pending".to_string(),
                    error_text: String::new(),
                }],
            )
            .unwrap();
        store
            .sync_global_study_sets_for_upload("up_1", "done", 1, 1, "")
            .unwrap();
        let (synced_set, src_db) = store.get_global_study_set("study_test_1").unwrap().unwrap();
        assert_eq!(synced_set.status, "done");
        assert_eq!(synced_set.done_hands, 1);
        assert_eq!(src_db, "d:\\db\\alpha.pddb");
        assert_eq!(store.list_global_study_set_hands("study_test_1").unwrap()[0].status, "done");
        assert!(store.get_global_study_set_hand_by_eval_key(&k1).unwrap().is_some());

        // Delete set preserves global_hand_evals
        assert!(store.delete_global_study_set("study_test_1").unwrap());
        assert!(store.get_global_study_set("study_test_1").unwrap().is_none());
        assert!(store.get_global_hand_eval(&k1).unwrap().is_some());

        // Migration tracking
        assert!(!store.is_legacy_study_db_migrated("d:\\db\\alpha.pddb").unwrap());
        store.mark_legacy_study_db_migrated("d:\\db\\alpha.pddb", 1, 2).unwrap();
        assert!(store.is_legacy_study_db_migrated("d:\\db\\alpha.pddb").unwrap());
    }

    #[test]
    fn study_folders_cloud_sync_and_legacy_cabinet_migration() {
        let dir = TestDir::new("cabinet_v5043");
        let db_path = dir.path().join("cabinet.sqlite");

        // Simulate a v5.0.42 cabinet DB lacking pay_key / folder / remote_updated_at_ms columns & sync tables
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE global_hand_evals (
                    eval_key TEXT PRIMARY KEY,
                    dedup_key INTEGER NOT NULL DEFAULT 0,
                    room_hand_id TEXT NOT NULL DEFAULT '',
                    room TEXT NOT NULL DEFAULT '',
                    hero_nick TEXT NOT NULL DEFAULT '',
                    position TEXT NOT NULL DEFAULT '',
                    hole_cards TEXT NOT NULL DEFAULT '',
                    board_cards TEXT NOT NULL DEFAULT '',
                    timestamp_utc INTEGER NOT NULL DEFAULT 0,
                    net_bb REAL NOT NULL DEFAULT 0.0,
                    source TEXT NOT NULL DEFAULT 'evaluate',
                    worst_zone TEXT NOT NULL DEFAULT 'ok',
                    primary_topic TEXT NOT NULL DEFAULT '',
                    primary_street TEXT NOT NULL DEFAULT '',
                    hero_dec_index INTEGER NOT NULL DEFAULT 0,
                    min_hero_prob REAL NOT NULL DEFAULT 1.0,
                    reviewed INTEGER NOT NULL DEFAULT 0,
                    starred INTEGER NOT NULL DEFAULT 0,
                    payload_json TEXT NOT NULL,
                    raw_text TEXT NOT NULL DEFAULT '',
                    source_db_path TEXT NOT NULL DEFAULT '',
                    source_hand_uid INTEGER NOT NULL DEFAULT 0,
                    source_hero_pid INTEGER NOT NULL DEFAULT 0,
                    updated_at INTEGER NOT NULL
                );
                CREATE TABLE global_study_sets (
                    set_id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    mode TEXT NOT NULL,
                    subject_label TEXT NOT NULL DEFAULT '',
                    hero_player_id INTEGER NOT NULL DEFAULT 0,
                    alias_id INTEGER,
                    focus_street TEXT NOT NULL DEFAULT '',
                    stat_id TEXT NOT NULL DEFAULT '',
                    remote_upload_id TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT 'running',
                    total_hands INTEGER NOT NULL DEFAULT 0,
                    done_hands INTEGER NOT NULL DEFAULT 0,
                    cached_hands INTEGER NOT NULL DEFAULT 0,
                    failed_hands INTEGER NOT NULL DEFAULT 0,
                    charged_hands INTEGER NOT NULL DEFAULT 0,
                    error_text TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    source_db_path TEXT NOT NULL DEFAULT ''
                );",
            )
            .unwrap();
        }

        let mut store = BulochkaCabinetStore::open_or_create(&db_path)
            .expect("upgrade legacy cabinet DB without idx errors");
        let k1 = compute_global_eval_key(777, "1001", "HeroOne", "db", 1, 1);
        store
            .upsert_global_hand_eval(&BulochkaGlobalEvalRecord {
                eval_key: k1.clone(),
                dedup_key: 777,
                room_hand_id: "1001".into(),
                room: "pokerstars".into(),
                hero_nick: "HeroOne".into(),
                position: "BTN".into(),
                hole_cards: "Ah Kd".into(),
                board_cards: "Ac 7d 2c".into(),
                timestamp_utc: 1_700_000_000,
                net_bb: 5.0,
                source: "evaluate".into(),
                worst_zone: "<10%".into(),
                primary_topic: "CBet".into(),
                primary_street: "flop".into(),
                hero_dec_index: 0,
                min_hero_prob: 0.05,
                reviewed: false,
                starred: false,
                payload_json: "{}".into(),
                raw_text: "PokerStars Hand #1001".into(),
                source_db_path: "a.pddb".into(),
                source_hand_uid: 1,
                source_hero_pid: 1,
                updated_at: 100,
            })
            .unwrap();
        assert!(store.set_global_eval_pay_key(&k1, "pay_abc_123", 1_700_000_123_000).unwrap());
        assert_eq!(
            store.get_global_eval_by_pay_key("pay_abc_123").unwrap().unwrap().eval_key,
            k1
        );
        assert_eq!(store.list_global_eval_pay_keys().unwrap().get("pay_abc_123").map(String::as_str), Some(k1.as_str()));

        store
            .upsert_global_study_set(
                &BulochkaStudySetRecord {
                    set_id: "s_1".into(),
                    name: "Set 1".into(),
                    mode: "sample".into(),
                    subject_label: "HeroOne".into(),
                    hero_player_id: 1,
                    alias_id: None,
                    focus_street: "flop".into(),
                    stat_id: "CBET_FLOP".into(),
                    remote_upload_id: "".into(),
                    status: "done".into(),
                    total_hands: 1,
                    done_hands: 1,
                    cached_hands: 0,
                    failed_hands: 0,
                    charged_hands: 1,
                    error_text: "".into(),
                    created_at: 10,
                    updated_at: 20,
                },
                "a.pddb",
            )
            .unwrap();
        assert!(store.create_study_folder("River / BluffCatch").unwrap());
        assert!(store.set_study_set_folder("s_1", "River / BluffCatch").unwrap());
        assert_eq!(
            store.list_study_set_folders_map().unwrap().get("s_1").map(String::as_str),
            Some("River/BluffCatch")
        );
        assert!(store.rename_study_folder("River", "Postflop/River").unwrap() >= 2);
        assert_eq!(
            store.list_study_set_folders_map().unwrap().get("s_1").map(String::as_str),
            Some("Postflop/River/BluffCatch")
        );
        assert!(store.delete_study_folder("Postflop").unwrap() >= 1);
        assert!(store.list_study_set_folders_map().unwrap().is_empty());

        assert!(store.set_study_set_remote_updated_at("s_1", 999_000).unwrap());
        assert_eq!(store.list_study_set_remote_timestamps().unwrap().get("s_1").copied(), Some(999_000));
        store.set_cloud_sync_value("scopeX", "evals_since", "1700000000000").unwrap();
        assert_eq!(
            store.get_cloud_sync_value("scopeX", "evals_since").unwrap().as_deref(),
            Some("1700000000000")
        );

        // Verify SQL LIKE wildcard characters (`_` and `%`) in study folder names do not match sibling folders
        assert!(store.create_study_folder("a_b/sub").unwrap());
        assert!(store.create_study_folder("axb/sub").unwrap());
        assert!(store.create_study_folder("100%/sub").unwrap());
        assert!(store.create_study_folder("1000/sub").unwrap());
        store.rename_study_folder("a_b", "a_b_renamed").unwrap();
        store.delete_study_folder("100%").unwrap();
        let remaining = store.list_study_folders().unwrap();
        assert!(remaining.contains(&"a_b_renamed/sub".to_string()));
        assert!(remaining.contains(&"axb/sub".to_string()));
        assert!(!remaining.contains(&"100%/sub".to_string()));
        assert!(remaining.contains(&"1000/sub".to_string()));
    }

    #[test]
    fn v5083_cabinet_asks_migration_cross_hand_link_and_presence() {
        let dir = TestDir::new("ask_migrate_link");
        let path = dir.path().join("bulochka_cabinet.sqlite");

        // 1. Seed a legacy v5.0.82 cabinet_asks table without eval_key/dedup_key/room_hand_id
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE cabinet_asks (
                    ask_id          TEXT PRIMARY KEY,
                    scope_key       TEXT NOT NULL,
                    remote_hand_id  TEXT NOT NULL,
                    hero_nick       TEXT NOT NULL DEFAULT '',
                    thread_id       TEXT NOT NULL DEFAULT '',
                    model           TEXT NOT NULL DEFAULT 'neon',
                    effort          TEXT NOT NULL DEFAULT 'high',
                    prompt_text     TEXT NOT NULL,
                    status          TEXT NOT NULL,
                    answer_md       TEXT NOT NULL DEFAULT '',
                    answered_by     TEXT NOT NULL DEFAULT '',
                    price_credits   INTEGER NOT NULL DEFAULT 1,
                    error_text      TEXT NOT NULL DEFAULT '',
                    created_at      INTEGER NOT NULL,
                    updated_at      INTEGER NOT NULL
                );
                INSERT INTO cabinet_asks (
                    ask_id, scope_key, remote_hand_id, hero_nick, thread_id,
                    model, effort, prompt_text, status, answer_md, answered_by,
                    price_credits, error_text, created_at, updated_at
                ) VALUES (
                    'legacy_a1', 's1', 'rh_leg', 'HeroAlpha', 'th_leg',
                    'neon', 'high', 'Old question', 'done', 'Old answer', 'Булочка',
                    1, '', 100, 101
                );",
            )
            .unwrap();
        }

        // 2. Open with v5.0.83 -> columns & indexes auto-migrate without losing legacy rows
        let store = BulochkaCabinetStore::open_or_create(&path).unwrap();
        let leg = store.get_cabinet_ask("legacy_a1").unwrap().expect("legacy ask preserved");
        assert_eq!(leg.eval_key, "");
        assert_eq!(leg.dedup_key, 0);
        assert_eq!(leg.room_hand_id, "");

        // 3. Verify ON CONFLICT preserves linkage keys and terminal status when a partial update arrives
        let ek = compute_global_eval_key(u64::MAX - 9, "TM99887766", "HeroAlpha", "dbA", 1, 10);
        store
            .upsert_cabinet_ask(&BulochkaCabinetAskRecord {
                ask_id: "ask_u1".into(),
                scope_key: "global_study".into(),
                remote_hand_id: ek.clone(),
                eval_key: ek.clone(),
                dedup_key: u64::MAX - 9,
                room_hand_id: "#TM99887766".into(),
                hero_nick: "HeroAlpha".into(),
                thread_id: "th_shared".into(),
                model: "neon".into(),
                effort: "high".into(),
                prompt_text: "Cbet flop?".into(),
                status: "done".into(),
                answer_md: "Check back.".into(),
                answered_by: "neon".into(),
                price_credits: 1,
                error_text: "".into(),
                created_at: 200,
                updated_at: 205,
            })
            .unwrap();
        store
            .upsert_cabinet_ask(&BulochkaCabinetAskRecord {
                ask_id: "ask_u1".into(),
                scope_key: "s1".into(),
                remote_hand_id: "cab_123".into(),
                eval_key: String::new(),
                dedup_key: 0,
                room_hand_id: String::new(),
                hero_nick: String::new(),
                thread_id: String::new(),
                model: "neon".into(),
                effort: "high".into(),
                prompt_text: "Cbet flop?".into(),
                status: "running".into(),
                answer_md: String::new(),
                answered_by: String::new(),
                price_credits: 1,
                error_text: "stale".into(),
                created_at: 200,
                updated_at: 199,
            })
            .unwrap();
        let after_partial = store.get_cabinet_ask("ask_u1").unwrap().unwrap();
        assert_eq!(after_partial.eval_key, ek);
        assert_eq!(after_partial.dedup_key, u64::MAX - 9);
        assert_eq!(after_partial.room_hand_id, "TM99887766");
        assert_eq!(after_partial.hero_nick, "HeroAlpha");
        assert_eq!(after_partial.status, "done");
        assert_eq!(after_partial.answer_md, "Check back.");
        assert_eq!(after_partial.updated_at, 205);

        // 4. Add an unattributed cloud ask sharing room_hand_id + another hero's ask + error ask
        store
            .upsert_cabinet_ask(&BulochkaCabinetAskRecord {
                ask_id: "ask_cloud_anon".into(),
                scope_key: "global_study".into(),
                remote_hand_id: "cloud_999".into(),
                eval_key: String::new(),
                dedup_key: 0,
                room_hand_id: "tm99887766".into(),
                hero_nick: String::new(),
                thread_id: "th_cloud".into(),
                model: "neon".into(),
                effort: "high".into(),
                prompt_text: "Cloud follow".into(),
                status: "done".into(),
                answer_md: "Cloud answer".into(),
                answered_by: "neon".into(),
                price_credits: 1,
                error_text: "".into(),
                created_at: 210,
                updated_at: 211,
            })
            .unwrap();
        store
            .upsert_cabinet_ask(&BulochkaCabinetAskRecord {
                ask_id: "ask_villain".into(),
                scope_key: "global_study".into(),
                remote_hand_id: "rh_vill".into(),
                eval_key: "ek_vill".into(),
                dedup_key: u64::MAX - 9,
                room_hand_id: "TM99887766".into(),
                hero_nick: "VillainSeat".into(),
                thread_id: "th_v".into(),
                model: "neon".into(),
                effort: "high".into(),
                prompt_text: "Villain?".into(),
                status: "done".into(),
                answer_md: "Villain only".into(),
                answered_by: "neon".into(),
                price_credits: 1,
                error_text: "".into(),
                created_at: 220,
                updated_at: 221,
            })
            .unwrap();
        store
            .upsert_cabinet_ask(&BulochkaCabinetAskRecord {
                ask_id: "ask_err_only".into(),
                scope_key: "global_study".into(),
                remote_hand_id: "ek_err".into(),
                eval_key: "ek_err".into(),
                dedup_key: 777_777,
                room_hand_id: "RM777777".into(),
                hero_nick: "HeroAlpha".into(),
                thread_id: "".into(),
                model: "neon".into(),
                effort: "high".into(),
                prompt_text: "Err".into(),
                status: "error".into(),
                answer_md: "".into(),
                answered_by: "".into(),
                price_credits: 0,
                error_text: "timeout".into(),
                created_at: 230,
                updated_at: 231,
            })
            .unwrap();

        // Cross-view lookup for HeroAlpha with allow_hero_alias=true matches ask_u1 + ask_cloud_anon, EXCLUDES VillainSeat!
        let found = store
            .list_asks_for_hand_strict(
                Some("s1"),
                Some("nonexistent_local_cab"),
                Some(&ek),
                &[u64::MAX - 9],
                Some("#TM99887766"),
                Some("heroalpha"),
                true,
                &["VillainSeat".to_string()],
            )
            .unwrap();
        let ids: Vec<&str> = found.iter().map(|a| a.ask_id.as_str()).collect();
        assert_eq!(ids, vec!["ask_u1", "ask_cloud_anon"]);

        // Strict Villain lookup MUST NOT receive ask_cloud_anon (empty hero_nick) or ask_u1!
        let villain_found = store
            .list_asks_for_hand_strict(
                Some("s1"),
                Some("nonexistent_local_cab"),
                Some(&ek),
                &[u64::MAX - 9],
                Some("#TM99887766"),
                Some("OtherOpp"),
                false,
                &["HeroAlpha".to_string()],
            )
            .unwrap();
        assert!(villain_found.is_empty(), "empty/Hero ask must never leak onto Villain");

        // Thread lookup returns linked ask_u1
        let thr_hit = store.find_ask_by_thread_id("th_shared").unwrap().unwrap();
        assert_eq!(thr_hit.ask_id, "ask_u1");

        // Presence excludes status == 'error' and matches valid asks across eval_key / dedup_key / room_hand_id
        let presence = store.load_ask_presence().unwrap();
        assert!(presence.matches_hand_strict(None, Some(&ek), &[], None, Some("heroalpha"), true, &[]));
        assert!(presence.matches_hand_strict(None, None, &[u64::MAX - 9], None, Some("heroalpha"), true, &[]));
        assert!(presence.matches_hand_strict(None, None, &[], Some("#TM99887766"), Some("heroalpha"), true, &[]));
        assert!(!presence.matches_hand_strict(None, None, &[], Some("#TM99887766"), Some("OtherOpp"), false, &[]));
        assert!(!presence.matches_hand(None, Some("ek_err"), &[777_777], Some("RM777777")));

        // Verify find_hand_link_by_room_hand_id against global_hand_evals
        store
            .upsert_global_hand_eval(&BulochkaGlobalEvalRecord {
                eval_key: ek.clone(),
                dedup_key: u64::MAX - 9,
                room_hand_id: "TM99887766".into(),
                room: "GGPoker".into(),
                hero_nick: "HeroAlpha".into(),
                position: "BTN".into(),
                hole_cards: "As Kh".into(),
                board_cards: "".into(),
                timestamp_utc: 1000,
                net_bb: 1.5,
                source: "evaluate".into(),
                worst_zone: "ok".into(),
                primary_topic: "RFI".into(),
                primary_street: "preflop".into(),
                hero_dec_index: 0,
                min_hero_prob: 0.9,
                reviewed: false,
                starred: false,
                payload_json: "{}".into(),
                raw_text: "raw".into(),
                source_db_path: "dbA".into(),
                source_hand_uid: 1,
                source_hero_pid: 10,
                updated_at: 1001,
            })
            .unwrap();
        let link = store
            .find_hand_link_by_room_hand_id("#tm99887766", Some("heroalpha"))
            .unwrap()
            .expect("global eval room_hand_id match");
        assert_eq!(link.0, ek);
        assert_eq!(link.1, u64::MAX - 9);
    }
}
