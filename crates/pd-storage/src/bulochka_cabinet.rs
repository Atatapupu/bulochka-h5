//! Global SQLite WAL store for Bulochka.gg Vychitka cabinet state, synced mistakes,
//! hand histories, and Ask Bulochka discussions.
//!
//! Stored once per desktop installation (`bulochka_cabinet.sqlite` next to `config.sqlite`)
//! so switching between `.pddb` hand databases, selecting any opponent in the top bar, or
//! opening the desktop app with no database loaded still shows the user's cabinet state.

use crate::error::{now_unix_secs, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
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

/// Global Ask Bulochka discussion item bound to `(scope_key, remote_hand_id)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BulochkaCabinetAskRecord {
    pub ask_id: String,
    pub scope_key: String,
    pub remote_hand_id: String,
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

/// Global SQLite WAL store backing database-independent Vychitka Cabinet state.
pub struct BulochkaCabinetStore {
    path: PathBuf,
    conn: Connection,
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
        if recs.is_empty() {
            return Ok(0);
        }
        let now = now_unix_secs();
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
                    reviewed = CASE WHEN excluded.reviewed != 0 THEN 1 ELSE cabinet_mistakes.reviewed END,
                    starred = CASE WHEN excluded.starred != 0 THEN 1 ELSE cabinet_mistakes.starred END,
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
                ])?;
            }
        }
        tx.commit()?;
        Ok(recs.len())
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

        match zone {
            Some("10") | Some("<10%") => {
                conds.push("m.worst_zone = '<10%'".to_string());
            }
            Some("10-20") | Some("10-20%") => {
                conds.push("m.worst_zone = '10-20%'".to_string());
            }
            Some("20") | Some("<20%") | Some("mistakes") => {
                conds.push("m.worst_zone IN ('<10%', '10-20%')".to_string());
            }
            Some("all") | None => {}
            Some(other) => {
                conds.push(format!("m.worst_zone = ?{}", vals.len() + 1));
                vals.push(rusqlite::types::Value::Text(other.to_string()));
            }
        }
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
        self.conn.execute(
            "INSERT INTO cabinet_asks (
                ask_id, scope_key, remote_hand_id, hero_nick, thread_id,
                model, effort, prompt_text, status, answer_md, answered_by,
                price_credits, error_text, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(ask_id) DO UPDATE SET
                thread_id = CASE WHEN excluded.thread_id != '' THEN excluded.thread_id ELSE cabinet_asks.thread_id END,
                status = excluded.status,
                answer_md = CASE WHEN excluded.answer_md != '' THEN excluded.answer_md ELSE cabinet_asks.answer_md END,
                answered_by = CASE WHEN excluded.answered_by != '' THEN excluded.answered_by ELSE cabinet_asks.answered_by END,
                price_credits = excluded.price_credits,
                error_text = excluded.error_text,
                updated_at = excluded.updated_at",
            params![
                rec.ask_id,
                rec.scope_key,
                rec.remote_hand_id,
                rec.hero_nick,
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

    pub fn list_cabinet_asks(
        &self,
        scope_key: &str,
        remote_hand_id: &str,
    ) -> Result<Vec<BulochkaCabinetAskRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT ask_id, scope_key, remote_hand_id, hero_nick, thread_id,
                    model, effort, prompt_text, status, answer_md, answered_by,
                    price_credits, error_text, created_at, updated_at
             FROM cabinet_asks
             WHERE scope_key = ?1 AND remote_hand_id = ?2
             ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![scope_key, remote_hand_id], map_cabinet_ask_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_cabinet_ask(&self, ask_id: &str) -> Result<Option<BulochkaCabinetAskRecord>> {
        self.conn
            .query_row(
                "SELECT ask_id, scope_key, remote_hand_id, hero_nick, thread_id,
                        model, effort, prompt_text, status, answer_md, answered_by,
                        price_credits, error_text, created_at, updated_at
                 FROM cabinet_asks
                 WHERE ask_id = ?1",
                params![ask_id],
                map_cabinet_ask_row,
            )
            .optional()
            .map_err(Into::into)
    }
}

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
        hero_nick: r.get(3)?,
        thread_id: r.get(4)?,
        model: r.get(5)?,
        effort: r.get(6)?,
        prompt_text: r.get(7)?,
        status: r.get(8)?,
        answer_md: r.get(9)?,
        answered_by: r.get(10)?,
        price_credits: r.get::<_, i64>(11)?.max(0) as u32,
        error_text: r.get(12)?,
        created_at: r.get(13)?,
        updated_at: r.get(14)?,
    })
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

        let initial = sample_rec("scopeA", "h1", "999111", "Tyler888", 1_700_000_500, 0.04);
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
        assert_eq!(got.hero_nick, "Tyler888");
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
        let mut r1 = sample_rec("s1", "rh1", "111", "tyler", 1000, 0.05);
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
            .list_cabinet_mistakes("s1", None, None, None, Some("TYLER"), false, false, 50, 0)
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
}
