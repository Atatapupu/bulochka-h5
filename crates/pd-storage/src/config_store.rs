use crate::error::{now_unix_secs, Result, StorageError};
use crate::meta::{AliasRecord, PopupRecord};
use crate::segment::{compress_block, decompress_block, ZSTD_COMPRESSION_LEVEL};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Lightweight metadata summary for a popup stored in [`GlobalConfigStore`] (without decompressing JSON).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PopupSummaryRecord {
    pub popup_id: i64,
    pub name: String,
    pub source: String,
    pub layout_uncomp_len: u64,
    pub layout_comp_len: u64,
    pub theme_json: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Stored popup metadata plus raw zstd-compressed `layout_json_zst` BLOB (for zero-decompression server caching).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompressedPopupRow {
    pub popup_id: i64,
    pub name: String,
    pub source: String,
    pub layout_json_zst: Vec<u8>,
    pub layout_uncomp_len: usize,
    pub theme_json: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Shared custom stat definition stored in [`GlobalConfigStore`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CustomStatRecord {
    pub stat_id: String,
    pub name: String,
    pub category: String,
    pub spec_json: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Shared research script preset stored in [`GlobalConfigStore`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScriptPresetRecord {
    pub preset_id: i64,
    pub name: String,
    pub kind: String,
    pub script_path: String,
    pub params_json: String,
    pub description: String,
    #[serde(default)]
    pub folder: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Normalize a nested folder path (e.g. `" Postflop\\River / Overbets "` -> `"Postflop/River/Overbets"`).
/// Root folder is `""`. Drops empty segments, `"."`, and `".."`.
pub fn normalize_folder_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        let t = seg.trim();
        if t.is_empty() || t == "." || t == ".." {
            continue;
        }
        parts.push(t);
        if parts.len() >= 10 {
            break;
        }
    }
    let joined = parts.join("/");
    if joined.len() <= 240 {
        joined
    } else {
        let mut out = String::new();
        for ch in joined.chars() {
            if out.len() + ch.len_utf8() > 240 {
                break;
            }
            out.push(ch);
        }
        out.trim_end_matches('/').to_string()
    }
}

/// Return all ancestor folder paths including `norm` itself (e.g. `"A/B/C"` -> `["A", "A/B", "A/B/C"]`).
pub fn folder_ancestors(norm: &str) -> Vec<String> {
    if norm.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut acc = String::new();
    for seg in norm.split('/') {
        if seg.is_empty() {
            continue;
        }
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(seg);
        out.push(acc.clone());
    }
    out
}

/// Parent folder path (`"A/B/C"` -> `"A/B"`, `"A"` -> `""`, `""` -> `""`).
pub fn parent_folder(norm: &str) -> String {
    match norm.rsplit_once('/') {
        Some((p, _)) => p.to_string(),
        None => String::new(),
    }
}

/// Remap a folder path if it equals `old_prefix` or is a descendant of `old_prefix`.
pub fn remap_folder_prefix(current: &str, old_prefix: &str, new_prefix: &str) -> Option<String> {
    if old_prefix.is_empty() {
        return None;
    }
    if current == old_prefix {
        return Some(new_prefix.to_string());
    }
    if let Some(rest) = current.strip_prefix(old_prefix) {
        if let Some(suffix) = rest.strip_prefix('/') {
            return Some(if new_prefix.is_empty() {
                suffix.to_string()
            } else {
                format!("{new_prefix}/{suffix}")
            });
        }
    }
    None
}

pub const SETTING_H2N_CONFIG_DIR: &str = "h2n_config_dir";
pub const SETTING_LAST_DB_PATH: &str = "last_db_path";
pub const SETTING_RECENT_DBS: &str = "recent_dbs";
pub const SETTING_SIZING_BUCKETS: &str = "sizing_buckets_json";
pub const SETTING_UI_LANGUAGE: &str = "ui_language";
pub const SETTING_UI_THEME: &str = "ui_theme";
pub const SETTING_UI_PREFS: &str = "ui_prefs_json";
pub const SETTING_BULOCHKA_API_KEY: &str = "bulochka_api_key";
pub const SETTING_BULOCHKA_INSTALL_ID: &str = "bulochka_install_id";
pub const SETTING_BULOCHKA_ASK_MODEL: &str = "bulochka_ask_model";
pub const SETTING_BULOCHKA_ASK_EFFORT: &str = "bulochka_ask_effort";
pub const SETTING_BULOCHKA_SHOW_PROMO: &str = "bulochka_show_promo";
pub const SETTING_BULOCHKA_BASE_URL: &str = "bulochka_base_url";
pub const SETTING_LAST_SUBJECT_BY_DB: &str = "last_subject_by_db_json";
pub const SETTING_DB_SUMMARIES_CACHE: &str = "db_summaries_cache_json";
pub const SETTING_IMPORT_RENAME_HERO_ENABLED: &str = "import_rename_hero_enabled";
pub const SETTING_IMPORT_RENAME_HERO_NICK: &str = "import_rename_hero_nick";
pub const SETTING_HERO_NICK_PRESETS: &str = "hero_nick_presets_json";
pub const SETTING_RESEARCH_PRESET_FOLDERS: &str = "research_preset_folders_json";
pub const SETTING_RESEARCH_SPOT_FOLDERS: &str = "research_spot_folders_json";
pub const SETTING_ALIAS_FOLDERS: &str = "alias_folders_json";
pub const SETTING_AUTO_IMPORT_CONFIG: &str = "auto_import_config_json";
pub const SETTING_AUTO_IMPORT_SEEN: &str = "auto_import_seen_json";

/// Default shared global config database path (`%LOCALAPPDATA%\Hand2Note 5\config.sqlite` on Windows).
pub fn default_global_config_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local)
                .join("Hand2Note 5")
                .join("config.sqlite");
        }
        if let Some(roaming) = std::env::var_os("APPDATA") {
            return PathBuf::from(roaming)
                .join("Hand2Note 5")
                .join("config.sqlite");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("hand2note5").join("config.sqlite");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("hand2note5")
                .join("config.sqlite");
        }
    }
    PathBuf::from("Hand2Note5_config.sqlite")
}

/// Default isolated config database path for `Bulochka-h5 Offline`
/// (`%LOCALAPPDATA%\Bulochka-h5 Offline\config.sqlite` on Windows).
pub fn default_offline_config_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local)
                .join("Bulochka-h5 Offline")
                .join("config.sqlite");
        }
        if let Some(roaming) = std::env::var_os("APPDATA") {
            return PathBuf::from(roaming)
                .join("Bulochka-h5 Offline")
                .join("config.sqlite");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg)
                .join("bulochka-h5-offline")
                .join("config.sqlite");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("bulochka-h5-offline")
                .join("config.sqlite");
        }
    }
    PathBuf::from("BulochkaH5Offline_config.sqlite")
}

const CONFIG_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS popups (
    popup_id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name              TEXT NOT NULL UNIQUE,
    source            TEXT NOT NULL,
    layout_json_zst   BLOB NOT NULL,
    layout_uncomp_len INTEGER NOT NULL,
    theme_json        TEXT NOT NULL,
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cfg_popups_updated ON popups(updated_at DESC, name ASC);

CREATE TABLE IF NOT EXISTS custom_stats (
    stat_id    TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    category   TEXT NOT NULL DEFAULT 'custom',
    spec_json  TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cfg_custom_stats_category ON custom_stats(category, name);

CREATE TABLE IF NOT EXISTS settings (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS script_presets (
    preset_id   INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL UNIQUE,
    kind        TEXT NOT NULL,
    script_path TEXT NOT NULL,
    params_json TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    folder      TEXT NOT NULL DEFAULT '',
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cfg_script_presets_kind ON script_presets(kind, name);

CREATE TABLE IF NOT EXISTS aliases (
    alias_id     INTEGER PRIMARY KEY AUTOINCREMENT,
    name         TEXT NOT NULL UNIQUE,
    members_json TEXT NOT NULL,
    folder       TEXT NOT NULL DEFAULT '',
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cfg_aliases_name ON aliases(name);
"#;

/// Standalone lightweight SQLite WAL store shared across all `.pddb` hand databases.
///
/// Keeps popups (zstd-compressed `layout_json_zst` BLOB), custom stats, user settings
/// (`h2n_config_dir`, `last_db_path`, `recent_dbs`), and script presets completely separate
/// from `.pddb` so hand databases contain zero popup duplication.
///
/// Never auto-seeds any default/fake popups.
pub struct GlobalConfigStore {
    path: PathBuf,
    conn: Connection,
    has_alias_folder_col: bool,
}

fn table_has_column(conn: &Connection, table: &str, col: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .collect();
    Ok(cols.iter().any(|c| c == col))
}

impl GlobalConfigStore {
    /// Open or initialize the shared config store at `path` (creating parent directories if needed).
    /// Zero popups are auto-seeded.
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
        conn.execute_batch(CONFIG_SCHEMA_SQL)?;
        // Safe migration for existing config.sqlite databases created before v5.0.26
        if !table_has_column(&conn, "script_presets", "folder")? {
            conn.execute(
                "ALTER TABLE script_presets ADD COLUMN folder TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        // Safe migration for existing config.sqlite databases created before v5.0.91
        let mut has_alias_folder_col = table_has_column(&conn, "aliases", "folder")?;
        if !has_alias_folder_col {
            conn.execute(
                "ALTER TABLE aliases ADD COLUMN folder TEXT NOT NULL DEFAULT ''",
                [],
            )?;
            has_alias_folder_col = true;
        }
        Ok(Self {
            path,
            conn,
            has_alias_folder_col,
        })
    }

    /// Open or initialize the shared config store at [`default_global_config_path`].
    pub fn open_default() -> Result<Self> {
        Self::open_or_create(default_global_config_path())
    }

    /// Open an existing shared config store read-only (`Ok(None)` if file does not exist).
    /// Performs zero schema writes or file creation, making it safe inside FFI read calls.
    pub fn open_readonly_if_exists(path: impl AsRef<Path>) -> Result<Option<Self>> {
        let path = path.as_ref().to_path_buf();
        if !path.is_file() {
            return Ok(None);
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags)?;
        conn.busy_timeout(std::time::Duration::from_millis(5_000))?;
        let has_alias_folder_col = table_has_column(&conn, "aliases", "folder").unwrap_or(false);
        Ok(Some(Self {
            path,
            conn,
            has_alias_folder_col,
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn sqlite_journal_mode(&self) -> Result<String> {
        let mode: String = self
            .conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
        Ok(mode)
    }

    /// Returns SQLite's per-connection change counter (`PRAGMA data_version`), which advances
    /// whenever another process or connection (e.g. offline `pokerdesk.dll`) commits to `config.sqlite`.
    pub fn data_version(&self) -> Result<i64> {
        let ver: i64 = self
            .conn
            .query_row("PRAGMA data_version;", [], |r| r.get(0))?;
        Ok(ver)
    }

    pub fn disk_bytes(&self) -> u64 {
        let mut total = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        let wal = PathBuf::from(format!("{}-wal", self.path.display()));
        total += fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        total
    }

    // -------------------------------------------------------------------------
    // Shared Popups CRUD (zstd-compressed layout_json_zst BLOB)
    // -------------------------------------------------------------------------

    pub fn create_popup(
        &mut self,
        name: &str,
        source: &str,
        layout_json: &str,
        theme_json: &str,
    ) -> Result<PopupRecord> {
        let now = now_unix_secs();
        let compressed = compress_block(layout_json.as_bytes(), ZSTD_COMPRESSION_LEVEL)?;
        let uncomp_len = layout_json.len() as i64;
        self.conn.execute(
            "INSERT INTO popups (
                name, source, layout_json_zst, layout_uncomp_len, theme_json, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![name, source, compressed, uncomp_len, theme_json, now, now],
        )?;
        let id = self.conn.last_insert_rowid();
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
        let compressed = compress_block(layout_json.as_bytes(), ZSTD_COMPRESSION_LEVEL)?;
        let uncomp_len = layout_json.len() as i64;
        self.conn.execute(
            "INSERT INTO popups (
                name, source, layout_json_zst, layout_uncomp_len, theme_json, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(name) DO UPDATE SET
                 source = excluded.source,
                 layout_json_zst = excluded.layout_json_zst,
                 layout_uncomp_len = excluded.layout_uncomp_len,
                 theme_json = excluded.theme_json,
                 updated_at = excluded.updated_at",
            params![name, source, compressed, uncomp_len, theme_json, now, now],
        )?;
        self.get_popup_by_name(name)?
            .ok_or_else(|| StorageError::NotFound(format!("popup '{name}'")))
    }

    pub fn update_popup_by_id(
        &mut self,
        popup_id: i64,
        name: &str,
        source: &str,
        layout_json: &str,
        theme_json: &str,
    ) -> Result<Option<PopupRecord>> {
        let now = now_unix_secs();
        let compressed = compress_block(layout_json.as_bytes(), ZSTD_COMPRESSION_LEVEL)?;
        let uncomp_len = layout_json.len() as i64;
        let changed = self.conn.execute(
            "UPDATE popups SET
                name = ?1,
                source = ?2,
                layout_json_zst = ?3,
                layout_uncomp_len = ?4,
                theme_json = ?5,
                updated_at = ?6
             WHERE popup_id = ?7",
            params![
                name,
                source,
                compressed,
                uncomp_len,
                theme_json,
                now,
                popup_id
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        self.get_popup(popup_id)
    }

    pub fn get_popup(&self, popup_id: i64) -> Result<Option<PopupRecord>> {
        let row_opt = self
            .conn
            .query_row(
                "SELECT popup_id, name, source, layout_json_zst, layout_uncomp_len,
                        theme_json, created_at, updated_at
                 FROM popups WHERE popup_id = ?1",
                params![popup_id],
                extract_compressed_popup_row,
            )
            .optional()?;
        row_opt.map(|r| decode_compressed_popup(r, &self.path)).transpose()
    }

    /// Return the stored zstd-compressed popup layout BLOB without decompressing it
    /// (zero 12+ MB JSON decode/re-encode overhead on cached server endpoints).
    pub fn get_popup_raw_compressed(&self, popup_id: i64) -> Result<Option<CompressedPopupRow>> {
        let row_opt = self
            .conn
            .query_row(
                "SELECT popup_id, name, source, layout_json_zst, layout_uncomp_len,
                        theme_json, created_at, updated_at
                 FROM popups WHERE popup_id = ?1",
                params![popup_id],
                extract_compressed_popup_row,
            )
            .optional()?;
        Ok(row_opt.map(|r| CompressedPopupRow {
            popup_id: r.popup_id,
            name: r.name,
            source: r.source,
            layout_json_zst: r.layout_json_zst,
            layout_uncomp_len: r.layout_uncomp_len.max(0) as usize,
            theme_json: r.theme_json,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }))
    }

    /// Fast metadata-only timestamp check for cache validation (avoids decompressing 12+ MB `layout_json_zst`!).
    pub fn get_popup_updated_at(&self, popup_id: i64) -> Result<Option<i64>> {
        let ts: Option<i64> = self
            .conn
            .query_row(
                "SELECT updated_at FROM popups WHERE popup_id = ?1",
                params![popup_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(ts)
    }

    pub fn get_popup_by_name(&self, name: &str) -> Result<Option<PopupRecord>> {
        let row_opt = self
            .conn
            .query_row(
                "SELECT popup_id, name, source, layout_json_zst, layout_uncomp_len,
                        theme_json, created_at, updated_at
                 FROM popups WHERE name = ?1",
                params![name],
                extract_compressed_popup_row,
            )
            .optional()?;
        row_opt.map(|r| decode_compressed_popup(r, &self.path)).transpose()
    }

    pub fn list_popups(&self) -> Result<Vec<PopupRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT popup_id, name, source, layout_json_zst, layout_uncomp_len,
                    theme_json, created_at, updated_at
             FROM popups ORDER BY updated_at DESC, name ASC",
        )?;
        let rows = stmt.query_map([], extract_compressed_popup_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(decode_compressed_popup(r?, &self.path)?);
        }
        Ok(out)
    }

    /// Fast O(P) listing of popup metadata without decompressing any `layout_json_zst` blobs.
    pub fn list_popup_summaries(&self) -> Result<Vec<PopupSummaryRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT popup_id, name, source, layout_uncomp_len, LENGTH(layout_json_zst),
                    theme_json, created_at, updated_at
             FROM popups ORDER BY updated_at DESC, name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PopupSummaryRecord {
                popup_id: r.get(0)?,
                name: r.get(1)?,
                source: r.get(2)?,
                layout_uncomp_len: r.get::<_, i64>(3)?.max(0) as u64,
                layout_comp_len: r.get::<_, i64>(4)?.max(0) as u64,
                theme_json: r.get(5)?,
                created_at: r.get(6)?,
                updated_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn count_popups(&self) -> Result<u64> {
        let c: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM popups", [], |r| r.get(0))?;
        Ok(c.max(0) as u64)
    }

    pub fn update_popup(
        &mut self,
        popup_id: i64,
        name: &str,
        source: &str,
        layout_json: &str,
        theme_json: &str,
    ) -> Result<bool> {
        let now = now_unix_secs();
        let compressed = compress_block(layout_json.as_bytes(), ZSTD_COMPRESSION_LEVEL)?;
        let uncomp_len = layout_json.len() as i64;
        let changed = self.conn.execute(
            "UPDATE popups
             SET name = ?1, source = ?2, layout_json_zst = ?3, layout_uncomp_len = ?4,
                 theme_json = ?5, updated_at = ?6
             WHERE popup_id = ?7",
            params![name, source, compressed, uncomp_len, theme_json, now, popup_id],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_popup(&mut self, popup_id: i64) -> Result<bool> {
        let changed = self
            .conn
            .execute("DELETE FROM popups WHERE popup_id = ?1", params![popup_id])?;
        Ok(changed > 0)
    }

    // -------------------------------------------------------------------------
    // Shared Custom Stats CRUD
    // -------------------------------------------------------------------------

    pub fn upsert_custom_stat(
        &mut self,
        stat_id: &str,
        name: &str,
        category: &str,
        spec_json: &str,
    ) -> Result<CustomStatRecord> {
        let now = now_unix_secs();
        self.conn.execute(
            "INSERT INTO custom_stats (stat_id, name, category, spec_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(stat_id) DO UPDATE SET
                 name = excluded.name,
                 category = excluded.category,
                 spec_json = excluded.spec_json,
                 updated_at = excluded.updated_at",
            params![stat_id, name, category, spec_json, now, now],
        )?;
        self.get_custom_stat(stat_id)?
            .ok_or_else(|| StorageError::NotFound(format!("custom_stat '{stat_id}'")))
    }

    pub fn get_custom_stat(&self, stat_id: &str) -> Result<Option<CustomStatRecord>> {
        self.conn
            .query_row(
                "SELECT stat_id, name, category, spec_json, created_at, updated_at
                 FROM custom_stats WHERE stat_id = ?1",
                params![stat_id],
                map_custom_stat_row,
            )
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn list_custom_stats(&self, category: Option<&str>) -> Result<Vec<CustomStatRecord>> {
        let mut out = Vec::new();
        if let Some(cat) = category {
            let mut stmt = self.conn.prepare(
                "SELECT stat_id, name, category, spec_json, created_at, updated_at
                 FROM custom_stats WHERE category = ?1 ORDER BY name ASC",
            )?;
            let rows = stmt.query_map(params![cat], map_custom_stat_row)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT stat_id, name, category, spec_json, created_at, updated_at
                 FROM custom_stats ORDER BY category ASC, name ASC",
            )?;
            let rows = stmt.query_map([], map_custom_stat_row)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn delete_custom_stat(&mut self, stat_id: &str) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM custom_stats WHERE stat_id = ?1",
            params![stat_id],
        )?;
        Ok(changed > 0)
    }

    // -------------------------------------------------------------------------
    // Shared Settings (key-value + typed helpers)
    // -------------------------------------------------------------------------

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn set_setting(&mut self, key: &str, value: &str) -> Result<()> {
        let now = now_unix_secs();
        self.conn.execute(
            "INSERT INTO settings (key, value, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                 value = excluded.value,
                 updated_at = excluded.updated_at",
            params![key, value, now],
        )?;
        Ok(())
    }

    pub fn delete_setting(&mut self, key: &str) -> Result<bool> {
        let changed = self
            .conn
            .execute("DELETE FROM settings WHERE key = ?1", params![key])?;
        Ok(changed > 0)
    }

    pub fn list_settings(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM settings ORDER BY key ASC")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_h2n_config_dir(&self) -> Result<Option<String>> {
        self.get_setting(SETTING_H2N_CONFIG_DIR)
    }

    pub fn set_h2n_config_dir(&mut self, dir: &str) -> Result<()> {
        self.set_setting(SETTING_H2N_CONFIG_DIR, dir)
    }

    pub fn get_last_db_path(&self) -> Result<Option<String>> {
        self.get_setting(SETTING_LAST_DB_PATH)
    }

    pub fn set_last_db_path(&mut self, path: &str) -> Result<()> {
        self.set_setting(SETTING_LAST_DB_PATH, path)
    }

    pub fn get_recent_dbs(&self) -> Result<Vec<String>> {
        match self.get_setting(SETTING_RECENT_DBS)? {
            Some(raw) if !raw.trim().is_empty() => Ok(serde_json::from_str(&raw)?),
            _ => Ok(Vec::new()),
        }
    }

    pub fn set_recent_dbs(&mut self, paths: &[String]) -> Result<()> {
        let json = serde_json::to_string(paths)?;
        self.set_setting(SETTING_RECENT_DBS, &json)
    }

    /// Move `path` to the front of `recent_dbs`, deduplicating (case-insensitive on Windows)
    /// and capping at `max_entries`, and also updating `last_db_path`.
    pub fn push_recent_db(&mut self, path: &str, max_entries: usize) -> Result<Vec<String>> {
        let list = self.remember_recent_db(path, max_entries)?;
        self.set_last_db_path(path)?;
        Ok(list)
    }

    /// Add or promote `path` in `recent_dbs` WITHOUT overwriting `last_db_path`.
    pub fn remember_recent_db(&mut self, path: &str, max_entries: usize) -> Result<Vec<String>> {
        let mut list = self.get_recent_dbs()?;
        #[cfg(windows)]
        list.retain(|p| !p.eq_ignore_ascii_case(path));
        #[cfg(not(windows))]
        list.retain(|p| p != path);
        list.insert(0, path.to_string());
        if max_entries > 0 && list.len() > max_entries {
            list.truncate(max_entries);
        }
        self.set_recent_dbs(&list)?;
        Ok(list)
    }

    /// Remove `path` from `recent_dbs` (does NOT delete files on disk).
    pub fn remove_recent_db(&mut self, path: &str) -> Result<Vec<String>> {
        let mut list = self.get_recent_dbs()?;
        #[cfg(windows)]
        list.retain(|p| !p.eq_ignore_ascii_case(path));
        #[cfg(not(windows))]
        list.retain(|p| p != path);
        self.set_recent_dbs(&list)?;
        Ok(list)
    }

    // -------------------------------------------------------------------------
    // Shared Script Presets & Nested Folders CRUD
    // -------------------------------------------------------------------------

    pub fn upsert_script_preset(
        &mut self,
        name: &str,
        kind: &str,
        script_path: &str,
        params_json: &str,
        description: &str,
    ) -> Result<ScriptPresetRecord> {
        self.upsert_script_preset_in_folder(name, kind, script_path, params_json, description, "")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_script_preset_in_folder(
        &mut self,
        name: &str,
        kind: &str,
        script_path: &str,
        params_json: &str,
        description: &str,
        folder: &str,
    ) -> Result<ScriptPresetRecord> {
        let now = now_unix_secs();
        let norm_folder = normalize_folder_path(folder);
        if !norm_folder.is_empty() {
            if kind == "pots_spot" {
                let _ = self.create_spot_folder(&norm_folder);
            } else {
                let _ = self.create_preset_folder(&norm_folder);
            }
        }
        self.conn.execute(
            "INSERT INTO script_presets (
                name, kind, script_path, params_json, description, folder, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(name) DO UPDATE SET
                 kind = excluded.kind,
                 script_path = excluded.script_path,
                 params_json = excluded.params_json,
                 description = excluded.description,
                 folder = excluded.folder,
                 updated_at = excluded.updated_at",
            params![name, kind, script_path, params_json, description, norm_folder, now, now],
        )?;
        self.get_script_preset_by_name(name)?
            .ok_or_else(|| StorageError::NotFound(format!("script_preset '{name}'")))
    }

    pub fn set_script_preset_folder(&mut self, preset_id: i64, folder: &str) -> Result<bool> {
        let norm = normalize_folder_path(folder);
        if !norm.is_empty() {
            let kind: Option<String> = self
                .conn
                .query_row(
                    "SELECT kind FROM script_presets WHERE preset_id = ?1",
                    params![preset_id],
                    |r| r.get(0),
                )
                .optional()?;
            if kind.as_deref() == Some("pots_spot") {
                let _ = self.create_spot_folder(&norm);
            } else {
                let _ = self.create_preset_folder(&norm);
            }
        }
        let now = now_unix_secs();
        let changed = self.conn.execute(
            "UPDATE script_presets SET folder = ?1, updated_at = ?2 WHERE preset_id = ?3",
            params![norm, now, preset_id],
        )?;
        Ok(changed > 0)
    }

    fn read_saved_folders_for(&self, setting_key: &str) -> Result<Vec<String>> {
        match self.get_setting(setting_key)? {
            Some(raw) if !raw.trim().is_empty() => {
                Ok(serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default())
            }
            _ => Ok(Vec::new()),
        }
    }

    fn write_saved_folders_for(&mut self, setting_key: &str, folders: &[String]) -> Result<()> {
        let json = serde_json::to_string(folders)?;
        self.set_setting(setting_key, &json)
    }

    fn list_folders_for(
        &self,
        setting_key: &str,
        table: &str,
        extra_where: &str,
    ) -> Result<Vec<String>> {
        let mut set = std::collections::BTreeSet::new();
        for f in self.read_saved_folders_for(setting_key)? {
            let norm = normalize_folder_path(&f);
            for anc in folder_ancestors(&norm) {
                set.insert(anc);
            }
        }
        let sql = format!("SELECT DISTINCT folder FROM {table} WHERE {extra_where}");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for r in rows {
            let norm = normalize_folder_path(&r?);
            for anc in folder_ancestors(&norm) {
                set.insert(anc);
            }
        }
        Ok(set.into_iter().collect())
    }

    fn create_folder_for(
        &mut self,
        setting_key: &str,
        table: &str,
        extra_where: &str,
        folder: &str,
    ) -> Result<Vec<String>> {
        let norm = normalize_folder_path(folder);
        let mut set: std::collections::BTreeSet<String> = self
            .list_folders_for(setting_key, table, extra_where)?
            .into_iter()
            .collect();
        for anc in folder_ancestors(&norm) {
            set.insert(anc);
        }
        let out: Vec<String> = set.into_iter().collect();
        self.write_saved_folders_for(setting_key, &out)?;
        Ok(out)
    }

    fn rename_folder_for(
        &mut self,
        setting_key: &str,
        table: &str,
        id_col: &str,
        extra_where: &str,
        old_folder: &str,
        new_folder: &str,
    ) -> Result<Vec<String>> {
        let old_norm = normalize_folder_path(old_folder);
        let new_norm = normalize_folder_path(new_folder);
        if old_norm.is_empty() || new_norm.is_empty() || old_norm == new_norm {
            return self.list_folders_for(setting_key, table, extra_where);
        }
        {
            let tx = self.conn.transaction()?;
            let select_sql = format!("SELECT {id_col}, folder FROM {table} WHERE {extra_where}");
            let rows: Vec<(i64, String)> = {
                let mut stmt = tx.prepare(&select_sql)?;
                let mapped =
                    stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
                let mut acc = Vec::new();
                for row in mapped {
                    acc.push(row?);
                }
                acc
            };
            let now = now_unix_secs();
            let upd_sql =
                format!("UPDATE {table} SET folder = ?1, updated_at = ?2 WHERE {id_col} = ?3");
            for (row_id, f) in rows {
                let fn_norm = normalize_folder_path(&f);
                if let Some(updated) = remap_folder_prefix(&fn_norm, &old_norm, &new_norm) {
                    tx.execute(&upd_sql, params![updated, now, row_id])?;
                }
            }
            let saved_raw: Option<String> = tx
                .query_row(
                    "SELECT value FROM settings WHERE key = ?1",
                    params![setting_key],
                    |r| r.get(0),
                )
                .optional()?;
            let saved_folders: Vec<String> = saved_raw
                .filter(|raw| !raw.trim().is_empty())
                .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                .unwrap_or_default();
            let mut set = std::collections::BTreeSet::new();
            for f in saved_folders {
                let fn_norm = normalize_folder_path(&f);
                let target = remap_folder_prefix(&fn_norm, &old_norm, &new_norm).unwrap_or(fn_norm);
                for anc in folder_ancestors(&target) {
                    set.insert(anc);
                }
            }
            for anc in folder_ancestors(&new_norm) {
                set.insert(anc);
            }
            let out: Vec<String> = set.into_iter().collect();
            let json = serde_json::to_string(&out)?;
            tx.execute(
                "INSERT INTO settings (key, value, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET
                     value = excluded.value,
                     updated_at = excluded.updated_at",
                params![setting_key, json, now],
            )?;
            tx.commit()?;
        }
        self.list_folders_for(setting_key, table, extra_where)
    }

    fn delete_folder_for(
        &mut self,
        setting_key: &str,
        table: &str,
        id_col: &str,
        extra_where: &str,
        folder: &str,
    ) -> Result<Vec<String>> {
        let target = normalize_folder_path(folder);
        if target.is_empty() {
            return self.list_folders_for(setting_key, table, extra_where);
        }
        let parent = parent_folder(&target);
        {
            let tx = self.conn.transaction()?;
            let select_sql = format!("SELECT {id_col}, folder FROM {table} WHERE {extra_where}");
            let rows: Vec<(i64, String)> = {
                let mut stmt = tx.prepare(&select_sql)?;
                let mapped =
                    stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
                let mut acc = Vec::new();
                for row in mapped {
                    acc.push(row?);
                }
                acc
            };
            let now = now_unix_secs();
            let upd_sql =
                format!("UPDATE {table} SET folder = ?1, updated_at = ?2 WHERE {id_col} = ?3");
            for (row_id, f) in rows {
                let fn_norm = normalize_folder_path(&f);
                if let Some(updated) = remap_folder_prefix(&fn_norm, &target, &parent) {
                    tx.execute(&upd_sql, params![updated, now, row_id])?;
                }
            }
            let saved_raw: Option<String> = tx
                .query_row(
                    "SELECT value FROM settings WHERE key = ?1",
                    params![setting_key],
                    |r| r.get(0),
                )
                .optional()?;
            let saved_folders: Vec<String> = saved_raw
                .filter(|raw| !raw.trim().is_empty())
                .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                .unwrap_or_default();
            let mut set = std::collections::BTreeSet::new();
            for f in saved_folders {
                let fn_norm = normalize_folder_path(&f);
                if fn_norm == target {
                    continue;
                }
                let updated = remap_folder_prefix(&fn_norm, &target, &parent).unwrap_or(fn_norm);
                for anc in folder_ancestors(&updated) {
                    set.insert(anc);
                }
            }
            let out: Vec<String> = set.into_iter().collect();
            let json = serde_json::to_string(&out)?;
            tx.execute(
                "INSERT INTO settings (key, value, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET
                     value = excluded.value,
                     updated_at = excluded.updated_at",
                params![setting_key, json, now],
            )?;
            tx.commit()?;
        }
        self.list_folders_for(setting_key, table, extra_where)
    }

    pub fn list_preset_folders(&self) -> Result<Vec<String>> {
        self.list_folders_for(
            SETTING_RESEARCH_PRESET_FOLDERS,
            "script_presets",
            "folder != '' AND kind != 'pots_spot'",
        )
    }

    pub fn create_preset_folder(&mut self, folder: &str) -> Result<Vec<String>> {
        self.create_folder_for(
            SETTING_RESEARCH_PRESET_FOLDERS,
            "script_presets",
            "folder != '' AND kind != 'pots_spot'",
            folder,
        )
    }

    pub fn rename_preset_folder(&mut self, old_folder: &str, new_folder: &str) -> Result<Vec<String>> {
        self.rename_folder_for(
            SETTING_RESEARCH_PRESET_FOLDERS,
            "script_presets",
            "preset_id",
            "folder != '' AND kind != 'pots_spot'",
            old_folder,
            new_folder,
        )
    }

    pub fn delete_preset_folder(&mut self, folder: &str) -> Result<Vec<String>> {
        self.delete_folder_for(
            SETTING_RESEARCH_PRESET_FOLDERS,
            "script_presets",
            "preset_id",
            "folder != '' AND kind != 'pots_spot'",
            folder,
        )
    }

    pub fn list_spot_folders(&self) -> Result<Vec<String>> {
        self.list_folders_for(
            SETTING_RESEARCH_SPOT_FOLDERS,
            "script_presets",
            "folder != '' AND kind = 'pots_spot'",
        )
    }

    pub fn create_spot_folder(&mut self, folder: &str) -> Result<Vec<String>> {
        self.create_folder_for(
            SETTING_RESEARCH_SPOT_FOLDERS,
            "script_presets",
            "folder != '' AND kind = 'pots_spot'",
            folder,
        )
    }

    pub fn rename_spot_folder(&mut self, old_folder: &str, new_folder: &str) -> Result<Vec<String>> {
        self.rename_folder_for(
            SETTING_RESEARCH_SPOT_FOLDERS,
            "script_presets",
            "preset_id",
            "folder != '' AND kind = 'pots_spot'",
            old_folder,
            new_folder,
        )
    }

    pub fn delete_spot_folder(&mut self, folder: &str) -> Result<Vec<String>> {
        self.delete_folder_for(
            SETTING_RESEARCH_SPOT_FOLDERS,
            "script_presets",
            "preset_id",
            "folder != '' AND kind = 'pots_spot'",
            folder,
        )
    }

    pub fn list_alias_folders(&self) -> Result<Vec<String>> {
        if !self.has_alias_folder_col {
            return self.read_saved_folders_for(SETTING_ALIAS_FOLDERS);
        }
        self.list_folders_for(SETTING_ALIAS_FOLDERS, "aliases", "folder != ''")
    }

    pub fn create_alias_folder(&mut self, folder: &str) -> Result<Vec<String>> {
        self.create_folder_for(SETTING_ALIAS_FOLDERS, "aliases", "folder != ''", folder)
    }

    pub fn rename_alias_folder(&mut self, old_folder: &str, new_folder: &str) -> Result<Vec<String>> {
        self.rename_folder_for(
            SETTING_ALIAS_FOLDERS,
            "aliases",
            "alias_id",
            "folder != ''",
            old_folder,
            new_folder,
        )
    }

    pub fn delete_alias_folder(&mut self, folder: &str) -> Result<Vec<String>> {
        self.delete_folder_for(
            SETTING_ALIAS_FOLDERS,
            "aliases",
            "alias_id",
            "folder != ''",
            folder,
        )
    }

    pub fn get_script_preset(&self, preset_id: i64) -> Result<Option<ScriptPresetRecord>> {
        self.conn
            .query_row(
                "SELECT preset_id, name, kind, script_path, params_json, description, folder, created_at, updated_at
                 FROM script_presets WHERE preset_id = ?1",
                params![preset_id],
                map_script_preset_row,
            )
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn get_script_preset_by_name(&self, name: &str) -> Result<Option<ScriptPresetRecord>> {
        self.conn
            .query_row(
                "SELECT preset_id, name, kind, script_path, params_json, description, folder, created_at, updated_at
                 FROM script_presets WHERE name = ?1",
                params![name],
                map_script_preset_row,
            )
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn list_script_presets(&self, kind: Option<&str>) -> Result<Vec<ScriptPresetRecord>> {
        let mut out = Vec::new();
        if let Some(k) = kind {
            let mut stmt = self.conn.prepare(
                "SELECT preset_id, name, kind, script_path, params_json, description, folder, created_at, updated_at
                 FROM script_presets WHERE kind = ?1 ORDER BY updated_at DESC, name ASC",
            )?;
            let rows = stmt.query_map(params![k], map_script_preset_row)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT preset_id, name, kind, script_path, params_json, description, folder, created_at, updated_at
                 FROM script_presets ORDER BY updated_at DESC, name ASC",
            )?;
            let rows = stmt.query_map([], map_script_preset_row)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn delete_script_preset(&mut self, preset_id: i64) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM script_presets WHERE preset_id = ?1",
            params![preset_id],
        )?;
        Ok(changed > 0)
    }

    // -------------------------------------------------------------------------
    // Shared Global Aliases CRUD (persists across ALL databases & restarts)
    // -------------------------------------------------------------------------

    pub fn create_alias(&mut self, name: &str, members_json: &str) -> Result<AliasRecord> {
        let now = now_unix_secs();
        self.conn.execute(
            "INSERT INTO aliases (name, members_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![name, members_json, now, now],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(AliasRecord {
            alias_id: id,
            name: name.to_string(),
            members_json: members_json.to_string(),
            folder: String::new(),
            created_at: now,
        })
    }

    pub fn upsert_alias(&mut self, name: &str, members_json: &str) -> Result<AliasRecord> {
        self.upsert_alias_with_folder(name, members_json, None)
    }

    pub fn upsert_aliases_batch(
        &mut self,
        items: &[(String, String, Option<String>)],
    ) -> Result<Vec<AliasRecord>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_unix_secs();
        for (_, _, fld) in items {
            if let Some(nf) = fld
                .as_deref()
                .map(normalize_folder_path)
                .filter(|s| !s.is_empty())
            {
                let _ = self.create_alias_folder(&nf);
            }
        }
        let has_folder = self.has_alias_folder_col;
        let folder_expr = if has_folder { "folder" } else { "'' AS folder" };
        let sel_sql = format!(
            "SELECT alias_id, name, members_json, folder_val, created_at FROM (
                 SELECT alias_id, name, members_json, {folder_expr} AS folder_val, created_at
                 FROM aliases WHERE name = ?1
             )"
        );

        let tx = self.conn.transaction()?;
        let mut out = Vec::with_capacity(items.len());
        {
            let mut stmt_with_folder = if has_folder {
                Some(tx.prepare_cached(
                    "INSERT INTO aliases (name, members_json, folder, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(name) DO UPDATE SET
                         members_json = excluded.members_json,
                         folder = excluded.folder,
                         updated_at = excluded.updated_at",
                )?)
            } else {
                None
            };
            let mut stmt_no_folder = tx.prepare_cached(
                "INSERT INTO aliases (name, members_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(name) DO UPDATE SET
                     members_json = excluded.members_json,
                     updated_at = excluded.updated_at",
            )?;
            let mut stmt_sel = tx.prepare_cached(&sel_sql)?;

            for (name, members_json, folder) in items {
                let norm_folder = folder.as_deref().map(normalize_folder_path);
                if let (Some(stmt), Some(nf)) = (stmt_with_folder.as_mut(), norm_folder.as_ref()) {
                    stmt.execute(params![name, members_json, nf, now, now])?;
                } else {
                    stmt_no_folder.execute(params![name, members_json, now, now])?;
                }
                let rec = stmt_sel
                    .query_row(params![name], map_alias_row)
                    .optional()?
                    .ok_or_else(|| StorageError::NotFound(format!("alias '{name}'")))?;
                out.push(rec);
            }
        }
        tx.commit()?;
        Ok(out)
    }

    fn ensure_saved_folder_in_tx(
        tx: &rusqlite::Transaction<'_>,
        setting_key: &str,
        table: &str,
        extra_where: &str,
        norm_folder: &str,
    ) -> Result<()> {
        let mut set = std::collections::BTreeSet::new();
        let saved_raw: Option<String> = tx
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![setting_key],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(raw) = saved_raw.filter(|r| !r.trim().is_empty()) {
            let parsed = serde_json::from_str::<Vec<String>>(&raw).map_err(|e| {
                StorageError::Corrupt {
                    path: std::path::PathBuf::from("config.sqlite"),
                    detail: format!("corrupt folder list `{setting_key}`: {e}"),
                }
            })?;
            for f in parsed {
                let norm = normalize_folder_path(&f);
                for anc in folder_ancestors(&norm) {
                    set.insert(anc);
                }
            }
        }
        let sql = format!("SELECT DISTINCT folder FROM {table} WHERE {extra_where}");
        let mut stmt = tx.prepare(&sql)?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for r in rows {
            let norm = normalize_folder_path(&r?);
            for anc in folder_ancestors(&norm) {
                set.insert(anc);
            }
        }
        for anc in folder_ancestors(norm_folder) {
            set.insert(anc);
        }
        let out: Vec<String> = set.into_iter().collect();
        let json = serde_json::to_string(&out)?;
        let now = now_unix_secs();
        tx.execute(
            "INSERT INTO settings (key, value, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                 value = excluded.value,
                 updated_at = excluded.updated_at",
            params![setting_key, json, now],
        )?;
        Ok(())
    }

    pub fn upsert_alias_with_folder(
        &mut self,
        name: &str,
        members_json: &str,
        folder: Option<&str>,
    ) -> Result<AliasRecord> {
        let now = now_unix_secs();
        let norm_folder = folder.map(normalize_folder_path);
        let tx = self.conn.transaction()?;
        if let Some(ref nf) = norm_folder {
            tx.execute(
                "INSERT INTO aliases (name, members_json, folder, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(name) DO UPDATE SET
                     members_json = excluded.members_json,
                     folder = excluded.folder,
                     updated_at = excluded.updated_at",
                params![name, members_json, nf, now, now],
            )?;
            if !nf.is_empty() {
                Self::ensure_saved_folder_in_tx(
                    &tx,
                    SETTING_ALIAS_FOLDERS,
                    "aliases",
                    "folder != ''",
                    nf,
                )?;
            }
        } else {
            // Preserve any existing `folder` when upserting without an explicit folder override.
            tx.execute(
                "INSERT INTO aliases (name, members_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(name) DO UPDATE SET
                     members_json = excluded.members_json,
                     updated_at = excluded.updated_at",
                params![name, members_json, now, now],
            )?;
        }
        let folder_expr = if self.has_alias_folder_col {
            "folder"
        } else {
            "'' AS folder"
        };
        let sql = format!(
            "SELECT alias_id, name, members_json, folder_val, created_at FROM (
                 SELECT alias_id, name, members_json, {folder_expr} AS folder_val, created_at
                 FROM aliases WHERE name = ?1
             )"
        );
        let rec = tx
            .query_row(&sql, params![name], map_alias_row)
            .optional()?
            .ok_or_else(|| StorageError::NotFound(format!("alias '{name}'")))?;
        tx.commit()?;
        Ok(rec)
    }

    pub fn get_alias(&self, alias_id: i64) -> Result<Option<AliasRecord>> {
        let folder_expr = if self.has_alias_folder_col {
            "folder"
        } else {
            "'' AS folder"
        };
        let sql = format!(
            "SELECT alias_id, name, members_json, {folder_expr}, created_at FROM aliases WHERE alias_id = ?1"
        );
        self.conn
            .query_row(&sql, params![alias_id], map_alias_row)
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn get_alias_by_name(&self, name: &str) -> Result<Option<AliasRecord>> {
        let folder_expr = if self.has_alias_folder_col {
            "folder"
        } else {
            "'' AS folder"
        };
        let sql = format!(
            "SELECT alias_id, name, members_json, {folder_expr}, created_at
             FROM aliases WHERE name = ?1 COLLATE NOCASE"
        );
        self.conn
            .query_row(&sql, params![name], map_alias_row)
            .optional()
            .map_err(StorageError::Sqlite)
    }

    pub fn list_aliases(&self) -> Result<Vec<AliasRecord>> {
        let folder_expr = if self.has_alias_folder_col {
            "folder"
        } else {
            "'' AS folder"
        };
        let sql = format!(
            "SELECT alias_id, name, members_json, {folder_expr}, created_at
             FROM aliases
             ORDER BY updated_at DESC, name COLLATE NOCASE ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], map_alias_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn update_alias(&mut self, alias_id: i64, name: &str, members_json: &str) -> Result<bool> {
        self.update_alias_with_folder(alias_id, name, members_json, None)
    }

    pub fn update_alias_with_folder(
        &mut self,
        alias_id: i64,
        name: &str,
        members_json: &str,
        folder: Option<&str>,
    ) -> Result<bool> {
        let now = now_unix_secs();
        let tx = self.conn.transaction()?;
        let changed = if let Some(f) = folder {
            let norm = normalize_folder_path(f);
            let upd = tx.execute(
                "UPDATE aliases SET name = ?2, members_json = ?3, folder = ?4, updated_at = ?5 WHERE alias_id = ?1",
                params![alias_id, name, members_json, norm, now],
            )?;
            if upd > 0 && !norm.is_empty() {
                Self::ensure_saved_folder_in_tx(
                    &tx,
                    SETTING_ALIAS_FOLDERS,
                    "aliases",
                    "folder != ''",
                    &norm,
                )?;
            }
            upd
        } else {
            tx.execute(
                "UPDATE aliases SET name = ?2, members_json = ?3, updated_at = ?4 WHERE alias_id = ?1",
                params![alias_id, name, members_json, now],
            )?
        };
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn set_aliases_folder_batch(&mut self, alias_ids: &[i64], folder: &str) -> Result<usize> {
        if alias_ids.is_empty() {
            return Ok(0);
        }
        let norm = normalize_folder_path(folder);
        let now = now_unix_secs();
        let tx = self.conn.transaction()?;
        let mut updated = 0usize;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE aliases SET folder = ?1, updated_at = ?2 WHERE alias_id = ?3",
            )?;
            for &aid in alias_ids {
                updated += stmt.execute(params![norm, now, aid])?;
            }
        }
        if updated > 0 && !norm.is_empty() {
            Self::ensure_saved_folder_in_tx(
                &tx,
                SETTING_ALIAS_FOLDERS,
                "aliases",
                "folder != ''",
                &norm,
            )?;
        }
        tx.commit()?;
        Ok(updated)
    }

    pub fn delete_alias(&mut self, alias_id: i64) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM aliases WHERE alias_id = ?1",
            params![alias_id],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_aliases_batch(&mut self, alias_ids: &[i64]) -> Result<usize> {
        if alias_ids.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut deleted = 0usize;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM aliases WHERE alias_id = ?1")?;
            for &aid in alias_ids {
                deleted += stmt.execute(params![aid])?;
            }
        }
        tx.commit()?;
        Ok(deleted)
    }
}

struct RawCompressedPopup {
    popup_id: i64,
    name: String,
    source: String,
    layout_json_zst: Vec<u8>,
    layout_uncomp_len: i64,
    theme_json: String,
    created_at: i64,
    updated_at: i64,
}

fn extract_compressed_popup_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawCompressedPopup> {
    Ok(RawCompressedPopup {
        popup_id: r.get(0)?,
        name: r.get(1)?,
        source: r.get(2)?,
        layout_json_zst: r.get(3)?,
        layout_uncomp_len: r.get(4)?,
        theme_json: r.get(5)?,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
    })
}

fn decode_compressed_popup(raw: RawCompressedPopup, db_path: &Path) -> Result<PopupRecord> {
    let layout_json = if raw.layout_uncomp_len <= 0 {
        String::new()
    } else {
        let bytes = decompress_block(&raw.layout_json_zst, raw.layout_uncomp_len as usize)?;
        String::from_utf8(bytes).map_err(|e| StorageError::Corrupt {
            path: db_path.to_path_buf(),
            detail: format!("invalid UTF-8 in compressed popup '{}': {e}", raw.name),
        })?
    };
    Ok(PopupRecord {
        popup_id: raw.popup_id,
        name: raw.name,
        source: raw.source,
        layout_json,
        theme_json: raw.theme_json,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    })
}

fn map_custom_stat_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CustomStatRecord> {
    Ok(CustomStatRecord {
        stat_id: r.get(0)?,
        name: r.get(1)?,
        category: r.get(2)?,
        spec_json: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
    })
}

fn map_script_preset_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ScriptPresetRecord> {
    Ok(ScriptPresetRecord {
        preset_id: r.get(0)?,
        name: r.get(1)?,
        kind: r.get(2)?,
        script_path: r.get(3)?,
        params_json: r.get(4)?,
        description: r.get(5)?,
        folder: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

fn map_alias_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AliasRecord> {
    Ok(AliasRecord {
        alias_id: r.get(0)?,
        name: r.get(1)?,
        members_json: r.get(2)?,
        folder: r.get(3)?,
        created_at: r.get(4)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_version_advances_on_external_connection_commit() {
        let dir = std::env::temp_dir().join(format!("pd_cfg_dv_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.sqlite");

        let store_a = GlobalConfigStore::open_or_create(&cfg_path).unwrap();
        let v0 = store_a.data_version().unwrap();
        assert_eq!(store_a.data_version().unwrap(), v0);

        // External connection (simulates offline `pokerdesk.dll` write)
        let mut store_b = GlobalConfigStore::open_or_create(&cfg_path).unwrap();
        store_b
            .upsert_custom_stat(
                "EXT_TEST",
                "External Test",
                "Custom",
                r#"{"kind":"plain","plain":{"scope":"Flop"}}"#,
            )
            .unwrap();

        let v1 = store_a.data_version().unwrap();
        assert_ne!(v1, v0, "PRAGMA data_version must advance after external commit");
        assert!(store_a.get_custom_stat("EXT_TEST").unwrap().is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5091_alias_folders_crud_and_batch_move_preserve_aliases() {
        let dir = std::env::temp_dir().join(format!("pd_cfg_alias_fld_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.sqlite");

        let mut store = GlobalConfigStore::open_or_create(&cfg_path).unwrap();
        let a1 = store
            .upsert_alias_with_folder("PS10 | Alpha", "[]", None)
            .unwrap();
        let a2 = store
            .upsert_alias_with_folder("PS10 | Beta", "[]", Some("PS10"))
            .unwrap();
        assert_eq!(a2.folder, "PS10");

        let created = store.create_alias_folder("PS10").unwrap();
        assert!(created.contains(&"PS10".to_string()));
        let moved = store
            .set_aliases_folder_batch(&[a1.alias_id, a2.alias_id], "PS10")
            .unwrap();
        assert_eq!(moved, 2);

        let renamed = store.rename_alias_folder("PS10", "PS10 Group").unwrap();
        assert!(renamed.contains(&"PS10 Group".to_string()));
        assert!(!renamed.contains(&"PS10".to_string()));
        let listed = store.list_aliases().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|a| a.folder == "PS10 Group"));

        // Deleting a group ungroups aliases without deleting them!
        let remaining = store.delete_alias_folder("PS10 Group").unwrap();
        assert!(!remaining.contains(&"PS10 Group".to_string()));
        let after_del = store.list_aliases().unwrap();
        assert_eq!(after_del.len(), 2);
        assert!(after_del.iter().all(|a| a.folder.is_empty()));

        // Read-only open must work seamlessly without write migrations.
        let ro = GlobalConfigStore::open_readonly_if_exists(&cfg_path)
            .unwrap()
            .unwrap();
        assert_eq!(ro.list_aliases().unwrap().len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }
}
