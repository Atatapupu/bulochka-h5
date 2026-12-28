pub mod bulochka_cabinet;
pub mod config_store;
pub mod dedup;
pub mod error;
pub mod meta;
pub mod segment;

pub use bulochka_cabinet::{
    compute_global_eval_key, compute_global_eval_key_for_room, extract_json_hero_nick,
    normalize_room_hand_id_for_link, AskPresenceSet, BulochkaCabinetAskRecord,
    BulochkaCabinetMistakeRecord, BulochkaCabinetStore, BulochkaGlobalEvalRecord,
    BulochkaGlobalStudySetHandRecord, CabinetEvalFilterRow, CabinetMistakeBadgeRow,
    GlobalEvalBadgeRow,
};
pub use config_store::{
    default_global_config_path, default_offline_config_path, folder_ancestors, normalize_folder_path, parent_folder,
    remap_folder_prefix, CompressedPopupRow, CustomStatRecord, GlobalConfigStore,
    PopupSummaryRecord, ScriptPresetRecord, SETTING_BULOCHKA_API_KEY, SETTING_BULOCHKA_ASK_EFFORT,
    SETTING_BULOCHKA_ASK_MODEL, SETTING_BULOCHKA_BASE_URL, SETTING_BULOCHKA_INSTALL_ID,
    SETTING_BULOCHKA_SHOW_PROMO, SETTING_DB_SUMMARIES_CACHE, SETTING_H2N_CONFIG_DIR,
    SETTING_HERO_NICK_PRESETS, SETTING_IMPORT_RENAME_HERO_ENABLED,
    SETTING_IMPORT_RENAME_HERO_NICK, SETTING_LAST_DB_PATH, SETTING_LAST_SUBJECT_BY_DB,
    SETTING_RECENT_DBS, SETTING_RESEARCH_PRESET_FOLDERS, SETTING_RESEARCH_SPOT_FOLDERS,
    SETTING_ALIAS_FOLDERS, SETTING_SIZING_BUCKETS, SETTING_AUTO_IMPORT_CONFIG, SETTING_AUTO_IMPORT_SEEN,
    SETTING_UI_LANGUAGE, SETTING_UI_PREFS, SETTING_UI_THEME,
};
pub use dedup::{
    full_hole_card_count, seat_exposed_bit, CardOverlayRec, CompactionPendingHashes, DedupEntry,
    DedupReadHandle, DedupStore, EvOverlayRec, HandLocation, EV_OVERLAY_FLAG_CONFLICTING_POT,
    EV_OVERLAY_FLAG_HAS_ALLIN_EQUITY, EV_OVERLAY_FLAG_HAS_EXPOSED_CARDS,
    EV_OVERLAY_FLAG_TOO_MANY_PLAYERS, UNKNOWN_EXPOSED_MASK,
};
use dedup::ev_overlay_flags_from_u32;
pub use error::{Result, StorageError};
pub use meta::{
    parse_alias_members_array, parse_room_str, quarantine_fingerprint,
    read_legacy_asks_from_inactive_db, read_legacy_study_data_from_inactive_db,
    read_player_names_from_inactive_db, resolve_alias_member_name, resolve_alias_member_room,
    AliasRecord,
    BulochkaBadgeRecord, BulochkaHandAskRecord,
    BulochkaHandEvalRecord, BulochkaLocalBadgeRow, BulochkaStudySetHandRecord, BulochkaStudySetRecord,
    BulochkaUploadRecord, CohortRecord, CohortSummaryRecord, HandBookmarkFolderRecord, HandBookmarkRecord,
    LegacyStudyDbPayload, MetaStore, PlayerInfo, PlayerMarkRecord, PlayerSummaryDelta,
    PlayerSummaryPage, PlayerSummaryQuery, PlayerSummaryRecord, PlayerSummaryRow, PopupRecord,
    QuarantineRecord, ResearchRunRecord, TournamentSummaryRecord, UploadRecord,
};
pub use segment::{
    read_segment_header, segment_dir_name, EventBlockEntry, PlayerBlockEntry, SegmentReader,
    SegmentWriter, BLOCK_LRU_SLOTS, EVENT_BLOCK_HANDS, EVENT_BLOCK_HANDS_V2,
    EVENT_BLOCK_HANDS_V3, PLAYER_BLOCK_RECS, RAW_BLOCK_HANDS, SEGMENT_VERSION,
    SEGMENT_VERSION_V1, SEGMENT_VERSION_V2, SEGMENT_VERSION_V3, ZSTD_COLUMN_LEVEL,
    ZSTD_COMPRESSION_LEVEL,
};

use error::{atomic_write_file, now_unix_secs};
use pd_model::{
    compute_hand_dedup_key, compute_tournament_hash, ev_flags, hand_flags, is_gg_hidden_id,
    pf_flags, winamax_tournament_id, ActionKind, CanonicalHand, CanonicalPlayer, EventV2Rec,
    GameFormat, GameType, HandAccounting, HandRec, PlayerHandRec, QuarantineReason, Room,
    SegmentHeader, Street, Units,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

/// Identity hasher for already-hashed `u64` keys (e.g. `dedup_key` = XXH3-64).
#[derive(Default)]
struct IdentityU64Hasher(u64);

impl Hasher for IdentityU64Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ (b as u64)).wrapping_mul(0x517cc1b727220a95);
        }
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }
}

const PLAYER_ROOM_ABSENT: u8 = u8::MAX;
const PLAYER_ROOM_DENSE_MAX_PID: u64 = 4_000_000;

#[derive(Debug)]
enum PlayerRoomsLookup {
    Dense {
        rooms: Vec<u8>,
        name_hashes: Vec<u64>,
    },
    Sparse(HashMap<u64, (u8, u64), BuildHasherDefault<IdentityU64Hasher>>),
}

impl PlayerRoomsLookup {
    fn from_rows_with_names(rows: &[(u64, u8, u64)]) -> Self {
        let max_pid = rows.iter().map(|&(pid, _, _)| pid).max().unwrap_or(0);
        if max_pid <= PLAYER_ROOM_DENSE_MAX_PID {
            let len = (max_pid as usize).saturating_add(1);
            let mut rooms = vec![PLAYER_ROOM_ABSENT; len];
            let mut name_hashes = vec![0u64; len];
            for &(pid, rid, nh) in rows {
                let i = pid as usize;
                rooms[i] = rid;
                name_hashes[i] = nh;
            }
            Self::Dense { rooms, name_hashes }
        } else {
            let mut map = HashMap::with_capacity_and_hasher(rows.len(), Default::default());
            for &(pid, rid, nh) in rows {
                map.insert(pid, (rid, nh));
            }
            Self::Sparse(map)
        }
    }

    #[inline]
    fn get(&self, pid: u64) -> Option<u8> {
        if pid == 0 {
            return None;
        }
        match self {
            Self::Dense { rooms, .. } => rooms
                .get(pid as usize)
                .copied()
                .filter(|&r| r != PLAYER_ROOM_ABSENT),
            Self::Sparse(m) => m.get(&pid).map(|&(rid, _)| rid),
        }
    }

    #[inline]
    fn get_room_and_name_hash(&self, pid: u64) -> Option<(u8, u64)> {
        if pid == 0 {
            return None;
        }
        match self {
            Self::Dense { rooms, name_hashes } => {
                let i = pid as usize;
                let rid = rooms.get(i).copied().filter(|&r| r != PLAYER_ROOM_ABSENT)?;
                let nh = name_hashes.get(i).copied().unwrap_or(0);
                Some((rid, nh))
            }
            Self::Sparse(m) => m.get(&pid).copied(),
        }
    }
}

/// Fast non-cryptographic FxHash for short player nicknames and `(u8, &str)` keys in ingest hot paths.
#[derive(Default)]
struct FxBytesHasher(u64);

impl FxBytesHasher {
    const K: u64 = 0x517cc1b727220a95;
    #[inline]
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl Hasher for FxBytesHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let word = u64::from_ne_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            self.add(word);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let word = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as u64;
            self.add(word);
            bytes = &bytes[4..];
        }
        for &b in bytes {
            self.add(b as u64);
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(i as u64);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }
}

type FastStrMap<V> = HashMap<String, V, BuildHasherDefault<FxBytesHasher>>;

/// Sentinel value in `Database::cached_disk_bytes` indicating uncomputed / invalidated cache.
const DISK_BYTES_UNSET: u64 = u64::MAX;

/// Bitmask of all tournament `GameFormat` variants for fast segment pruning during tournament backfill.
const TOURNEY_FORMAT_MASK: u32 = (1u32 << (GameFormat::Mtt as u32))
    | (1u32 << (GameFormat::Pko as u32))
    | (1u32 << (GameFormat::MysteryBounty as u32))
    | (1u32 << (GameFormat::BlastSpin as u32))
    | (1u32 << (GameFormat::Sng as u32))
    | (1u32 << (GameFormat::Satellite as u32))
    | (1u32 << (GameFormat::Flipout as u32))
    | (1u32 << (GameFormat::BattleRoyale as u32))
    | (1u32 << (GameFormat::RocketDash as u32));

/// Current header backfill version; bumped whenever tournament/format header backfill rules change
/// so up-to-date or already-migrated DBs hide the legacy «Обновить форматы и бай-ины» button.
pub const CURRENT_HEADER_BACKFILL_VERSION: u32 = 4;

/// Single source of truth checking whether a segment's header flags/masks warrant tournament/AoF
/// format & buy-in backfill inspection. Only GGPoker (`Room::GGPoker`) `AllInOrFold` segments are
/// backfilled (non-GG AoF segments are excluded everywhere, including `read_lightweight_summary`
/// and `needs_formats_buyins_backfill`, preventing false `needs_formats_backfill` badges).
#[inline]
fn segment_needs_header_backfill_mask(hdr: &SegmentHeader) -> bool {
    if hdr.n_hands == 0 {
        return false;
    }
    if hdr.format_mask == 0 || (hdr.format_mask & TOURNEY_FORMAT_MASK) != 0 {
        return true;
    }
    let aof_bit = 1u32 << (GameFormat::AllInOrFold as u32);
    let gg_bit = 1u32 << (Room::GGPoker as u32);
    (hdr.format_mask & aof_bit) != 0 && (hdr.room_mask == 0 || (hdr.room_mask & gg_bit) != 0)
}

pub type HeaderBackfillDelta = (u32, u8, i32, i32, u8, u32);

/// Staged header-backfill deltas produced under a shared read lock (`scan_header_backfill_deltas`)
/// and committed under a brief write lock (`commit_header_backfill`).
#[derive(Clone, Debug, Default)]
pub struct PreparedHeaderBackfill {
    pub expected_sig: String,
    pub expected_segments_len: usize,
    pub segments_scanned: usize,
    pub hands_not_reclassifiable: u64,
    pub pending: Vec<(usize, u32, Vec<HeaderBackfillDelta>)>,
}

/// Live atomic progress counter updated while opening a large multi-segment `.pddb` database.
#[derive(Default, Debug)]
pub struct DbOpenProgress {
    pub segments_total: AtomicUsize,
    pub segments_done: AtomicUsize,
    pub cancel: AtomicBool,
}

/// Summary returned by [`Database::backfill_tournament_hashes`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TournamentBackfillReport {
    pub segments_scanned: usize,
    pub segments_written: usize,
    pub hands_tagged: u64,
}

/// Summary returned by [`Database::backfill_hand_headers`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HeaderBackfillReport {
    pub segments_scanned: usize,
    pub segments_written: usize,
    pub hands_updated: u64,
    /// iPoker tournament hands whose stored raw block (the `<game>` element) lacks the session
    /// header with `<tournamentcode>`/`<buyin>`, so they cannot be reclassified here.
    #[serde(default)]
    pub hands_not_reclassifiable: u64,
}

pub const DB_FORMAT_VERSION: u32 = 2;
pub const MIN_SUPPORTED_DB_FORMAT_VERSION: u32 = 1;
pub const COMPACT_MAX_HANDS_PER_SEGMENT: usize = 500_000;

/// Flush batched in-memory `player_summary` deltas into SQLite once every 20 chunks (~1M hands)
/// or once the in-memory delta map reaches 500k unique players, eliminating 95% of random 4-index
/// B-tree WAL write amplification on 10M–500M-hand MTT imports.
const SUMMARY_FLUSH_INTERVAL_CHUNKS: u32 = 20;
const SUMMARY_FLUSH_MAX_PLAYERS: usize = 500_000;

/// Options controlling how incoming hands are written into `.pddb` v2 segments.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct IngestOptions {
    /// When `true` (default), verbatim raw hand text is stored in zstd level-3 blocks (`raw_blocks.zst`).
    /// When `false`, zero raw text blocks are written, saving ~200 B/hand on massive mining archives.
    pub store_raw_text: bool,
}

impl Default for IngestOptions {
    fn default() -> Self {
        Self {
            store_raw_text: true,
        }
    }
}

/// Active state handle for an in-progress streaming chunked upload (`begin_streaming_upload` ->
/// `append_upload_chunk` × N -> `finish_streaming_upload`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StreamingUploadHandle {
    pub upload_id: u32,
    pub source_path: String,
    pub options: IngestOptions,
    pub created_at: i64,
    pub chunks_written: u32,
    pub segment_ids: Vec<u32>,
    pub hands_parsed: u64,
    pub hands_inserted: u64,
    pub hands_deduped: u64,
    pub cards_merged: u64,
    pub hands_quarantined: u64,
    pub first_hand_uid: Option<u64>,
    pub last_hand_uid: Option<u64>,
    pub rooms: BTreeSet<String>,
    /// Deferred in-memory `player_summary` deltas for newly inserted hands, flushed periodically & on upload finish
    /// (prevents O(N_players × 4 B-trees) SQLite thrashing every 50k chunk on multi-million MTT DBs).
    #[serde(skip)]
    pub pending_summary_deltas: HashMap<u64, PlayerSummaryDelta>,
    /// Deferred pre-existing-hand EV adjustments `player_id -> (orig_upload_id, hand_uid) -> delta`,
    /// kept strictly keyed by hand ownership so missing SQLite rows cannot be masked by new hands
    /// or unrelated concurrent uploads.
    #[serde(skip)]
    pub pending_ev_deltas: HashMap<u64, HashMap<(u32, u64), PlayerSummaryDelta>>,
    /// Earliest `hand_uid` inserted by this upload since its last successful SQLite summary flush.
    #[serde(skip)]
    pub unflushed_from_hand_uid: Option<u64>,
    /// Running count of quarantine rows written to SQLite for this upload (avoids `SELECT COUNT(*)`).
    #[serde(skip)]
    pub quarantine_logged_sqlite: u64,
    /// See [`UploadReceipt::hidden_seats`].
    #[serde(skip)]
    pub hidden_seats: BTreeMap<String, HiddenSeats>,
}

/// Seats of one named GG player that stay under a hidden id: the hands were already stored, maybe by
/// an earlier chunk of the same import, the duplicate added the hole cards, and a stored seat cannot
/// be renamed.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HiddenSeats {
    pub hands: u64,
    pub ids: BTreeSet<String>,
}

impl HiddenSeats {
    pub fn merge(&mut self, other: HiddenSeats) {
        self.hands += other.hands;
        self.ids.extend(other.ids);
    }
}

/// Summary returned by [`Database::append_upload_chunk`] for a single flushed chunk.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ChunkReceipt {
    pub upload_id: u32,
    pub chunk_index: u32,
    pub segment_id: Option<u32>,
    pub hands_parsed: u64,
    pub hands_inserted: u64,
    pub hands_deduped: u64,
    pub cards_merged: u64,
    pub hands_quarantined: u64,
    pub first_hand_uid: Option<u64>,
    pub last_hand_uid: Option<u64>,
    pub rooms: Vec<String>,
}

/// Persistent manifest stored at `<db>.pddb/manifest.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DbManifest {
    pub format_version: u32,
    pub created_at: i64,
    pub updated_at: i64,
    pub next_segment_id: u32,
    pub next_hand_uid: u64,
    pub next_upload_id: u32,
    pub active_segments: Vec<u32>,
    /// Globally unique identifier for this database instance (disambiguates structurally identical DBs).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub db_uuid: String,
    /// Monotonically incremented on every structural manifest commit (`chunk` / `compaction`).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub manifest_generation: u64,
    /// Set `true` while deferred `player_summary` deltas exist in RAM; if the app crashes mid-import,
    /// `open_internal` detects `summary_dirty == true` and automatically rebuilds `player_summary`.
    #[serde(default)]
    pub summary_dirty: bool,
    /// Committed entry count in `dedup.idx` / `dedup_masks.bin` for crash-tail truncation on open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_committed_count: Option<u64>,
    /// Committed entry count in `card_overlay.log` for crash-tail truncation and RO visibility isolation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_committed_count: Option<u64>,
    /// Committed entry count in `ev_overlay.log` for crash-tail truncation and RO visibility isolation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ev_overlay_committed_count: Option<u64>,
    /// Set `true` when opening a large legacy DB (>1M hands or >5,000 card overlays) that has
    /// pre-existing `card_overlay.log` entries not yet backfilled into `ev_overlay.log`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ev_overlay_backfill_pending: bool,
    /// Set `true` while compacted `.tmp` dedup/overlay files are being promoted after `manifest.json` commit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compaction_dedup_pending: bool,
    /// Companion flag for `compaction_dedup_pending`: remove stale `dedup_masks.bin` when no compacted masks file was staged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compaction_remove_masks: bool,
    /// Expected generation and content hashes of replacement logs for `compaction_dedup_pending` recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_pending_hashes: Option<CompactionPendingHashes>,
    /// Monotonically incremented whenever [`Database::backfill_hand_headers`] updates `.pddb` headers in place.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub header_migration_epoch: u64,
    /// Schema/backfill epoch recorded once header format/buy-in backfill has run on this DB.
    #[serde(default)]
    pub header_backfill_version: u32,
    /// Unique identifier stamped on every mutating manifest commit so even diverged copies with identical
    /// segment counts/timestamps produce distinct `db_snapshot_sig()` values.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub write_revision: String,
    /// Hash of the canonical `.pddb` root path recorded on creation/write; detects forked copies on disk.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub origin_root_hash: String,
    /// Monotonically incremented on every upload-chunk commit that persists SQLite `uploads`/`quarantine_log` totals.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub upload_commit_seq: u64,
    /// Recoverable publication record written atomically into `manifest.json` before SQLite `tx.commit()` so a
    /// crash in that window is reconciled idempotently on reopen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_upload_commit: Option<PendingUploadCommit>,
    /// Per-segment structural & dictionary identity bindings (omits `db_uuid` and root path
    /// so full-database copies remain valid while foreign single-segment swaps fail immediately).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub segment_bindings: BTreeMap<u32, ManifestSegmentBinding>,
}

/// Recoverable SQLite upload & quarantine commitment record stored inside `manifest.json` during chunk commit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PendingUploadCommit {
    pub seq: u64,
    pub upload_id: u32,
    pub created_at: i64,
    pub source_path: String,
    pub rooms_json: String,
    pub hands_parsed: u64,
    pub hands_inserted: u64,
    pub hands_deduped: u64,
    pub cards_merged: u64,
    pub hands_quarantined: u64,
    pub quarantined_in_chunk: u64,
    pub quarantine_jsonl_prev_bytes: u64,
    pub quarantine_jsonl_committed_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantine_jsonl_slice_hash: Option<String>,
    pub quarantine_prev_sqlite_count: u64,
}

/// Persistent per-segment integrity & dictionary binding entry stored in `manifest.json`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ManifestSegmentBinding {
    pub header_hash: String,
    pub csr_semantic_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dict_hash: String,
    #[serde(alias = "hands_sample_hash")]
    pub hands_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub player_hands_logical_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub events_logical_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub player_blocks_digest: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub raw_logical_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub events_zst_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub accounting_ext_hash: String,
}

impl ManifestSegmentBinding {
    fn from_segment_binding(b: &segment::SegmentBinding) -> Self {
        let has_payload = (b.flags & segment::SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES) != 0;
        let has_ev_zst = (b.flags & segment::SEGMENT_BINDING_FLAG_HAS_EVENTS_ZST_HASH) != 0;
        Self {
            header_hash: format!("{:016x}", b.header_hash),
            csr_semantic_hash: format!("{:016x}", b.csr_semantic_hash),
            dict_hash: if (b.flags & segment::SEGMENT_BINDING_FLAG_HAS_DICT) != 0 {
                format!("{:016x}", b.dict_hash)
            } else {
                String::new()
            },
            hands_hash: format!("{:016x}", b.hands_hash),
            player_hands_logical_hash: if has_payload {
                format!("{:016x}", b.player_hands_logical_hash)
            } else {
                String::new()
            },
            events_logical_hash: if has_payload {
                format!("{:016x}", b.events_logical_hash)
            } else {
                String::new()
            },
            player_blocks_digest: if has_payload {
                format!("{:016x}", b.player_blocks_digest)
            } else {
                String::new()
            },
            raw_logical_hash: if has_payload {
                format!("{:016x}", b.raw_logical_hash)
            } else {
                String::new()
            },
            events_zst_hash: if has_ev_zst {
                format!("{:016x}", b.events_zst_hash)
            } else {
                String::new()
            },
            accounting_ext_hash: String::new(),
        }
    }

    fn from_reader_with_expected_acct(
        reader: &SegmentReader,
        expected_acct_hash: Option<u64>,
    ) -> Result<Self> {
        let accounting_ext_hash = reader
            .verify_accounting_ext_on_disk(expected_acct_hash)?
            .map(|h| format!("{h:016x}"))
            .unwrap_or_default();
        if let Some(b) = reader.segment_binding() {
            let mut out = Self::from_segment_binding(&b);
            out.accounting_ext_hash = accounting_ext_hash;
            return Ok(out);
        }
        let actual_hands = reader.compute_actual_hands_full_hash()?;
        Ok(Self {
            header_hash: format!("{:016x}", segment::compute_header_hash(reader.header())),
            csr_semantic_hash: format!(
                "{:016x}",
                segment::compute_csr_semantic_hash(reader.player_csr())
            ),
            dict_hash: String::new(),
            hands_hash: format!("{:016x}", actual_hands),
            player_hands_logical_hash: String::new(),
            events_logical_hash: String::new(),
            player_blocks_digest: String::new(),
            raw_logical_hash: String::new(),
            events_zst_hash: String::new(),
            accounting_ext_hash,
        })
    }

    fn from_reader(reader: &SegmentReader) -> Result<Self> {
        let accounting_ext_hash = reader
            .accounting_ext_hash()?
            .map(|h| format!("{h:016x}"))
            .unwrap_or_default();
        if let Some(b) = reader.segment_binding() {
            let mut out = Self::from_segment_binding(&b);
            out.accounting_ext_hash = accounting_ext_hash;
            return Ok(out);
        }
        let actual_hands = reader.compute_actual_hands_full_hash()?;
        Ok(Self {
            header_hash: format!("{:016x}", segment::compute_header_hash(reader.header())),
            csr_semantic_hash: format!(
                "{:016x}",
                segment::compute_csr_semantic_hash(reader.player_csr())
            ),
            dict_hash: String::new(),
            hands_hash: format!("{:016x}", actual_hands),
            player_hands_logical_hash: String::new(),
            events_logical_hash: String::new(),
            player_blocks_digest: String::new(),
            raw_logical_hash: String::new(),
            events_zst_hash: String::new(),
            accounting_ext_hash,
        })
    }
}

#[inline]
fn ensure_manifest_compaction_clean(manifest_path: &Path, manifest: &DbManifest) -> Result<()> {
    if manifest.compaction_dedup_pending {
        return Err(StorageError::Corrupt {
            path: manifest_path.to_path_buf(),
            detail: "interrupted compaction pending dedup recovery; open database read-write once to complete recovery".into(),
        });
    }
    Ok(())
}

#[inline]
fn ensure_pending_upload_reconciled(
    manifest_path: &Path,
    manifest: &DbManifest,
    applied_upload_seq: u64,
) -> Result<()> {
    if manifest
        .pending_upload_commit
        .as_ref()
        .is_some_and(|puc| puc.seq > applied_upload_seq)
    {
        return Err(StorageError::Corrupt {
            path: manifest_path.to_path_buf(),
            detail: "interrupted upload commit pending SQLite metadata reconciliation; open database read-write once to complete recovery".into(),
        });
    }
    Ok(())
}

#[inline]
fn compute_summary_dirty_state(
    manifest: &DbManifest,
    summary_gen: Option<u64>,
    summary_count: u64,
    sqlite_summary_dirty: bool,
) -> bool {
    let gen_mismatch = manifest.manifest_generation > 0
        && summary_count > 0
        && summary_gen != Some(manifest.manifest_generation);
    manifest.summary_dirty || gen_mismatch || sqlite_summary_dirty
}

fn validate_active_segment_ids(active_segments: &[u32], manifest_path: &Path) -> Result<()> {
    let mut seen = HashSet::with_capacity(active_segments.len());
    for &seg_id in active_segments {
        if seg_id == 0 {
            return Err(StorageError::Corrupt {
                path: manifest_path.to_path_buf(),
                detail: "manifest active_segments contains invalid segment_id 0".into(),
            });
        }
        if !seen.insert(seg_id) {
            return Err(StorageError::Corrupt {
                path: manifest_path.to_path_buf(),
                detail: format!("manifest active_segments contains duplicate segment_id {seg_id}"),
            });
        }
    }
    Ok(())
}

fn validate_manifest_next_segment_id(manifest: &DbManifest, manifest_path: &Path) -> Result<()> {
    if let Some(&max_active) = manifest.active_segments.iter().max() {
        if manifest.next_segment_id <= max_active {
            return Err(StorageError::Corrupt {
                path: manifest_path.to_path_buf(),
                detail: format!(
                    "manifest next_segment_id {} <= max active segment {}",
                    manifest.next_segment_id, max_active
                ),
            });
        }
    }
    Ok(())
}

fn validate_segment_header_against_manifest(
    seg_id: u32,
    hdr: &SegmentHeader,
    binding: Option<&ManifestSegmentBinding>,
    dir: &Path,
) -> Result<()> {
    if hdr.segment_id != seg_id {
        return Err(StorageError::Corrupt {
            path: dir.join("header.bin"),
            detail: format!(
                "segment dir {} header.segment_id {} != manifest seg_id {seg_id}",
                dir.display(),
                hdr.segment_id
            ),
        });
    }
    if let Some(mb) = binding {
        let actual = format!("{:016x}", segment::compute_header_hash(hdr));
        if actual != mb.header_hash {
            return Err(StorageError::Corrupt {
                path: dir.join("header.bin"),
                detail: format!("segment {seg_id} header_hash mismatch against manifest"),
            });
        }
    }
    Ok(())
}

fn validate_segment_csr_against_manifest(
    seg_id: u32,
    reader: &SegmentReader,
    binding: Option<&ManifestSegmentBinding>,
) -> Result<()> {
    if let Some(mb) = binding {
        let actual_csr = format!(
            "{:016x}",
            segment::compute_csr_semantic_hash(reader.player_csr())
        );
        if actual_csr != mb.csr_semantic_hash {
            return Err(StorageError::Corrupt {
                path: reader.dir().join("player_csr.idx"),
                detail: format!("segment {seg_id} csr_semantic_hash mismatch against manifest"),
            });
        }
    }
    Ok(())
}

fn validate_segment_hands_binding(
    seg_id: u32,
    reader: &SegmentReader,
    binding: Option<&ManifestSegmentBinding>,
) -> Result<()> {
    if reader.segment_binding().is_none() && binding.is_none() {
        return Ok(());
    }
    reader.validate_hands_binding()?;
    if let Some(mb) = binding {
        let actual_hands = format!("{:016x}", reader.compute_actual_hands_full_hash()?);
        if actual_hands != mb.hands_hash {
            return Err(StorageError::Corrupt {
                path: reader.dir().join("hands.bin"),
                detail: format!("segment {seg_id} hands_hash mismatch against manifest"),
            });
        }
    }
    Ok(())
}

fn validate_segment_reader_against_manifest(
    seg_id: u32,
    reader: &SegmentReader,
    binding: Option<&ManifestSegmentBinding>,
) -> Result<()> {
    validate_segment_header_against_manifest(seg_id, reader.header(), binding, reader.dir())?;
    if let Some(mb) = binding {
        let manifest_requires_payload = !mb.player_hands_logical_hash.is_empty()
            || !mb.events_logical_hash.is_empty()
            || !mb.player_blocks_digest.is_empty()
            || !mb.raw_logical_hash.is_empty()
            || !mb.events_zst_hash.is_empty();
        if let Some(sb) = reader.segment_binding() {
            if format!("{:016x}", sb.header_hash) != mb.header_hash
                || format!("{:016x}", sb.csr_semantic_hash) != mb.csr_semantic_hash
                || format!("{:016x}", sb.hands_hash) != mb.hands_hash
            {
                return Err(StorageError::Corrupt {
                    path: reader.dir().join("segment_binding.bin"),
                    detail: format!("segment {seg_id} segment_binding.bin mismatch against manifest"),
                });
            }
            if !mb.dict_hash.is_empty()
                && ((sb.flags & segment::SEGMENT_BINDING_FLAG_HAS_DICT) == 0
                    || format!("{:016x}", sb.dict_hash) != mb.dict_hash)
            {
                return Err(StorageError::Corrupt {
                    path: reader.dir().join("segment_binding.bin"),
                    detail: format!("segment {seg_id} dict_hash mismatch against manifest"),
                });
            }
            if !mb.events_zst_hash.is_empty()
                && ((sb.flags & segment::SEGMENT_BINDING_FLAG_HAS_EVENTS_ZST_HASH) == 0
                    || format!("{:016x}", sb.events_zst_hash) != mb.events_zst_hash)
            {
                return Err(StorageError::Corrupt {
                    path: reader.dir().join("segment_binding.bin"),
                    detail: format!("segment {seg_id} events_zst_hash mismatch against manifest"),
                });
            }
            if manifest_requires_payload {
                if (sb.flags & segment::SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES) == 0
                    || (!mb.player_hands_logical_hash.is_empty()
                        && format!("{:016x}", sb.player_hands_logical_hash)
                            != mb.player_hands_logical_hash)
                    || (!mb.events_logical_hash.is_empty()
                        && format!("{:016x}", sb.events_logical_hash) != mb.events_logical_hash)
                    || (!mb.player_blocks_digest.is_empty()
                        && format!("{:016x}", sb.player_blocks_digest) != mb.player_blocks_digest)
                    || (!mb.raw_logical_hash.is_empty()
                        && format!("{:016x}", sb.raw_logical_hash) != mb.raw_logical_hash)
                {
                    return Err(StorageError::Corrupt {
                        path: reader.dir().join("segment_binding.bin"),
                        detail: format!(
                            "segment {seg_id} logical payload binding mismatch against manifest"
                        ),
                    });
                }
            }
        } else {
            if !mb.dict_hash.is_empty() || manifest_requires_payload {
                return Err(StorageError::Corrupt {
                    path: reader.dir().join("segment_binding.bin"),
                    detail: format!(
                        "segment {seg_id} missing segment_binding.bin required by manifest"
                    ),
                });
            }
            let actual_hands = format!("{:016x}", reader.compute_actual_hands_full_hash()?);
            if actual_hands != mb.hands_hash {
                return Err(StorageError::Corrupt {
                    path: reader.dir().join("hands.bin"),
                    detail: format!("segment {seg_id} hands_hash mismatch against manifest"),
                });
            }
        }
    }
    let expected_acct_hash = binding
        .filter(|mb| !mb.accounting_ext_hash.is_empty())
        .map(|mb| mb.accounting_ext_hash.as_str());
    if let Some(exp_hash) = expected_acct_hash {
        let actual = reader.accounting_ext_hash()?.map(|h| format!("{h:016x}"));
        if actual.as_deref() != Some(exp_hash) {
            return Err(StorageError::Corrupt {
                path: reader.dir().join("accounting_ext.bin"),
                detail: format!("segment {seg_id} accounting_ext_hash mismatch against manifest"),
            });
        }
    } else if reader.dir().join("accounting_ext.bin").exists() {
        return Err(StorageError::Corrupt {
            path: reader.dir().join("accounting_ext.bin"),
            detail: format!("segment {seg_id} unexpected accounting_ext.bin not bound in manifest"),
        });
    }
    Ok(())
}

fn check_segment_dict_against_lookup(
    seg: &SegmentReader,
    man_binding: Option<&ManifestSegmentBinding>,
    lookup: &PlayerRoomsLookup,
    root: &Path,
) -> Result<()> {
    let seg_id = seg.header().segment_id;
    let sidecar_dict = seg
        .segment_binding()
        .filter(|b| (b.flags & segment::SEGMENT_BINDING_FLAG_HAS_DICT) != 0)
        .map(|b| b.dict_hash);
    let man_dict = man_binding
        .filter(|b| !b.dict_hash.is_empty())
        .map(|b| b.dict_hash.as_str());
    if sidecar_dict.is_none() && man_dict.is_none() {
        return Ok(());
    }
    let Some(actual_dict) =
        segment::compute_segment_dict_hash(seg.player_csr(), |pid| lookup.get_room_and_name_hash(pid))
    else {
        return Err(StorageError::Corrupt {
            path: seg.dir().to_path_buf(),
            detail: format!("segment {seg_id} player_csr references player missing from meta.sqlite"),
        });
    };
    if let Some(exp) = sidecar_dict {
        if actual_dict != exp {
            return Err(StorageError::Corrupt {
                path: seg.dir().join("segment_binding.bin"),
                detail: format!(
                    "segment {seg_id} dictionary binding mismatch against meta.sqlite::players"
                ),
            });
        }
    }
    if let Some(exp_hex) = man_dict {
        if format!("{actual_dict:016x}") != exp_hex {
            return Err(StorageError::Corrupt {
                path: root.join("manifest.json"),
                detail: format!(
                    "segment {seg_id} manifest dictionary binding mismatch against meta.sqlite::players"
                ),
            });
        }
    }
    Ok(())
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn next_db_instance_id() -> u64 {
    static NEXT_DB_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_DB_INSTANCE_ID.fetch_add(1, Ordering::Relaxed)
}

fn root_path_hash(root: &Path) -> String {
    let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut s = canon.to_string_lossy().into_owned();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        s = stripped.to_string();
    }
    #[cfg(windows)]
    let norm = s.replace('/', "\\").to_ascii_lowercase();
    #[cfg(not(windows))]
    let norm = s;
    format!("{:032x}", xxhash_rust::xxh3::xxh3_128(norm.as_bytes()))
}

fn effective_ev_overlay_committed_count(
    manifest: &DbManifest,
    sqlite_ev_for_gen: Option<(u64, u64)>,
) -> Option<u64> {
    let m_cnt = manifest.ev_overlay_committed_count;
    match (m_cnt, sqlite_ev_for_gen) {
        (Some(mc), Some((sg, sc))) if sg == manifest.manifest_generation => Some(mc.max(sc)),
        (None, Some((sg, sc))) if sg == manifest.manifest_generation => Some(sc),
        _ => m_cnt,
    }
}

#[inline]
pub(crate) fn effective_ev_overlay_backfill_pending(
    manifest_pending: bool,
    live_card_overlays: u64,
    effective_ev_committed_count: Option<u64>,
) -> bool {
    manifest_pending || (live_card_overlays > 0 && effective_ev_committed_count.is_none())
}

fn stamp_manifest_mutation(root: &Path, m: &mut DbManifest) {
    m.write_revision = generate_db_uuid();
    let cur_root_hash = root_path_hash(root);
    if (m.origin_root_hash.is_empty() && !m.db_uuid.is_empty())
        || (!m.origin_root_hash.is_empty() && m.origin_root_hash != cur_root_hash)
    {
        m.db_uuid = generate_db_uuid();
    }
    m.origin_root_hash = cur_root_hash;
}

fn generate_db_uuid() -> String {
    static UUID_SEQ: AtomicU64 = AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    let seq = UUID_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut seed = [0u8; 40];
    seed[0..16].copy_from_slice(&nanos.to_le_bytes());
    seed[16..24].copy_from_slice(&pid.to_le_bytes());
    seed[24..32].copy_from_slice(&seq.to_le_bytes());
    let addr = (&seed as *const [u8; 40]) as usize as u64;
    seed[32..40].copy_from_slice(&addr.to_le_bytes());
    format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&seed))
}

fn legacy_db_uuid(root: &Path, created_at: i64) -> String {
    let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let s = canon.to_string_lossy();
    let mut buf = Vec::with_capacity(s.len() + 8);
    buf.extend_from_slice(s.as_bytes());
    buf.extend_from_slice(&created_at.to_le_bytes());
    format!("legacy-{:032x}", xxhash_rust::xxh3::xxh3_128(&buf))
}

fn hash_snapshot_sig_header(
    db_uuid: &str,
    manifest: &DbManifest,
    seg_count: usize,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(112 + seg_count * 48);
    buf.extend_from_slice(&(db_uuid.len() as u32).to_le_bytes());
    buf.extend_from_slice(db_uuid.as_bytes());
    buf.extend_from_slice(&manifest.manifest_generation.to_le_bytes());
    buf.extend_from_slice(&manifest.format_version.to_le_bytes());
    buf.extend_from_slice(&manifest.created_at.to_le_bytes());
    buf.extend_from_slice(&(seg_count as u64).to_le_bytes());
    buf.extend_from_slice(&manifest.header_migration_epoch.to_le_bytes());
    buf.extend_from_slice(&(manifest.write_revision.len() as u32).to_le_bytes());
    buf.extend_from_slice(manifest.write_revision.as_bytes());
    buf
}

fn push_snapshot_seg_header(buf: &mut Vec<u8>, h: &SegmentHeader) {
    buf.extend_from_slice(&h.segment_id.to_le_bytes());
    buf.extend_from_slice(&h.n_hands.to_le_bytes());
    buf.extend_from_slice(&h.n_events.to_le_bytes());
    buf.extend_from_slice(&h.n_player_hands.to_le_bytes());
    buf.extend_from_slice(&h.upload_id.to_le_bytes());
    buf.extend_from_slice(&h.min_timestamp_utc.to_le_bytes());
    buf.extend_from_slice(&h.max_timestamp_utc.to_le_bytes());
    buf.extend_from_slice(&h.game_mask.to_le_bytes());
    buf.extend_from_slice(&h.format_mask.to_le_bytes());
}

impl DbManifest {
    fn new() -> Self {
        let now = now_unix_secs();
        Self {
            format_version: DB_FORMAT_VERSION,
            created_at: now,
            updated_at: now,
            next_segment_id: 1,
            next_hand_uid: 1,
            next_upload_id: 1,
            active_segments: Vec::new(),
            db_uuid: generate_db_uuid(),
            manifest_generation: 1,
            summary_dirty: false,
            dedup_committed_count: Some(0),
            overlay_committed_count: Some(0),
            ev_overlay_committed_count: Some(0),
            ev_overlay_backfill_pending: false,
            compaction_dedup_pending: false,
            compaction_remove_masks: false,
            compaction_pending_hashes: None,
            header_migration_epoch: 0,
            header_backfill_version: CURRENT_HEADER_BACKFILL_VERSION,
            write_revision: generate_db_uuid(),
            origin_root_hash: String::new(),
            upload_commit_seq: 0,
            pending_upload_commit: None,
            segment_bindings: BTreeMap::new(),
        }
    }
}

    /// Prepared segment payload returned by [`Database::prepare_upload_chunk`] so the heavy
    /// parallel sort + Zstd compression + disk write can execute **off `db_arc.write()`** without
    /// stalling concurrent UI readers.
    pub struct PreparedChunkWork {
        writer_lock: Arc<File>,
        prepared_overlay_count: u64,
        prepared_ev_overlay_count: u64,
        prepared_ev_backfill_pending: bool,
        prepared_tombstoned_count: usize,
        pending_mask_updates: Vec<(u64, u64)>,
    pending_fingerprints: HashSet<u64>,
    upload_id: u32,
    source_str: String,
    created_at: i64,
    hands_parsed: u64,
    hands_inserted: u64,
    hands_deduped: u64,
    cards_merged: u64,
    hands_quarantined: u64,
    first_hand_uid: Option<u64>,
    last_hand_uid: Option<u64>,
    next_hand_uid: u64,
    next_segment_id: u32,
    segment_id: Option<u32>,
    segment_dir: Option<PathBuf>,
    writer: Option<SegmentWriter>,
    new_dedup_entries: Vec<DedupEntry>,
    new_dedup_masks: Vec<u64>,
    new_overlays: Vec<CardOverlayRec>,
    new_ev_overlays: Vec<EvOverlayRec>,
    same_upload_unflushed_ev_deltas: Vec<(u64, PlayerSummaryDelta)>,
    preexisting_ev_deltas: Vec<(u32, u64, u64, PlayerSummaryDelta)>,
    quarantined: Vec<(String, String, QuarantineReason)>,
    chunk_rooms: BTreeSet<String>,
    hidden_seats: BTreeMap<String, HiddenSeats>,
}

/// Finished segment ready to be registered in [`Database::commit_prepared_chunk`] under a brief write lock.
pub struct BuiltChunkWork {
    writer_lock: Arc<File>,
    prepared_overlay_count: u64,
    prepared_ev_overlay_count: u64,
    prepared_ev_backfill_pending: bool,
    prepared_tombstoned_count: usize,
    pending_mask_updates: Vec<(u64, u64)>,
    pending_fingerprints: HashSet<u64>,
    upload_id: u32,
    source_str: String,
    created_at: i64,
    hands_parsed: u64,
    hands_inserted: u64,
    hands_deduped: u64,
    cards_merged: u64,
    hands_quarantined: u64,
    first_hand_uid: Option<u64>,
    last_hand_uid: Option<u64>,
    next_hand_uid: u64,
    next_segment_id: u32,
    segment_id: Option<u32>,
    segment_dir: Option<PathBuf>,
    reader: Option<SegmentReader>,
    expected_accounting_ext_hash: Option<u64>,
    new_dedup_entries: Vec<DedupEntry>,
    new_dedup_masks: Vec<u64>,
    new_overlays: Vec<CardOverlayRec>,
    new_ev_overlays: Vec<EvOverlayRec>,
    summary_deltas: Vec<(u64, PlayerSummaryDelta)>,
    preexisting_ev_deltas: Vec<(u32, u64, u64, PlayerSummaryDelta)>,
    quarantined: Vec<(String, String, QuarantineReason)>,
    chunk_rooms: BTreeSet<String>,
    hidden_seats: BTreeMap<String, HiddenSeats>,
}

impl PreparedChunkWork {
    /// Runs parallel summary accumulation, parallel player sort, parallel Zstd compression,
    /// disk writes, and mmap open completely lock-free. Cleans up the partial segment directory on error.
    pub fn build_segment(mut self) -> Result<BuiltChunkWork> {
        let mut summary_deltas: Vec<(u64, PlayerSummaryDelta)> = Vec::new();
        let (reader, expected_accounting_ext_hash) = if let (Some(writer), Some(seg_dir)) =
            (self.writer.take(), self.segment_dir.as_ref())
        {
            summary_deltas = writer.compute_player_summaries();
            match writer
                .finish_with_accounting_hash()
                .and_then(|(_, acct_h)| Ok((SegmentReader::open(seg_dir)?, acct_h)))
            {
                Ok((r, acct_h)) => (Some(r), acct_h),
                Err(e) => {
                    let _ = fs::remove_dir_all(seg_dir);
                    return Err(e);
                }
            }
        } else {
            (None, None)
        };
        if !self.same_upload_unflushed_ev_deltas.is_empty() {
            let mut map: HashMap<u64, PlayerSummaryDelta> = summary_deltas.into_iter().collect();
            for (pid, d) in self.same_upload_unflushed_ev_deltas {
                map.entry(pid).or_default().merge(d);
            }
            summary_deltas = map.into_iter().collect();
        }
        Ok(BuiltChunkWork {
            writer_lock: self.writer_lock,
            prepared_overlay_count: self.prepared_overlay_count,
            prepared_ev_overlay_count: self.prepared_ev_overlay_count,
            prepared_ev_backfill_pending: self.prepared_ev_backfill_pending,
            prepared_tombstoned_count: self.prepared_tombstoned_count,
            pending_mask_updates: self.pending_mask_updates,
            pending_fingerprints: self.pending_fingerprints,
            upload_id: self.upload_id,
            source_str: self.source_str,
            created_at: self.created_at,
            hands_parsed: self.hands_parsed,
            hands_inserted: self.hands_inserted,
            hands_deduped: self.hands_deduped,
            cards_merged: self.cards_merged,
            hands_quarantined: self.hands_quarantined,
            first_hand_uid: self.first_hand_uid,
            last_hand_uid: self.last_hand_uid,
            next_hand_uid: self.next_hand_uid,
            next_segment_id: self.next_segment_id,
            segment_id: self.segment_id,
            segment_dir: self.segment_dir.take(),
            reader,
            expected_accounting_ext_hash,
            new_dedup_entries: self.new_dedup_entries,
            new_dedup_masks: self.new_dedup_masks,
            new_overlays: self.new_overlays,
            new_ev_overlays: self.new_ev_overlays,
            summary_deltas,
            preexisting_ev_deltas: self.preexisting_ev_deltas,
            quarantined: self.quarantined,
            chunk_rooms: self.chunk_rooms,
            hidden_seats: self.hidden_seats,
        })
    }
}

impl BuiltChunkWork {
    /// Drops opened segment mmap/files before deleting the uncommitted segment directory.
    pub fn discard(mut self) {
        drop(self.reader.take());
        if let Some(dir) = self.segment_dir.take() {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

/// Summary returned by [`Database::ingest_hands`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UploadReceipt {
    pub upload_id: u32,
    pub segment_id: Option<u32>,
    /// Number of verified canonical hands submitted (`hands_inserted + hands_deduped`).
    pub hands_parsed: u64,
    pub hands_inserted: u64,
    pub hands_deduped: u64,
    /// Number of seat hole-card sets newly revealed and merged via `card_overlay.log` (or in-batch merge).
    pub cards_merged: u64,
    pub hands_quarantined: u64,
    pub first_hand_uid: Option<u64>,
    pub last_hand_uid: Option<u64>,
    pub rooms: Vec<String>,
    /// Named players whose cards were merged into stored hands while the seat kept its hidden GG id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hidden_seats: BTreeMap<String, HiddenSeats>,
}

/// Summary returned by [`Database::compact_segments`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CompactionReport {
    pub segments_before: usize,
    pub segments_after: usize,
    pub hands_kept: u64,
    pub hands_purged: u64,
    pub overlays_kept: u64,
    pub overlays_purged: u64,
}

/// Live progress snapshot emitted during segmented database compaction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CompactionProgress {
    pub segments_done: usize,
    pub segments_total: usize,
    pub hands_done: u64,
    pub hands_total: u64,
    pub hands_kept: u64,
    pub hands_purged: u64,
}

/// Immutable snapshot plan captured before non-blocking compaction starts.
#[derive(Clone, Debug)]
pub struct CompactionPlan {
    pub old_seg_ids: Vec<u32>,
    pub expected_tombstones: HashSet<u32>,
    pub segments_before: usize,
    pub hands_total: u64,
    pub keep_raw_text: bool,
    pub has_overlays: bool,
    pub overlay_hand_uids: Option<HashSet<u64>>,
    pub next_seg_id: u32,
    pub db_root: PathBuf,
    pub segments_root: PathBuf,
}

/// Ready-to-compress segment writer emitted when a compacted chunk reaches
/// `COMPACT_MAX_HANDS_PER_SEGMENT`, allowing heavy sort/zstd compression off the DB lock.
pub struct ReadyCompactionWriter {
    pub seg_id: u32,
    pub seg_dir: PathBuf,
    pub writer: SegmentWriter,
}

/// Outcome of processing one source segment slice during non-blocking compaction.
pub enum CompactSegmentStep {
    /// Source segment completed cleanly.
    SegmentDone,
    /// Current compacted writer reached `COMPACT_MAX_HANDS_PER_SEGMENT`; flush it off-lock
    /// via [`CompactionBatch::finish_ready_writer`], then continue the same source segment.
    NeedFlush(ReadyCompactionWriter),
}

/// Mutable staging state accumulated across non-blocking compaction steps.
/// Call [`CompactionBatch::cleanup_staged`] on cancellation or error so zero orphan folders remain.
pub struct CompactionBatch {
    cur_writer: Option<(u32, PathBuf, SegmentWriter)>,
    pub new_seg_ids: Vec<u32>,
    new_seg_dirs: Vec<PathBuf>,
    new_readers: Vec<SegmentReader>,
    new_expected_accounting_ext_hashes: Vec<Option<u64>>,
    db_root: PathBuf,
    dedup_writer: Option<dedup::StreamingDedupTmpWriter>,
    dedup_entries_written: u64,
    live_hand_uids: Option<HashSet<u64>>,
    pub segments_done: usize,
    pub hands_done: u64,
    pub hands_kept: u64,
    pub hands_purged: u64,
    writer_lock: Option<Arc<File>>,
}

impl CompactionBatch {
    pub fn new(plan: &CompactionPlan) -> Self {
        Self {
            cur_writer: None,
            new_seg_ids: Vec::new(),
            new_seg_dirs: Vec::new(),
            new_readers: Vec::new(),
            new_expected_accounting_ext_hashes: Vec::new(),
            db_root: plan.db_root.clone(),
            dedup_writer: None,
            dedup_entries_written: 0,
            live_hand_uids: if plan.has_overlays {
                Some(HashSet::new())
            } else {
                None
            },
            segments_done: 0,
            hands_done: 0,
            hands_kept: 0,
            hands_purged: 0,
            writer_lock: None,
        }
    }

    fn push_dedup_entry(&mut self, entry: &DedupEntry, mask: u64) -> Result<()> {
        if self.dedup_writer.is_none() {
            self.dedup_writer = Some(dedup::StreamingDedupTmpWriter::create(&self.db_root)?);
        }
        let w = self.dedup_writer.as_mut().unwrap();
        w.push(entry, mask)?;
        self.dedup_entries_written = w.entries_written();
        Ok(())
    }

    fn finish_dedup_writer(&mut self) -> Result<(PathBuf, PathBuf, u64, u64, u64)> {
        if let Some(w) = self.dedup_writer.take() {
            w.finish()
        } else {
            let empty = dedup::StreamingDedupTmpWriter::create(&self.db_root)?;
            empty.finish()
        }
    }

    /// Take the final in-progress writer (if non-empty) so it can be flushed off the DB lock.
    pub fn take_final_writer(&mut self) -> Option<ReadyCompactionWriter> {
        let (seg_id, seg_dir, writer) = self.cur_writer.take()?;
        if writer.is_empty() {
            return None;
        }
        Some(ReadyCompactionWriter {
            seg_id,
            seg_dir,
            writer,
        })
    }

    /// Run heavy sort + zstd compression + `SegmentReader::open` OFF the database lock.
    pub fn finish_ready_writer(&mut self, ready: ReadyCompactionWriter) -> Result<()> {
        if !matches!((&self.writer_lock, &ready.writer.writer_lock),
            (Some(a), Some(b)) if Arc::ptr_eq(a, b))
        {
            return Err(StorageError::Busy("writer belongs to another compaction".into()));
        }
        self.new_seg_dirs.push(ready.seg_dir.clone());
        let (_, expected_acct_hash) = ready.writer.finish_with_accounting_hash()?;
        let reader = SegmentReader::open(&ready.seg_dir)?;
        self.new_seg_ids.push(ready.seg_id);
        self.new_readers.push(reader);
        self.new_expected_accounting_ext_hashes.push(expected_acct_hash);
        Ok(())
    }

    /// Release all staged Windows `mmap` handles and delete any staged segment directories on cancel/error.
    pub fn cleanup_staged(mut self) {
        self.cur_writer = None;
        self.new_readers.clear();
        if let Some(w) = self.dedup_writer.take() {
            w.abort();
        } else if self.writer_lock.is_some() {
            let _ = fs::remove_file(self.db_root.join("dedup.idx.tmp"));
            let _ = fs::remove_file(self.db_root.join("dedup_masks.bin.tmp"));
        }
        for dir in self.new_seg_dirs.drain(..) {
            if dir.exists() {
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }
}

/// Result of running [`Database::verify_restore_integrity`] on a `.pddb` database.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RestoreVerifyReport {
    pub ok: bool,
    pub segments_checked: usize,
    pub bound_segments: usize,
    pub legacy_unbound_segments: usize,
    pub raw_samples_checked: usize,
    pub raw_name_mismatches: Vec<String>,
    pub errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// High-level honest database statistics returned by [`Database::stats_summary`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DbStatsSummary {
    pub path: String,
    pub format_version: u32,
    pub active_segments: usize,
    pub total_hands: u64,
    pub tombstoned_hands: u64,
    pub total_events: u64,
    pub total_player_hands: u64,
    pub unique_players: u64,
    pub uploads_count: u64,
    pub tombstoned_uploads_count: u64,
    pub quarantined_hands: u64,
    pub card_overlays_live: u64,
    pub min_timestamp_utc: Option<i64>,
    pub max_timestamp_utc: Option<i64>,
    pub disk_bytes: u64,
}

/// Ultra-fast manifest-only metadata peek (< 0.2 ms even on 500M+ hand / 5,000+ segment DBs).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ManifestQuickMeta {
    pub format_version: u32,
    pub active_segments: usize,
    pub summary_dirty: bool,
    pub ev_overlay_backfill_pending: bool,
    pub header_backfill_version: u32,
}

/// Fast zero-mmap database summary for inactive DB listings (reads ONLY `manifest.json`,
/// 128-byte segment `header.bin` files, and 3 `COUNT(*)` SQLite queries — never opens
/// `dedup.idx`, never loads `players` into RAM, and never mmaps segment payloads).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LightweightDbSummary {
    pub stats: DbStatsSummary,
    #[serde(default)]
    pub db_uuid: String,
    pub db_snapshot_sig: String,
    /// Pairs of `(GameType as u8, hand_count)` sorted descending by count.
    pub game_type_counts: Vec<(u8, u64)>,
    /// Pairs of `(GameFormat as u8, hand_count)` sorted descending by count.
    pub game_format_counts: Vec<(u8, u64)>,
    #[serde(default)]
    pub summary_dirty: bool,
    #[serde(default)]
    pub ev_overlay_backfill_pending: bool,
    #[serde(default)]
    pub needs_formats_backfill: bool,
}

/// Zero-copy borrowed view of one player's participation in a live hand,
/// with any non-tombstoned `card_overlay.log` hole cards already merged into `player`.
#[derive(Copy, Clone, Debug)]
pub struct PlayerHandItem<'a> {
    pub player: PlayerHandRec,
    pub hand: &'a HandRec,
    pub events: &'a [EventV2Rec],
    pub segment_id: u32,
}

/// Complete hand fetched by [`Database::get_hand_by_uid`] (with merged overlay hole cards and raw text).
#[derive(Clone, Debug)]
pub struct StoredHand {
    pub hand: HandRec,
    pub events: Vec<EventV2Rec>,
    pub players: Vec<PlayerHandRec>,
    pub raw_text: String,
    pub segment_id: u32,
    pub local_idx: u32,
    /// Numeric room hand ID (`#Game No`) loaded from `room_hand_ids.bin` sidecar (`0` when absent/non-numeric).
    pub room_hand_id_num: u64,
}

/// Lightweight `Sync` view over live card overlays and tombstoned uploads, safe to share
/// across Rayon worker threads during parallel full-database scans.
#[derive(Copy, Clone)]
pub struct CardOverlayView<'a> {
    dedup: &'a DedupStore,
    tombstoned: &'a HashSet<u32>,
}

impl<'a> CardOverlayView<'a> {
    #[inline]
    pub fn apply(&self, rec: &mut PlayerHandRec) -> bool {
        let a = self.dedup.apply_overlay(rec, self.tombstoned);
        let b = self.dedup.apply_ev_overlay(rec, None, self.tombstoned);
        a || b
    }

    #[inline]
    pub fn apply_hand(&self, hand: &mut HandRec, rec: &mut PlayerHandRec) -> bool {
        self.dedup.apply_hand_and_player_overlays(hand, rec, self.tombstoned)
    }

    #[inline]
    pub fn apply_ev_to_hand_flags(&self, hand: &mut HandRec) -> bool {
        self.dedup.apply_ev_to_hand_flags(hand, self.tombstoned)
    }
}

#[derive(Debug)]
struct CachedLiveCounts {
    live_hands: u64,
    tombstoned_hands: u64,
    live_events: u64,
    live_player_hands: u64,
    min_ts: Option<i64>,
    max_ts: Option<i64>,
    all_segments_live: bool,
    guaranteed_live_segments: HashSet<u32>,
}

/// Main facade over a local `.pddb` database directory (segmented `mmap` MergeTree + SQLite WAL metadata).
pub struct Database {
    instance_id: u64,
    root: PathBuf,
    read_only: bool,
    manifest: DbManifest,
    meta: MetaStore,
    dedup: DedupStore,
    segments: Vec<SegmentReader>,
    segment_idx_by_id: HashMap<u32, usize>,
    /// Last UID of each segment in manifest order. Absent if ranges overlap or are unordered.
    segment_uid_ends: Option<Vec<u64>>,
    tombstoned_uploads: HashSet<u32>,
    /// Lazy per-room cache (`room_id -> (player_name -> player_id)`), populated on first write chunk.
    player_cache: Option<HashMap<u8, FastStrMap<u64>>>,
    /// Lazy reverse lookup (`player_id -> (room_id, player_name)`) populated on first `player_name` lookup.
    player_by_id: OnceLock<HashMap<u64, (u8, String)>>,
    /// Bounded point-lookup cache (`player_id -> Option<(room_id, name)>`) populated lazily by `player_name_owned` / `player_names_batch` without ever loading all players.
    player_point_cache: RwLock<HashMap<u64, Option<(u8, String)>>>,
    /// Lazy compact `(player_id -> room_id)` table populated on demand for CSR/peer room verification without populating `player_by_id`.
    player_rooms_cache: OnceLock<PlayerRoomsLookup>,
    player_rooms_init: Mutex<()>,
    /// Segment IDs whose CSR & peer `room_id` invariants against `players` have been verified cleanly (sharded by `seg_id & 15`).
    verified_csr_room_segs: [RwLock<HashSet<u32>>; 16],
    /// Segment IDs whose scan-level full `hands_hash` & L1/L0 payload bindings have been verified (sharded by `seg_id & 15`).
    verified_scan_hands_segs: [RwLock<HashSet<u32>>; 16],
    /// Verified `(segment_id, player_id)` slices including all seated peers & room parity (sharded by `seg_id & 15`).
    validated_pid_hands: [RwLock<HashSet<(u32, u64)>>; 16],
    /// Segments verified across all `PlayerHandRec` records and multi-room player/hand parity.
    validated_full_room_segs: RwLock<HashSet<u32>>,
    /// In-progress streaming chunked uploads keyed by `upload_id`.
    active_uploads: HashMap<u32, StreamingUploadHandle>,
    /// Closed uploads whose final SQLite flush failed. Their committed chunks remain visible.
    pending_finishes: HashMap<u32, StreamingUploadHandle>,
    /// Lazy cache of live quarantine entry fingerprints to avoid duplicating already-logged broken hands on re-import.
    quarantine_seen: Option<HashSet<u64>>,
    /// Cached database byte size on disk (`DISK_BYTES_UNSET` when uncomputed or invalidated after mutations).
    cached_disk_bytes: AtomicU64,
    /// Cached live hand/event/timestamp totals across active segments (updated O(1) on segment append; invalidated on rollback/compaction).
    live_counts: OnceLock<CachedLiveCounts>,
    /// Latches any unresolved structural summary discrepancy (on open, unrouted EV deltas, failed
    /// ingest cleanup, or partial rebuild before full scan) until `rebuild_player_summary_cancellable`
    /// completes cleanly.
    summary_dirty_on_open: bool,
    /// Latches if `commit_prepared_chunk` fails after publishing `next_manifest` AND manifest
    /// restoration also fails, requiring reopen reconciliation before any further mutations.
    pending_commit_recovery_required: bool,
    #[cfg(test)]
    fail_manifest_restore_once: bool,
    #[cfg(test)]
    fail_log_rollback_once: bool,
    #[cfg(test)]
    fail_ev_overlay_commit_once: bool,
    /// Lazy cache of initial tournament stacks `S0` keyed by `(room_id, tournament_hash)`, bound to `db_snapshot_sig`.
    tourney_s0_cache: RwLock<Option<(String, Arc<HashMap<(u8, u64), Units>>)>>,
    /// 1-slot lazy cache of per-player initial stacks `S0` for small explicit subjects, bound to `(db_snapshot_sig, subject_hash)`.
    subject_s0_cache: RwLock<Option<(String, u64, Arc<HashMap<(u64, u8, u64), Units>>)>>,
    /// Lazy cache of earliest bounty-elimination `(timestamp_utc, hand_uid)` per `(room_id, tournament_hash)`, bound to `db_snapshot_sig`.
    mystery_bounty_starts_cache: RwLock<Option<(String, Arc<HashMap<(u8, u64), (i64, u64)>>)>>,
    /// Off-lock builds retain the OS lock and reserve the next output directory until consumed.
    writer_lock: Option<Mutex<Arc<File>>>,
}

// Compile-time guarantee that `Database` can live inside `Arc<RwLock<Database>>` for 100% concurrent reads!
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Database>();
};

impl Database {
    /// Open an existing `.pddb` directory or initialize a brand-new one.
    pub fn open_or_create(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_internal_with_progress(path.as_ref(), false, None)
    }

    /// Open an existing `.pddb` directory (or create it) while reporting per-segment progress.
    pub fn open_or_create_with_progress(
        path: impl AsRef<Path>,
        progress: Option<Arc<DbOpenProgress>>,
    ) -> Result<Self> {
        Self::open_internal_with_progress(path.as_ref(), false, progress)
    }

    /// Open an existing `.pddb` directory strictly read-only (`mmap` + SQLite read-only).
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_internal_with_progress(path.as_ref(), true, None)
    }

    /// Reads lightweight manifest metadata (`manifest.json` only on modern DBs; reconciles SQLite
    /// + live `card_overlay.log` tombstones when `ev_overlay_committed_count` is absent on legacy DBs).
    pub fn peek_manifest_meta(path: impl AsRef<Path>) -> Result<ManifestQuickMeta> {
        let root = path.as_ref();
        let manifest = read_validated_manifest(root)?;
        let ev_overlay_backfill_pending = if manifest.ev_overlay_backfill_pending {
            true
        } else if manifest.ev_overlay_committed_count.is_none()
            && manifest.overlay_committed_count != Some(0)
            && fs::metadata(root.join("card_overlay.log")).is_ok_and(|m| m.len() > 0)
        {
            let meta = MetaStore::open_or_create(&root.join("meta.sqlite"), true)?;
            let tombstoned = meta.load_tombstoned_uploads()?;
            let sqlite_ev_for_gen = meta.get_ev_overlay_committed_for_gen()?;
            drop(meta);
            let (_, card_overlays_live) = DedupStore::live_overlay_checksum_and_count_from_path_bounded(
                &root.join("card_overlay.log"),
                &tombstoned,
                manifest.overlay_committed_count,
            )?;
            let eff_ev_ov = effective_ev_overlay_committed_count(&manifest, sqlite_ev_for_gen);
            effective_ev_overlay_backfill_pending(
                manifest.ev_overlay_backfill_pending,
                card_overlays_live,
                eff_ev_ov,
            )
        } else {
            false
        };
        Ok(ManifestQuickMeta {
            format_version: manifest.format_version,
            active_segments: manifest.active_segments.len(),
            summary_dirty: manifest.summary_dirty,
            ev_overlay_backfill_pending,
            header_backfill_version: manifest.header_backfill_version,
        })
    }

    /// Ultra-fast summary for inactive databases on disk (reads `manifest.json`, 128-byte
    /// segment `header.bin` files, and 3 `COUNT(*)` SQLite queries; NEVER opens `dedup.idx`,
    /// NEVER calls `load_all_players()`, and estimates disk size without walking >64 segments).
    pub fn read_lightweight_summary(path: impl AsRef<Path>) -> Result<LightweightDbSummary> {
        let root = path.as_ref();
        let manifest_path = root.join("manifest.json");
        let manifest = read_validated_manifest(root)?;
        ensure_manifest_compaction_clean(&manifest_path, &manifest)?;
        validate_active_segment_ids(&manifest.active_segments, &manifest_path)?;

        let meta_path = root.join("meta.sqlite");
        let meta = MetaStore::open_or_create(&meta_path, true)?;
        let applied_seq = meta.get_last_applied_upload_commit_seq()?;
        ensure_pending_upload_reconciled(&manifest_path, &manifest, applied_seq)?;
        let tombstoned = meta.load_tombstoned_uploads()?;
        let (uploads_count, tombstoned_uploads_count) = meta.count_uploads()?;
        let quarantined_hands = meta.count_quarantine()?;

        let segments_dir = root.join("segments");
        let has_tombstones = !tombstoned.is_empty();
        let check_backfill = manifest.header_backfill_version < CURRENT_HEADER_BACKFILL_VERSION;
        let mut needs_formats_backfill = false;
        let mut total_hands = 0u64;
        let mut tombstoned_hands = 0u64;
        let mut total_events = 0u64;
        let mut total_player_hands = 0u64;
        let mut min_ts: Option<i64> = None;
        let mut max_ts: Option<i64> = None;
        let mut gt_counts = [0u64; 5];
        let mut fmt_counts = [0u64; 12];
        let mut all_seg_hands: Vec<(u32, u64)> = Vec::with_capacity(manifest.active_segments.len());

        let cur_root_hash = root_path_hash(root);
        let db_uuid = if manifest.db_uuid.is_empty() {
            legacy_db_uuid(root, manifest.created_at)
        } else if manifest.origin_root_hash.is_empty() || manifest.origin_root_hash != cur_root_hash
        {
            format!(
                "{:032x}",
                xxhash_rust::xxh3::xxh3_128(
                    format!("{}:{}", manifest.db_uuid, cur_root_hash).as_bytes()
                )
            )
        } else {
            manifest.db_uuid.clone()
        };
        let mut sig_buf = hash_snapshot_sig_header(&db_uuid, &manifest, manifest.active_segments.len());

        for &seg_id in &manifest.active_segments {
            let dir = segments_dir.join(segment_dir_name(seg_id));
            let hdr = read_segment_header(&dir)?;
            validate_segment_header_against_manifest(
                seg_id,
                &hdr,
                manifest.segment_bindings.get(&seg_id),
                &dir,
            )?;
            all_seg_hands.push((seg_id, hdr.n_hands));
            push_snapshot_seg_header(&mut sig_buf, &hdr);

            if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                tombstoned_hands += hdr.n_hands;
                continue;
            }
            if check_backfill
                && !needs_formats_backfill
                && segment_needs_header_backfill_mask(&hdr)
                && dir.join("raw_blocks.zst").is_file()
            {
                needs_formats_backfill = true;
            }
            // Fast O(1) header path whenever the segment is intact (zero file scans!).
            // Even when a compacted segment (`upload_id == 0`) has mixed game/format bits,
            // attribute its bitmask cleanly without mapping multi-GB `hands.bin` on startup!
            total_hands += hdr.n_hands;
            total_events += hdr.n_events;
            total_player_hands += hdr.n_player_hands;
            if hdr.n_hands > 0 {
                min_ts = Some(min_ts.map_or(hdr.min_timestamp_utc, |m| m.min(hdr.min_timestamp_utc)));
                max_ts = Some(max_ts.map_or(hdr.max_timestamp_utc, |m| m.max(hdr.max_timestamp_utc)));

                let gmask = hdr.game_mask;
                if gmask.count_ones() == 1 {
                    let idx = gmask.trailing_zeros() as usize;
                    if idx < gt_counts.len() {
                        gt_counts[idx] += hdr.n_hands;
                    }
                } else if gmask != 0 {
                    // Mixed-game segment: split evenly across present game bits for card preview
                    // (exact per-hand counts are computed once the DB is opened/activated).
                    let bits = gmask.count_ones() as u64;
                    let share = (hdr.n_hands / bits).max(1);
                    for i in 0..gt_counts.len() {
                        if (gmask & (1u32 << i)) != 0 {
                            gt_counts[i] += share;
                        }
                    }
                }

                let fmask = hdr.format_mask;
                if fmask.count_ones() == 1 {
                    let idx = fmask.trailing_zeros() as usize;
                    if idx < fmt_counts.len() {
                        fmt_counts[idx] += hdr.n_hands;
                    }
                } else if fmask != 0 {
                    let bits = fmask.count_ones() as u64;
                    let share = (hdr.n_hands / bits).max(1);
                    for i in 0..fmt_counts.len() {
                        if (fmask & (1u32 << i)) != 0 {
                            fmt_counts[i] += share;
                        }
                    }
                }
            }
        }
        let unique_players = meta.count_live_players(total_hands > 0)?;
        let sqlite_ev_for_gen = meta.get_ev_overlay_committed_for_gen()?;
        let summary_gen = meta.get_summary_generation()?;
        let summary_count = meta.count_player_summaries()?;
        let sqlite_summary_dirty = meta.get_summary_dirty_flag()?;
        drop(meta);

        let mut tomb: Vec<u32> = tombstoned.iter().copied().collect();
        tomb.sort_unstable();
        sig_buf.extend_from_slice(&(tomb.len() as u64).to_le_bytes());
        for id in tomb {
            sig_buf.extend_from_slice(&id.to_le_bytes());
        }
        let ov_path = root.join("card_overlay.log");
        let (ov_checksum, card_overlays_live) =
            DedupStore::live_overlay_checksum_and_count_from_path_bounded(
                &ov_path,
                &tombstoned,
                manifest.overlay_committed_count,
            )?;
        sig_buf.extend_from_slice(&ov_checksum.to_le_bytes());
        let eff_ev_ov = effective_ev_overlay_committed_count(&manifest, sqlite_ev_for_gen);
        let ev_ov_checksum = DedupStore::live_ev_overlay_checksum_from_path_bounded(
            &root.join("ev_overlay.log"),
            &tombstoned,
            eff_ev_ov,
        )?;
        if ev_ov_checksum != 0 {
            sig_buf.extend_from_slice(&ev_ov_checksum.to_le_bytes());
        }
        let db_snapshot_sig = format!("{:016x}", xxhash_rust::xxh3::xxh3_64(&sig_buf));
        let disk_bytes =
            estimate_dir_disk_bytes_fast_weighted(root, &manifest.active_segments, Some(&all_seg_hands));

        let mut game_type_counts: Vec<(u8, u64)> = gt_counts
            .iter()
            .enumerate()
            .filter(|&(_, &c)| c > 0)
            .map(|(i, &c)| (i as u8, c))
            .collect();
        game_type_counts.sort_by(|a, b| b.1.cmp(&a.1));

        let mut game_format_counts: Vec<(u8, u64)> = fmt_counts
            .iter()
            .enumerate()
            .filter(|&(_, &c)| c > 0)
            .map(|(i, &c)| (i as u8, c))
            .collect();
        game_format_counts.sort_by(|a, b| b.1.cmp(&a.1));

        Ok(LightweightDbSummary {
            stats: DbStatsSummary {
                path: root.display().to_string(),
                format_version: manifest.format_version,
                active_segments: manifest.active_segments.len(),
                total_hands,
                tombstoned_hands,
                total_events,
                total_player_hands,
                unique_players,
                uploads_count,
                tombstoned_uploads_count,
                quarantined_hands,
                card_overlays_live,
                min_timestamp_utc: min_ts,
                max_timestamp_utc: max_ts,
                disk_bytes,
            },
            db_uuid,
            db_snapshot_sig,
            game_type_counts,
            game_format_counts,
            summary_dirty: compute_summary_dirty_state(
                &manifest,
                summary_gen,
                summary_count,
                sqlite_summary_dirty,
            ),
            ev_overlay_backfill_pending: effective_ev_overlay_backfill_pending(
                manifest.ev_overlay_backfill_pending,
                card_overlays_live,
                eff_ev_ov,
            ),
            needs_formats_backfill,
        })
    }

    fn open_internal_with_progress(
        root: &Path,
        read_only: bool,
        progress: Option<Arc<DbOpenProgress>>,
    ) -> Result<Self> {
        let segments_dir = root.join("segments");
        let quarantine_dir = root.join("quarantine");
        let manifest_path = root.join("manifest.json");
        let meta_path = root.join("meta.sqlite");
        let dedup_path = root.join("dedup.idx");
        let overlay_path = root.join("card_overlay.log");

        let _write_lock = if !read_only {
            fs::create_dir_all(&segments_dir)?;
            fs::create_dir_all(&quarantine_dir)?;
            let lock_path = root.join(".write.lock");
            let lock_file = fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(&lock_path)?;
            match lock_file.try_lock() {
                Ok(()) => Some(lock_file),
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(StorageError::Busy(format!(
                        "database '{}' is already open for writing by another process — close Bulochka-h5 or switch active DB before writing",
                        root.display()
                    )));
                }
                Err(fs::TryLockError::Error(err)) => return Err(StorageError::Io(err)),
            }
        } else {
            if !manifest_path.exists() {
                return Err(StorageError::NotFound(format!(
                    "database manifest not found at {}",
                    manifest_path.display()
                )));
            }
            None
        };

        let mut manifest = if manifest_path.exists() {
            read_validated_manifest(root)?
        } else {
            let mut m = DbManifest::new();
            m.origin_root_hash = root_path_hash(root);
            let json = serde_json::to_vec_pretty(&m)?;
            atomic_write_file(&manifest_path, &json)?;
            m
        };
        let cur_root_hash = root_path_hash(root);
        if !read_only {
            let mut changed = false;
            if manifest.db_uuid.is_empty() {
                manifest.db_uuid = generate_db_uuid();
                manifest.write_revision = generate_db_uuid();
                manifest.origin_root_hash = cur_root_hash;
                changed = true;
            } else if manifest.origin_root_hash.is_empty() {
                // Legacy unanchored manifest with pre-existing UUID: re-mint DB UUID & revision so forked copies never share identity.
                manifest.db_uuid = generate_db_uuid();
                manifest.write_revision = generate_db_uuid();
                manifest.origin_root_hash = cur_root_hash;
                changed = true;
            } else if manifest.origin_root_hash != cur_root_hash {
                manifest.db_uuid = generate_db_uuid();
                manifest.write_revision = generate_db_uuid();
                manifest.origin_root_hash = cur_root_hash;
                changed = true;
            } else if manifest.write_revision.is_empty() {
                manifest.write_revision = generate_db_uuid();
                changed = true;
            }
            if changed {
                let json = serde_json::to_vec_pretty(&manifest)?;
                atomic_write_file(&manifest_path, &json)?;
            }
        } else if manifest.db_uuid.is_empty() {
            manifest.db_uuid = legacy_db_uuid(root, manifest.created_at);
        } else if manifest.origin_root_hash.is_empty() || manifest.origin_root_hash != cur_root_hash {
            // Unanchored or copied read-only DB: bind effective UUID to canonical root path so copied files cannot collide with the original.
            manifest.db_uuid = format!(
                "{:032x}",
                xxhash_rust::xxh3::xxh3_128(
                    format!("{}:{}", manifest.db_uuid, cur_root_hash).as_bytes()
                )
            );
        }

        let was_compaction_pending = manifest.compaction_dedup_pending;
        if was_compaction_pending {
            if read_only {
                ensure_manifest_compaction_clean(&manifest_path, &manifest)?;
            }
            dedup::promote_compacted_tmp_files(
                &dedup_path,
                &overlay_path,
                manifest.compaction_remove_masks,
                manifest.compaction_pending_hashes.as_ref(),
                manifest.manifest_generation,
            )?;
        } else if !read_only {
            dedup::cleanup_orphan_compacted_tmp_files(&dedup_path, &overlay_path);
        }

        validate_active_segment_ids(&manifest.active_segments, &manifest_path)?;
        validate_manifest_next_segment_id(&manifest, &manifest_path)?;

        let cancel_ref = progress.as_ref().map(|p| &p.cancel);
        let mut meta = MetaStore::open_or_create(&meta_path, read_only)?;
        let mut pending_upload_cleared = false;
        if let Some(ref puc) = manifest.pending_upload_commit.clone() {
            let applied_seq = meta.get_last_applied_upload_commit_seq()?;
            if puc.seq > applied_seq {
                if read_only {
                    ensure_pending_upload_reconciled(&manifest_path, &manifest, applied_seq)?;
                }
                let mut q_rows: Vec<(String, String, String)> =
                    Vec::with_capacity(puc.quarantined_in_chunk as usize);
                if puc.quarantined_in_chunk > 0
                    || puc.quarantine_jsonl_committed_bytes > puc.quarantine_jsonl_prev_bytes
                {
                    let q_file_path = quarantine_dir.join(format!("upload_{:06}.jsonl", puc.upload_id));
                    if !q_file_path.exists() {
                        return Err(StorageError::Corrupt {
                            path: q_file_path,
                            detail: "missing quarantine JSONL required by pending_upload_commit".into(),
                        });
                    }
                    let mut qf = File::open(&q_file_path)?;
                    let file_len = qf.metadata()?.len();
                    if puc.quarantine_jsonl_committed_bytes < puc.quarantine_jsonl_prev_bytes
                        || file_len < puc.quarantine_jsonl_committed_bytes
                    {
                        return Err(StorageError::Corrupt {
                            path: q_file_path,
                            detail: format!(
                                "truncated quarantine JSONL: file len {file_len} < committed byte offset {}",
                                puc.quarantine_jsonl_committed_bytes
                            ),
                        });
                    }
                    let slice_len =
                        (puc.quarantine_jsonl_committed_bytes - puc.quarantine_jsonl_prev_bytes) as usize;
                    let mut raw_slice = vec![0u8; slice_len];
                    use std::io::{Read as _, Seek as _, SeekFrom};
                    qf.seek(SeekFrom::Start(puc.quarantine_jsonl_prev_bytes))?;
                    qf.read_exact(&mut raw_slice)?;
                    if let Some(ref expected_slice_hash) = puc.quarantine_jsonl_slice_hash {
                        let actual_slice_hash =
                            format!("{:016x}", xxhash_rust::xxh3::xxh3_64(&raw_slice));
                        if actual_slice_hash != *expected_slice_hash {
                            return Err(StorageError::Corrupt {
                                path: q_file_path.clone(),
                                detail: format!(
                                    "pending quarantine JSONL slice hash mismatch ({actual_slice_hash} != expected {expected_slice_hash})"
                                ),
                            });
                        }
                    }
                    let slice_str = std::str::from_utf8(&raw_slice).map_err(|e| StorageError::Corrupt {
                        path: q_file_path.clone(),
                        detail: format!("invalid UTF-8 in pending quarantine JSONL slice: {e}"),
                    })?;
                    for line in slice_str.lines().filter(|l| !l.trim().is_empty()) {
                        let v: serde_json::Value =
                            serde_json::from_str(line).map_err(|e| StorageError::Corrupt {
                                path: q_file_path.clone(),
                                detail: format!("malformed pending quarantine JSONL record: {e}"),
                            })?;
                        let rec_upload_id = v
                            .get("upload_id")
                            .and_then(|x| x.as_u64())
                            .ok_or_else(|| StorageError::Corrupt {
                                path: q_file_path.clone(),
                                detail: "pending quarantine JSONL missing upload_id".into(),
                            })?;
                        if rec_upload_id != u64::from(puc.upload_id) {
                            return Err(StorageError::Corrupt {
                                path: q_file_path.clone(),
                                detail: format!(
                                    "pending quarantine JSONL upload_id {rec_upload_id} != expected {}",
                                    puc.upload_id
                                ),
                            });
                        }
                        let rec_source_path = v
                            .get("source_path")
                            .and_then(|s| s.as_str())
                            .ok_or_else(|| StorageError::Corrupt {
                                path: q_file_path.clone(),
                                detail: "pending quarantine JSONL missing source_path".into(),
                            })?;
                        if rec_source_path != puc.source_path {
                            return Err(StorageError::Corrupt {
                                path: q_file_path.clone(),
                                detail: format!(
                                    "pending quarantine JSONL source_path {:?} != expected {:?}",
                                    rec_source_path, puc.source_path
                                ),
                            });
                        }
                        let room_hint = v
                            .get("room_hint")
                            .and_then(|s| s.as_str())
                            .ok_or_else(|| StorageError::Corrupt {
                                path: q_file_path.clone(),
                                detail: "pending quarantine JSONL missing room_hint".into(),
                            })?
                            .to_string();
                        let reason_str = v
                            .get("reason")
                            .and_then(|s| s.as_str())
                            .ok_or_else(|| StorageError::Corrupt {
                                path: q_file_path.clone(),
                                detail: "pending quarantine JSONL missing reason".into(),
                            })?
                            .to_string();
                        let raw_snippet = v
                            .get("raw_snippet")
                            .and_then(|s| s.as_str())
                            .ok_or_else(|| StorageError::Corrupt {
                                path: q_file_path.clone(),
                                detail: "pending quarantine JSONL missing raw_snippet".into(),
                            })?
                            .to_string();
                        q_rows.push((room_hint, reason_str, raw_snippet));
                    }
                    if q_rows.len() as u64 != puc.quarantined_in_chunk {
                        return Err(StorageError::Corrupt {
                            path: q_file_path,
                            detail: format!(
                                "pending quarantine JSONL row count {} != expected {}",
                                q_rows.len(),
                                puc.quarantined_in_chunk
                            ),
                        });
                    }
                }
                let rec = UploadRecord {
                    upload_id: puc.upload_id,
                    created_at: puc.created_at,
                    source_path: puc.source_path.clone(),
                    rooms_json: puc.rooms_json.clone(),
                    hands_parsed: puc.hands_parsed,
                    hands_inserted: puc.hands_inserted,
                    hands_deduped: puc.hands_deduped,
                    cards_merged: puc.cards_merged,
                    hands_quarantined: puc.hands_quarantined,
                    tombstoned: false,
                };
                meta.reconcile_pending_upload_commit(
                    &rec,
                    &q_rows,
                    puc.quarantine_prev_sqlite_count,
                    puc.seq,
                )?;
            }
            if !read_only {
                manifest.pending_upload_commit = None;
                pending_upload_cleared = true;
            }
        }
        let sqlite_ev_for_gen = meta.get_ev_overlay_committed_for_gen()?;
        let eff_ev_ov_limit = effective_ev_overlay_committed_count(&manifest, sqlite_ev_for_gen);
        let (ov_limit, ev_ov_limit) = (manifest.overlay_committed_count, eff_ev_ov_limit);
        let mut dedup = DedupStore::open_or_create_cancellable_with_limits(
            dedup_path.clone(),
            overlay_path,
            read_only,
            ov_limit,
            ev_ov_limit,
            cancel_ref,
        )?;
        if let Some(committed_cnt) = manifest.dedup_committed_count {
            let on_disk_dedup = dedup.on_disk_entry_count();
            if on_disk_dedup < committed_cnt {
                return Err(StorageError::Corrupt {
                    path: dedup_path,
                    detail: format!(
                        "dedup.idx truncated: {on_disk_dedup} entries on disk < manifest dedup_committed_count {committed_cnt}"
                    ),
                });
            }
            if !read_only {
                dedup.truncate_to_committed(committed_cnt)?;
            }
        }

        // Reconcile next_upload_id with meta.sqlite
        let max_sql_upload = meta.max_upload_id()?;
        if manifest.next_upload_id <= max_sql_upload {
            manifest.next_upload_id = max_sql_upload.saturating_add(1);
        }

        if progress
            .as_ref()
            .is_some_and(|p| p.cancel.load(Ordering::Relaxed))
        {
            return Err(StorageError::Cancelled);
        }

        let tombstoned_uploads = meta.load_tombstoned_uploads()?;
        if was_compaction_pending && !read_only {
            if !tombstoned_uploads.is_empty() {
                let purged_ids: Vec<u32> = tombstoned_uploads.iter().copied().collect();
                meta.delete_hand_accounting_ext_for_uploads(&purged_ids)?;
            }
            let ov_cnt = dedup.on_disk_overlay_count();
            let ev_cnt = dedup.on_disk_ev_overlay_count();
            meta.set_ev_overlay_committed_for_gen(manifest.manifest_generation, ev_cnt)?;
            if !manifest.summary_dirty
                && !meta.get_summary_dirty_flag()?
                && !manifest.ev_overlay_backfill_pending
            {
                let prev_sum_gen = meta.get_summary_generation()?;
                if prev_sum_gen == Some(manifest.manifest_generation.saturating_sub(1))
                    || prev_sum_gen == Some(manifest.manifest_generation)
                {
                    meta.set_summary_generation(manifest.manifest_generation)?;
                }
            }
            manifest.overlay_committed_count = Some(ov_cnt);
            manifest.ev_overlay_committed_count = Some(ev_cnt);
            manifest.compaction_dedup_pending = false;
            manifest.compaction_remove_masks = false;
            manifest.compaction_pending_hashes = None;
            manifest.updated_at = now_unix_secs();
            stamp_manifest_mutation(root, &mut manifest);
            let json = serde_json::to_vec_pretty(&manifest)?;
            atomic_write_file(&manifest_path, &json)?;
        } else if pending_upload_cleared && !read_only {
            manifest.updated_at = now_unix_secs();
            stamp_manifest_mutation(root, &mut manifest);
            let json = serde_json::to_vec_pretty(&manifest)?;
            atomic_write_file(&manifest_path, &json)?;
        }

        let seg_count = manifest.active_segments.len();
        if let Some(ref p) = progress {
            p.segments_total.store(seg_count, Ordering::Relaxed);
            p.segments_done.store(0, Ordering::Relaxed);
        }

        // Open large multi-segment databases (100M–500M hands, thousands of segments) in parallel
        // using a bounded pool (up to 8 threads) while preserving exact manifest segment order
        // and short-circuiting cooperatively on `progress.cancel`!
        let (segments, prewarmed_rooms): (Vec<SegmentReader>, Option<PlayerRoomsLookup>) =
            if seg_count >= 16 {
                let n_threads = std::thread::available_parallelism()
                    .map(|n| (n.get() / 2).clamp(2, 8))
                    .unwrap_or(4);
                let pool = rayon::ThreadPoolBuilder::new()
                    .num_threads(n_threads)
                    .build()
                    .ok();
                let open_one = |&seg_id: &u32| -> Result<SegmentReader> {
                    if progress
                        .as_ref()
                        .is_some_and(|p| p.cancel.load(Ordering::Relaxed))
                    {
                        return Err(StorageError::Cancelled);
                    }
                    let dir = segments_dir.join(segment_dir_name(seg_id));
                    let reader = SegmentReader::open(dir)?;
                    validate_segment_reader_against_manifest(
                        seg_id,
                        &reader,
                        manifest.segment_bindings.get(&seg_id),
                    )?;
                    if let Some(ref p) = progress {
                        p.segments_done.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(reader)
                };
                std::thread::scope(|s| -> Result<(Vec<SegmentReader>, Option<PlayerRoomsLookup>)> {
                    let rooms_handle = s.spawn(|| {
                        meta.list_player_rooms_and_name_hashes()
                            .ok()
                            .map(|rows| PlayerRoomsLookup::from_rows_with_names(&rows))
                    });
                    let opened: Result<Vec<SegmentReader>> = if let Some(pool) = pool {
                        pool.install(|| manifest.active_segments.par_iter().map(open_one).collect())
                    } else {
                        manifest.active_segments.iter().map(open_one).collect()
                    };
                    let pre = rooms_handle.join().ok().flatten();
                    Ok((opened?, pre))
                })?
            } else {
                let mut opened = Vec::with_capacity(seg_count);
                for &seg_id in &manifest.active_segments {
                    if progress
                        .as_ref()
                        .is_some_and(|p| p.cancel.load(Ordering::Relaxed))
                    {
                        return Err(StorageError::Cancelled);
                    }
                    let dir = segments_dir.join(segment_dir_name(seg_id));
                    let reader = SegmentReader::open(dir)?;
                    validate_segment_reader_against_manifest(
                        seg_id,
                        &reader,
                        manifest.segment_bindings.get(&seg_id),
                    )?;
                    if let Some(ref p) = progress {
                        p.segments_done.fetch_add(1, Ordering::Relaxed);
                    }
                    opened.push(reader);
                }
                (opened, None)
            };

        let summary_gen = meta.get_summary_generation()?;
        let max_segment_hand_uid = segments
            .iter()
            .filter_map(|s| s.hand_uid_range().map(|(_, hi)| hi))
            .max()
            .unwrap_or(0);
        if max_segment_hand_uid > 0 && manifest.next_hand_uid <= max_segment_hand_uid {
            return Err(StorageError::Corrupt {
                path: manifest_path,
                detail: format!(
                    "manifest next_hand_uid {} <= max segment hand_uid {max_segment_hand_uid}",
                    manifest.next_hand_uid
                ),
            });
        }
        let summary_count = meta.count_player_summaries()?;
        let sqlite_summary_dirty = meta.get_summary_dirty_flag()?;
        let summary_dirty_on_open =
            compute_summary_dirty_state(&manifest, summary_gen, summary_count, sqlite_summary_dirty);
        let player_rooms_cache = OnceLock::new();
        if let Some(lk) = prewarmed_rooms {
            let _ = player_rooms_cache.set(lk);
        }
        let mut db = Self {
            instance_id: next_db_instance_id(),
            root: root.to_path_buf(),
            read_only,
            manifest,
            meta,
            dedup,
            segments,
            segment_idx_by_id: HashMap::new(),
            segment_uid_ends: None,
            tombstoned_uploads,
            player_cache: None,
            player_by_id: OnceLock::new(),
            player_point_cache: RwLock::new(HashMap::new()),
            player_rooms_cache,
            player_rooms_init: Mutex::new(()),
            verified_csr_room_segs: std::array::from_fn(|_| RwLock::new(HashSet::new())),
            verified_scan_hands_segs: std::array::from_fn(|_| RwLock::new(HashSet::new())),
            validated_pid_hands: std::array::from_fn(|_| RwLock::new(HashSet::new())),
            validated_full_room_segs: RwLock::new(HashSet::new()),
            active_uploads: HashMap::new(),
            pending_finishes: HashMap::new(),
            quarantine_seen: None,
            cached_disk_bytes: AtomicU64::new(DISK_BYTES_UNSET),
            live_counts: OnceLock::new(),
            summary_dirty_on_open,
            pending_commit_recovery_required: false,
            #[cfg(test)]
            fail_manifest_restore_once: false,
            #[cfg(test)]
            fail_log_rollback_once: false,
            #[cfg(test)]
            fail_ev_overlay_commit_once: false,
            tourney_s0_cache: RwLock::new(None),
            subject_s0_cache: RwLock::new(None),
            mystery_bounty_starts_cache: RwLock::new(None),
            writer_lock: _write_lock.map(|file| Mutex::new(Arc::new(file))),
        };
        db.rebuild_segment_idx_map();

        const SYNC_EV_BACKFILL_MAX_HANDS: u64 = 1_000_000;
        const SYNC_EV_BACKFILL_MAX_OVERLAYS: u64 = 5_000;

        let live_ov_cnt = db.dedup.live_overlay_count(&db.tombstoned_uploads);
        let eff_ev_pending = effective_ev_overlay_backfill_pending(
            db.manifest.ev_overlay_backfill_pending,
            live_ov_cnt,
            eff_ev_ov_limit,
        );
        let needs_ev_backfill = live_ov_cnt > 0 && eff_ev_pending;

        let will_rebuild_summaries;
        if !read_only {
            let defer_ev_backfill = needs_ev_backfill
                && (db.fast_live_hand_count() > SYNC_EV_BACKFILL_MAX_HANDS
                    || live_ov_cnt > SYNC_EV_BACKFILL_MAX_OVERLAYS);

            will_rebuild_summaries = db.fast_live_hand_count() <= 1_000_000
                && !defer_ev_backfill
                && (db.manifest.summary_dirty
                    || db.summary_dirty_on_open
                    || (db.meta.count_player_summaries()? == 0 && db.has_any_live_hands()));

            // Always anchor committed overlay bounds and `ev_overlay_backfill_pending` BEFORE running
            // backfill so a mid-backfill crash truncates the uncommitted log tail and retries cleanly.
            let on_disk_ov = db.dedup.on_disk_overlay_count();
            let on_disk_ev = db.dedup.on_disk_ev_overlay_count();
            let mut anchor_dirty = false;
            if db.manifest.overlay_committed_count.is_none() {
                db.manifest.overlay_committed_count = Some(on_disk_ov);
                anchor_dirty = true;
            }
            if db.manifest.ev_overlay_committed_count.is_none()
                || db.manifest.ev_overlay_committed_count.is_some_and(|mc| on_disk_ev > mc)
            {
                db.manifest.ev_overlay_committed_count = Some(on_disk_ev);
                anchor_dirty = true;
            }
            if needs_ev_backfill && !db.manifest.ev_overlay_backfill_pending {
                db.manifest.ev_overlay_backfill_pending = true;
                anchor_dirty = true;
            } else if live_ov_cnt == 0 && db.manifest.ev_overlay_backfill_pending {
                db.manifest.ev_overlay_backfill_pending = false;
                anchor_dirty = true;
            }
            if anchor_dirty {
                db.save_manifest()?;
            }

            if needs_ev_backfill && !defer_ev_backfill {
                db.backfill_missing_ev_overlays_cancellable(!will_rebuild_summaries, cancel_ref)?;
            }
        } else {
            // Read-only opens must never mutate manifest.json on disk, yet must still reflect the
            // effective pending EV backfill state in memory for legacy manifests missing EV counts.
            if eff_ev_pending {
                db.manifest.ev_overlay_backfill_pending = true;
            }
            will_rebuild_summaries = false;
        }

        // Auto-backfill `player_summary` when opening an older v1 DB or recovering from an interrupted import.
        // NEVER run a synchronous full-DB rebuild inside `open` for databases > 1M hands (a 270M-hand DB
        // would stall startup for hours).
        if will_rebuild_summaries {
            db.rebuild_player_summary_cancellable(cancel_ref)?;
            if db.manifest.summary_dirty || db.summary_dirty_on_open {
                db.manifest.summary_dirty = false;
                db.summary_dirty_on_open = false;
                db.save_manifest()?;
            }
        }

        Ok(db)
    }

    fn live_counts_snapshot(&self) -> &CachedLiveCounts {
        self.live_counts.get_or_init(|| self.compute_live_counts())
    }

    fn compute_live_counts(&self) -> CachedLiveCounts {
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let all_segments_live = !has_tombstones;
        let mut live_hands = 0u64;
        let mut tombstoned_hands = 0u64;
        let mut live_events = 0u64;
        let mut live_player_hands = 0u64;
        let mut min_ts: Option<i64> = None;
        let mut max_ts: Option<i64> = None;
        let mut guaranteed_live_segments = HashSet::new();

        for seg in &self.segments {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && self.tombstoned_uploads.contains(&hdr.upload_id)
            {
                tombstoned_hands += hdr.n_hands;
                continue;
            }
            if !has_tombstones || hdr.upload_id != 0 {
                live_hands += hdr.n_hands;
                live_events += hdr.n_events;
                live_player_hands += hdr.n_player_hands;
                if hdr.n_hands > 0 {
                    min_ts = Some(min_ts.map_or(hdr.min_timestamp_utc, |m| m.min(hdr.min_timestamp_utc)));
                    max_ts = Some(max_ts.map_or(hdr.max_timestamp_utc, |m| m.max(hdr.max_timestamp_utc)));
                }
                if has_tombstones {
                    guaranteed_live_segments.insert(hdr.segment_id);
                }
            } else {
                let mut seg_all_live = true;
                for h in seg.hands() {
                    if self.tombstoned_uploads.contains(&h.upload_id) {
                        tombstoned_hands += 1;
                        seg_all_live = false;
                    } else {
                        live_hands += 1;
                        live_events += h.event_count as u64;
                        live_player_hands += h.n_players as u64;
                        min_ts = Some(min_ts.map_or(h.timestamp_utc, |m| m.min(h.timestamp_utc)));
                        max_ts = Some(max_ts.map_or(h.timestamp_utc, |m| m.max(h.timestamp_utc)));
                    }
                }
                if seg_all_live {
                    guaranteed_live_segments.insert(hdr.segment_id);
                }
            }
        }

        CachedLiveCounts {
            live_hands,
            tombstoned_hands,
            live_events,
            live_player_hands,
            min_ts,
            max_ts,
            all_segments_live,
            guaranteed_live_segments,
        }
    }

    /// Cached O(1) live hand count from segment headers (recomputed only on commit/rollback/compaction).
    pub fn fast_live_hand_count(&self) -> u64 {
        self.live_counts_snapshot().live_hands
    }

    /// Cached O(1) live player-hand count (total dealt seats across live hands, matching `HANDS`).
    pub fn fast_live_player_hand_count(&self) -> u64 {
        self.live_counts_snapshot().live_player_hands
    }

    /// Ensures the dedup index is loaded AND `dedup_masks.bin` is backfilled for legacy pre-v5.0.7
    /// databases (one-time parallel segment scan, ~1–3s for 10M hands), then returns a zero-copy
    /// [`DedupReadHandle`] that import workers use to fast-skip live duplicates at 100k+ hands/s.
    pub fn prepare_dedup_prefilter(&mut self) -> Result<DedupReadHandle> {
        self.require_writable()?;
        self.dedup.ensure_dedup_loaded()?;
        if self.dedup.masks_need_backfill() && !self.segments.is_empty() {
            self.backfill_dedup_masks()?;
        }
        let counts = self.live_counts_snapshot();
        let mut segment_hands = HashMap::with_capacity(self.segments.len());
        for seg in &self.segments {
            if let Some(mmap) = seg.hands_mmap_arc() {
                segment_hands.insert(seg.segment_id(), mmap);
            }
        }
        let ev_backfill_pending_uids = if self.manifest.ev_overlay_backfill_pending {
            let pending = self
                .dedup
                .unbackfilled_card_overlay_hand_uids(&self.tombstoned_uploads);
            (!pending.is_empty()).then(|| Arc::new(pending))
        } else {
            None
        };
        Ok(self.dedup.read_handle(
            counts.all_segments_live,
            counts.guaranteed_live_segments.clone(),
            segment_hands,
            ev_backfill_pending_uids,
        ))
    }

    /// One-time parallel scan over all active segments to materialize `dedup_masks.bin` (2 B/hand),
    /// folding in any live `card_overlay.log` hole cards.
    fn backfill_dedup_masks(&mut self) -> Result<u64> {
        let pool_threads = std::thread::available_parallelism()
            .map(|n| (n.get() / 4).clamp(2, 6))
            .unwrap_or(4);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(pool_threads)
            .build()
            .expect("failed to build backfill pool");

        let has_overlays = self.dedup.has_overlays() || self.dedup.has_ev_overlays();
        let ov_view = self.card_overlay_view();
        let seg_masks: Result<Vec<(u32, Vec<u64>)>> = pool.install(|| {
            self.segments
                .par_iter()
                .map(|seg| -> Result<(u32, Vec<u64>)> {
                    let hands = seg.hands();
                    let mut masks = vec![0u64; hands.len()];
                    seg.for_each_player_block_serial(|blk| {
                        for raw_rec in blk {
                            let h_idx = raw_rec.hand_local_idx as usize;
                            let Some(hand) = hands.get(h_idx) else {
                                continue;
                            };
                            let mut rec = *raw_rec;
                            if has_overlays {
                                ov_view.apply(&mut rec);
                            }
                            if rec.hole_len >= full_hole_card_count(hand.game_type) {
                                masks[h_idx] |= seat_exposed_bit(rec.seat_no);
                            }
                        }
                    })?;
                    Ok((seg.segment_id(), masks))
                })
                .collect()
        });
        let seg_masks = seg_masks?;
        let by_seg: HashMap<u32, Vec<u64>> = seg_masks.into_iter().collect();
        self.dedup.backfill_masks_from_segments(|seg_id, local_idx| {
            by_seg
                .get(&seg_id)
                .and_then(|v| v.get(local_idx as usize))
                .copied()
                .unwrap_or(0)
        })
    }

    fn has_any_live_hands(&self) -> bool {
        for seg in &self.segments {
            let hdr = seg.header();
            if hdr.n_hands == 0 {
                continue;
            }
            if hdr.upload_id != 0 && self.tombstoned_uploads.contains(&hdr.upload_id) {
                continue;
            }
            if hdr.upload_id != 0 || self.tombstoned_uploads.is_empty() {
                return true;
            }
            if seg
                .hands()
                .iter()
                .any(|h| !self.tombstoned_uploads.contains(&h.upload_id))
            {
                return true;
            }
        }
        false
    }

    /// Release lazily materialized v2 slice & LRU caches across all segments (plus lazy dedup map) to reclaim heap RAM.
    pub fn release_slice_caches(&mut self) {
        for seg in &mut self.segments {
            seg.release_slice_caches();
        }
        self.dedup.unload_dedup_index();
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Returns `true` if `player_summary` counts/flags are structurally stale (e.g. after an
    /// interrupted import or generation mismatch) and must not be trusted for O(1) hand/VPIP/PFR
    /// lookups. Legacy `ev_overlay_backfill_pending` is tracked separately via
    /// [`Self::has_ev_overlay_backfill_pending`] so O(1) seat stats stay enabled on large DBs.
    pub fn is_summary_dirty(&self) -> bool {
        self.manifest.summary_dirty || self.summary_dirty_on_open
    }

    pub fn has_ev_overlay_backfill_pending(&self) -> bool {
        self.manifest.ev_overlay_backfill_pending
    }

    pub fn has_compaction_dedup_pending(&self) -> bool {
        self.manifest.compaction_dedup_pending
    }

    pub fn needs_summary_or_ev_refresh(&self) -> bool {
        self.is_summary_dirty() || self.manifest.ev_overlay_backfill_pending
    }

    #[doc(hidden)]
    pub fn debug_force_summary_dirty_delta(&mut self, player_id: u64, hands_delta: i64) -> Result<()> {
        self.meta.apply_player_summary_deltas(&[(
            player_id,
            PlayerSummaryDelta {
                hands: hands_delta,
                ..Default::default()
            },
        )])?;
        self.summary_dirty_on_open = true;
        self.manifest.summary_dirty = true;
        Ok(())
    }

    #[doc(hidden)]
    pub fn debug_drop_player_summary_table(&mut self) -> Result<()> {
        self.meta.debug_drop_player_summary_for_test()
    }

    #[doc(hidden)]
    pub fn debug_drop_players_table(&mut self) -> Result<()> {
        self.meta.debug_drop_players_for_test()?;
        self.player_cache = None;
        self.player_by_id = OnceLock::new();
        if let Ok(mut guard) = self.player_point_cache.write() {
            guard.clear();
        }
        self.player_rooms_cache = OnceLock::new();
        Ok(())
    }

    pub fn instance_id(&self) -> u64 {
        self.instance_id
    }

    pub fn db_uuid(&self) -> &str {
        &self.manifest.db_uuid
    }

    pub fn manifest_generation(&self) -> u64 {
        self.manifest.manifest_generation
    }

    pub fn manifest(&self) -> &DbManifest {
        &self.manifest
    }

    /// Returns `true` only when an older DB has live tournament/AoF segments with raw histories
    /// created before `CURRENT_HEADER_BACKFILL_VERSION` and has not yet run header backfill.
    pub fn needs_formats_buyins_backfill(&self) -> bool {
        if self.manifest.header_backfill_version >= CURRENT_HEADER_BACKFILL_VERSION {
            return false;
        }
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        self.segments.iter().any(|seg| {
            let hdr = seg.header();
            if !segment_needs_header_backfill_mask(hdr) {
                return false;
            }
            if has_tombstones
                && hdr.upload_id != 0
                && self.tombstoned_uploads.contains(&hdr.upload_id)
            {
                return false;
            }
            seg.has_raw_text()
        })
    }

    pub fn segments(&self) -> &[SegmentReader] {
        &self.segments
    }

    /// O(1) lookup of an active segment by its `segment_id`.
    #[inline]
    pub fn segment_by_id(&self, segment_id: u32) -> Option<&SegmentReader> {
        let &idx = self.segment_idx_by_id.get(&segment_id)?;
        self.segments.get(idx)
    }

    /// Fast O(1) in-memory lookup of `(room_id, player_name)` by `player_id` (lazily populated
    /// on first call so opening a database skips loading millions of SQLite player rows up front).
    #[inline]
    pub fn player_name(&self, player_id: u64) -> Option<(Room, &str)> {
        if let Some(map) = self.player_by_id.get() {
            return map
                .get(&player_id)
                .map(|(rid, name)| (Room::from_u8(*rid), name.as_str()));
        }
        if let Ok(players) = self.meta.load_all_players() {
            let mut by_id = HashMap::with_capacity(players.len());
            for p in players {
                by_id.insert(p.player_id, (p.room_id, p.name));
            }
            let _ = self.player_by_id.set(by_id);
        }
        self.player_by_id
            .get()?
            .get(&player_id)
            .map(|(rid, name)| (Room::from_u8(*rid), name.as_str()))
    }

    /// Fast bounded O(1) lookup of `(Room, String)` by `player_id`.
    /// Uses `player_by_id` if already materialized, otherwise hits a bounded SQLite primary-key cache
    /// (`meta.get_player(player_id)`) without EVER loading millions of rows into memory.
    #[inline]
    pub fn try_player_name_owned(&self, player_id: u64) -> Result<Option<(Room, String)>> {
        if let Some(map) = self.player_by_id.get() {
            return Ok(map
                .get(&player_id)
                .map(|(rid, name)| (Room::from_u8(*rid), name.clone())));
        }
        if let Ok(guard) = self.player_point_cache.read() {
            if let Some(cached) = guard.get(&player_id) {
                return Ok(cached
                    .as_ref()
                    .map(|(rid, name)| (Room::from_u8(*rid), name.clone())));
            }
        }
        // A failed read is not a missing player. Allow a later lookup to retry.
        let fetched = self.meta.get_player(player_id)?.map(|p| (p.room_id, p.name));
        if let Ok(mut guard) = self.player_point_cache.write() {
            if guard.len() >= 65_536 {
                guard.clear();
            }
            guard.insert(player_id, fetched.clone());
        }
        Ok(fetched.map(|(rid, name)| (Room::from_u8(rid), name)))
    }

    #[inline]
    pub fn player_name_owned(&self, player_id: u64) -> Option<(Room, String)> {
        self.try_player_name_owned(player_id).ok().flatten()
    }

    /// Batch O(K) lookup of `(Room, String)` for a slice of `player_id`s without loading the full `players` table.
    pub fn player_names_batch(&self, player_ids: &[u64]) -> HashMap<u64, (Room, String)> {
        let mut out = HashMap::new();
        if player_ids.is_empty() {
            return out;
        }
        if let Some(map) = self.player_by_id.get() {
            for &pid in player_ids {
                if let Some((rid, name)) = map.get(&pid) {
                    out.insert(pid, (Room::from_u8(*rid), name.clone()));
                }
            }
            return out;
        }
        let mut misses = Vec::new();
        if let Ok(guard) = self.player_point_cache.read() {
            for &pid in player_ids {
                if pid == 0 {
                    continue;
                }
                match guard.get(&pid) {
                    Some(Some((rid, name))) => {
                        out.insert(pid, (Room::from_u8(*rid), name.clone()));
                    }
                    Some(None) => {}
                    None => misses.push(pid),
                }
            }
        } else {
            misses.extend(player_ids.iter().copied().filter(|&p| p > 0));
        }
        misses.sort_unstable();
        misses.dedup();
        if misses.is_empty() {
            return out;
        }
        let Ok(fetched) = self.meta.get_players_batch(&misses) else {
            // A single malformed row must not negative-cache all the other names.
            for pid in misses {
                if let Some(label) = self.player_name_owned(pid) {
                    out.insert(pid, label);
                }
            }
            return out;
        };
        let mut fetched_map: HashMap<u64, (u8, String)> = HashMap::with_capacity(fetched.len());
        for p in fetched {
            out.insert(p.player_id, (Room::from_u8(p.room_id), p.name.clone()));
            fetched_map.insert(p.player_id, (p.room_id, p.name));
        }
        if let Ok(mut guard) = self.player_point_cache.write() {
            if guard.len() + misses.len() >= 65_536 {
                guard.clear();
            }
            for pid in misses {
                guard.insert(pid, fetched_map.get(&pid).cloned());
            }
        }
        out
    }

    /// Fast O(1) lookup of raw `room_id` for `player_id` (propagates SQLite errors instead of masking).
    #[inline]
    pub fn player_room_id(&self, player_id: u64) -> Result<Option<u8>> {
        if player_id == 0 {
            return Ok(None);
        }
        if let Some(map) = self.player_by_id.get() {
            return Ok(map.get(&player_id).map(|&(rid, _)| rid));
        }
        if let Ok(guard) = self.player_point_cache.read() {
            if let Some(cached) = guard.get(&player_id) {
                return Ok(cached.as_ref().map(|(rid, _)| *rid));
            }
        }
        let fetched = self.meta.get_player(player_id)?.map(|p| (p.room_id, p.name));
        let rid = fetched.as_ref().map(|(r, _)| *r);
        if let Ok(mut guard) = self.player_point_cache.write() {
            if guard.len() >= 65_536 {
                guard.clear();
            }
            guard.insert(player_id, fetched);
        }
        Ok(rid)
    }

    /// Batch O(K) resolution of `player_id -> room_id` without materializing the full `players` table.
    pub fn resolve_player_rooms_batch(&self, player_ids: &[u64]) -> Result<HashMap<u64, u8>> {
        let mut out = HashMap::new();
        if player_ids.is_empty() {
            return Ok(out);
        }
        if let Some(map) = self.player_by_id.get() {
            for &pid in player_ids {
                if let Some(&(rid, _)) = map.get(&pid) {
                    out.insert(pid, rid);
                }
            }
            return Ok(out);
        }
        let mut misses = Vec::new();
        if let Ok(guard) = self.player_point_cache.read() {
            for &pid in player_ids {
                if pid == 0 {
                    continue;
                }
                match guard.get(&pid) {
                    Some(Some((rid, _))) => {
                        out.insert(pid, *rid);
                    }
                    Some(None) => {}
                    None => misses.push(pid),
                }
            }
        } else {
            misses.extend(player_ids.iter().copied().filter(|&p| p > 0));
        }
        misses.sort_unstable();
        misses.dedup();
        if misses.is_empty() {
            return Ok(out);
        }
        let fetched = self.meta.get_players_batch(&misses)?;
        let mut fetched_map: HashMap<u64, (u8, String)> = HashMap::with_capacity(fetched.len());
        for p in fetched {
            out.insert(p.player_id, p.room_id);
            fetched_map.insert(p.player_id, (p.room_id, p.name));
        }
        if let Ok(mut guard) = self.player_point_cache.write() {
            if guard.len() + misses.len() >= 65_536 {
                guard.clear();
            }
            for pid in misses {
                guard.insert(pid, fetched_map.get(&pid).cloned());
            }
        }
        Ok(out)
    }

    /// Verifies that `player_id` exists in `meta.sqlite::players` and belongs to `hand_room_id`.
    #[inline]
    pub fn validate_player_room(
        &self,
        player_id: u64,
        hand_room_id: u8,
        context: &str,
    ) -> Result<()> {
        let Some(rid) = self.player_room_id(player_id)? else {
            return Err(StorageError::Corrupt {
                path: self.root.clone(),
                detail: format!("{context}: unknown player_id {player_id}"),
            });
        };
        if rid != hand_room_id {
            return Err(StorageError::Corrupt {
                path: self.root.clone(),
                detail: format!(
                    "{context}: player_id {player_id} belongs to room {rid} ({}), but hand is room {hand_room_id} ({})",
                    Room::from_u8(rid).as_str(),
                    Room::from_u8(hand_room_id).as_str()
                ),
            });
        }
        Ok(())
    }

    /// Cached variant of [`Database::validate_player_room`] for tight multi-row loops.
    #[inline]
    pub fn validate_player_room_cached(
        &self,
        cache: &mut HashMap<u64, u8>,
        player_id: u64,
        hand_room_id: u8,
        context: &str,
    ) -> Result<()> {
        if self.player_by_id.get().is_some() {
            return self.validate_player_room(player_id, hand_room_id, context);
        }
        let rid = if let Some(&cached) = cache.get(&player_id) {
            cached
        } else {
            let fetched = self.player_room_id(player_id)?.ok_or_else(|| StorageError::Corrupt {
                path: self.root.clone(),
                detail: format!("{context}: unknown player_id {player_id}"),
            })?;
            if cache.len() >= 65_536 {
                cache.clear();
            }
            cache.insert(player_id, fetched);
            fetched
        };
        if rid != hand_room_id {
            return Err(StorageError::Corrupt {
                path: self.root.clone(),
                detail: format!(
                    "{context}: player_id {player_id} belongs to room {rid} ({}), but hand is room {hand_room_id} ({})",
                    Room::from_u8(rid).as_str(),
                    Room::from_u8(hand_room_id).as_str()
                ),
            });
        }
        Ok(())
    }

    fn invalidate_player_room_caches(&mut self) {
        self.player_rooms_cache = OnceLock::new();
        for shard in &self.verified_csr_room_segs {
            if let Ok(mut guard) = shard.write() {
                guard.clear();
            }
        }
        for shard in &self.verified_scan_hands_segs {
            if let Ok(mut guard) = shard.write() {
                guard.clear();
            }
        }
        for shard in &self.validated_pid_hands {
            if let Ok(mut guard) = shard.write() {
                guard.clear();
            }
        }
        if let Ok(mut guard) = self.validated_full_room_segs.write() {
            guard.clear();
        }
        self.invalidate_lazy_research_caches();
    }

    fn invalidate_lazy_research_caches(&self) {
        if let Ok(mut g) = self.tourney_s0_cache.write() {
            *g = None;
        }
        if let Ok(mut g) = self.subject_s0_cache.write() {
            *g = None;
        }
        if let Ok(mut g) = self.mystery_bounty_starts_cache.write() {
            *g = None;
        }
    }

    pub fn cached_tourney_s0(&self) -> Option<Arc<HashMap<(u8, u64), Units>>> {
        let sig = self.db_snapshot_sig();
        let guard = self.tourney_s0_cache.read().ok()?;
        let (cached_sig, map) = guard.as_ref()?;
        (cached_sig == &sig).then(|| Arc::clone(map))
    }

    pub fn store_tourney_s0(&self, sig: String, map: Arc<HashMap<(u8, u64), Units>>) {
        if self.db_snapshot_sig() != sig {
            return;
        }
        if let Ok(mut guard) = self.tourney_s0_cache.write() {
            *guard = Some((sig, map));
        }
    }

    pub fn cached_subject_s0(&self, subject_hash: u64) -> Option<Arc<HashMap<(u64, u8, u64), Units>>> {
        let sig = self.db_snapshot_sig();
        let guard = self.subject_s0_cache.read().ok()?;
        let (cached_sig, cached_hash, map) = guard.as_ref()?;
        (cached_sig == &sig && *cached_hash == subject_hash).then(|| Arc::clone(map))
    }

    pub fn store_subject_s0(
        &self,
        sig: String,
        subject_hash: u64,
        map: Arc<HashMap<(u64, u8, u64), Units>>,
    ) {
        if self.db_snapshot_sig() != sig {
            return;
        }
        if let Ok(mut guard) = self.subject_s0_cache.write() {
            *guard = Some((sig, subject_hash, map));
        }
    }

    pub fn cached_mystery_bounty_starts(&self) -> Option<Arc<HashMap<(u8, u64), (i64, u64)>>> {
        let sig = self.db_snapshot_sig();
        let guard = self.mystery_bounty_starts_cache.read().ok()?;
        let (cached_sig, map) = guard.as_ref()?;
        (cached_sig == &sig).then(|| Arc::clone(map))
    }

    pub fn store_mystery_bounty_starts(
        &self,
        sig: String,
        map: Arc<HashMap<(u8, u64), (i64, u64)>>,
    ) {
        if self.db_snapshot_sig() != sig {
            return;
        }
        if let Ok(mut guard) = self.mystery_bounty_starts_cache.write() {
            *guard = Some((sig, map));
        }
    }

    fn player_rooms_lookup(&self) -> Result<&PlayerRoomsLookup> {
        if let Some(lookup) = self.player_rooms_cache.get() {
            return Ok(lookup);
        }
        let _init_guard = self.player_rooms_init.lock().map_err(|_| StorageError::Corrupt {
            path: self.root.clone(),
            detail: "player_rooms_init lock poisoned".into(),
        })?;
        if let Some(lookup) = self.player_rooms_cache.get() {
            return Ok(lookup);
        }
        let rows = self.meta.list_player_rooms_and_name_hashes()?;
        let built = PlayerRoomsLookup::from_rows_with_names(&rows);
        let _ = self.player_rooms_cache.set(built);
        Ok(self
            .player_rooms_cache
            .get()
            .expect("player_rooms_cache populated"))
    }

    /// Pre-warms the immutable player-to-room lookup table before parallel segment scans.
    #[inline]
    pub fn warm_player_rooms_lookup(&self) -> Result<()> {
        let _ = self.player_rooms_lookup()?;
        Ok(())
    }

    #[inline]
    fn verify_own_segment(&self, seg: &SegmentReader) -> Result<u32> {
        let seg_id = seg.header().segment_id;
        let Some(&idx) = self.segment_idx_by_id.get(&seg_id) else {
            return Err(StorageError::Corrupt {
                path: seg.dir().to_path_buf(),
                detail: format!("segment {seg_id} does not belong to this database snapshot"),
            });
        };
        let expected = &self.segments[idx];
        if !std::ptr::eq(seg, expected) {
            return Err(StorageError::Corrupt {
                path: seg.dir().to_path_buf(),
                detail: format!(
                    "segment {} at {} does not match active database segment instance",
                    seg_id,
                    expected.dir().display()
                ),
            });
        }
        Ok(seg_id)
    }

    /// Core CSR & dictionary parity verification without full `hands.bin` hash (for single-hand UID point lookups).
    pub fn validate_segment_csr_rooms_core(&self, seg: &SegmentReader) -> Result<()> {
        let seg_id = self.verify_own_segment(seg)?;
        let hdr = seg.header();
        let csr_room_shard = &self.verified_csr_room_segs[(seg_id as usize) & 15];
        if let Ok(guard) = csr_room_shard.read() {
            if guard.contains(&seg_id) {
                return Ok(());
            }
        }
        seg.ensure_csr_valid()?;
        let seg_binding = seg.segment_binding();
        let man_binding = self.manifest.segment_bindings.get(&seg_id);
        validate_segment_csr_against_manifest(seg_id, seg, man_binding)?;
        let sidecar_dict = seg_binding
            .filter(|b| (b.flags & segment::SEGMENT_BINDING_FLAG_HAS_DICT) != 0)
            .map(|b| b.dict_hash);
        let man_dict = man_binding
            .filter(|b| !b.dict_hash.is_empty())
            .map(|b| b.dict_hash.as_str());
        if hdr.n_hands == 0 {
            if let Ok(mut guard) = csr_room_shard.write() {
                guard.insert(seg_id);
            }
            return Ok(());
        }
        let room_mask = hdr.room_mask;
        if room_mask == 0 {
            return Err(StorageError::Corrupt {
                path: self.root.clone(),
                detail: format!(
                    "segment {seg_id} header has room_mask=0 with {} hands",
                    hdr.n_hands
                ),
            });
        }
        let lookup = self.player_rooms_lookup()?;
        let check_dict = sidecar_dict.is_some() || man_dict.is_some();
        let mut dict_hasher = check_dict.then(|| {
            let mut h = xxhash_rust::xxh3::Xxh3::new();
            h.update(&(seg.player_csr().len() as u64).to_le_bytes());
            h
        });
        let mut has_untagged_csr = false;
        for e in seg.player_csr() {
            let (rid, name_hash) = if check_dict {
                let Some(pair) = lookup.get_room_and_name_hash(e.player_id) else {
                    return Err(StorageError::Corrupt {
                        path: self.root.clone(),
                        detail: format!(
                            "segment {seg_id} player_csr references unknown player_id {}",
                            e.player_id
                        ),
                    });
                };
                pair
            } else {
                let Some(rid) = lookup.get(e.player_id) else {
                    return Err(StorageError::Corrupt {
                        path: self.root.clone(),
                        detail: format!(
                            "segment {seg_id} player_csr references unknown player_id {}",
                            e.player_id
                        ),
                    });
                };
                (rid, 0)
            };
            if let Some(ref mut h) = dict_hasher {
                h.update(&e.player_id.to_le_bytes());
                h.update(&[rid]);
                h.update(&name_hash.to_le_bytes());
            }
            if rid >= 32 || (room_mask & (1u32 << (rid as u32))) == 0 {
                return Err(StorageError::Corrupt {
                    path: self.root.clone(),
                    detail: format!(
                        "segment {seg_id} cross-room player_id {} belongs to room {rid} ({}), absent from segment room_mask 0x{room_mask:x}",
                        e.player_id,
                        Room::from_u8(rid).as_str()
                    ),
                });
            }
            if (e._pad & 0x8000_0000) != 0 {
                let expected_rid = (e._pad & 0xFF) as u8;
                if rid != expected_rid {
                    return Err(StorageError::Corrupt {
                        path: self.root.clone(),
                        detail: format!(
                            "segment {seg_id} cross-room player_id {} has meta room {rid} != CSR tag room {expected_rid}",
                            e.player_id
                        ),
                    });
                }
            } else {
                has_untagged_csr = true;
            }
        }
        if let Some(h) = dict_hasher {
            let actual_dict = h.digest();
            if let Some(exp) = sidecar_dict {
                if actual_dict != exp {
                    return Err(StorageError::Corrupt {
                        path: seg.dir().join("segment_binding.bin"),
                        detail: format!(
                            "segment {seg_id} dictionary binding mismatch against meta.sqlite::players"
                        ),
                    });
                }
            }
            if let Some(exp_hex) = man_dict {
                if format!("{actual_dict:016x}") != exp_hex {
                    return Err(StorageError::Corrupt {
                        path: self.root.join("manifest.json"),
                        detail: format!(
                            "segment {seg_id} manifest dictionary binding mismatch against meta.sqlite::players"
                        ),
                    });
                }
            }
        }
        if room_mask.count_ones() > 1
            && !seg.has_hand_players_idx()
            && (has_untagged_csr || !seg.has_full_zst_integrity()?)
        {
            let hands = seg.hands();
            let mut err_msg: Option<String> = None;
            seg.try_for_each_all_player_hands(|rec| {
                if err_msg.is_some() {
                    return;
                }
                let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                    err_msg = Some(format!(
                        "segment {seg_id} PlayerHandRec hand_local_idx {} out of bounds",
                        rec.hand_local_idx
                    ));
                    return;
                };
                if lookup.get(rec.player_id) != Some(hand.room_id) {
                    err_msg = Some(format!(
                        "segment {seg_id} cross-room player_id {} in hand {} (hand.room_id={})",
                        rec.player_id, rec.hand_local_idx, hand.room_id
                    ));
                }
            })?;
            if let Some(detail) = err_msg {
                return Err(StorageError::Corrupt {
                    path: seg.dir().to_path_buf(),
                    detail,
                });
            }
        }
        if let Ok(mut guard) = self.verified_csr_room_segs[(seg_id as usize) & 15].write() {
            guard.insert(seg_id);
        }
        Ok(())
    }

    fn validate_segment_scan_binding(&self, seg: &SegmentReader) -> Result<()> {
        let seg_id = seg.header().segment_id;
        let shard = &self.verified_scan_hands_segs[(seg_id as usize) & 15];
        if let Ok(guard) = shard.read() {
            if guard.contains(&seg_id) {
                return Ok(());
            }
        }
        let man_binding = self.manifest.segment_bindings.get(&seg_id);
        if seg.segment_binding().is_none() && man_binding.is_none() {
            if let Ok(mut guard) = shard.write() {
                guard.insert(seg_id);
            }
            return Ok(());
        }
        validate_segment_hands_binding(seg_id, seg, man_binding)?;
        let has_payload_binding = seg.has_payload_binding()
            || man_binding.is_some_and(|mb| !mb.player_hands_logical_hash.is_empty());
        if has_payload_binding && !seg.has_full_zst_integrity()? {
            self.validate_segment_all_player_rooms_and_recs(seg)?;
        }
        if let Ok(mut guard) = shard.write() {
            guard.insert(seg_id);
        }
        Ok(())
    }

    /// Verifies that every player referenced by `seg`'s CSR exists in `meta.sqlite::players`
    /// with a valid `room_id`, full `hands_hash`, and L1/L0 logical payload integrity (cached per segment).
    pub fn validate_segment_csr_rooms(&self, seg: &SegmentReader) -> Result<()> {
        self.validate_segment_csr_rooms_core(seg)?;
        self.validate_segment_scan_binding(seg)
    }

    /// Verifies CSR rooms, full `PlayerHandRec`/index consistency, and (for multi-room segments)
    /// per-record `(player_id -> room_id == hand.room_id)`. Cached per immutable segment.
    pub fn validate_segment_all_player_rooms_and_recs(&self, seg: &SegmentReader) -> Result<()> {
        let seg_id = self.verify_own_segment(seg)?;
        if let Ok(guard) = self.validated_full_room_segs.read() {
            if guard.contains(&seg_id) {
                return Ok(());
            }
        }
        self.validate_segment_csr_rooms_core(seg)?;
        validate_segment_hands_binding(seg_id, seg, self.manifest.segment_bindings.get(&seg_id))?;
        seg.ensure_all_player_hands_valid_streaming()?;
        let hdr = seg.header();
        let all_tagged = seg.all_csr_have_room_tags();
        let checked_in_csr_rooms = !all_tagged && !seg.has_hand_players_idx();
        if hdr.n_hands > 0
            && hdr.room_mask.count_ones() > 1
            && !all_tagged
            && !checked_in_csr_rooms
        {
            let lookup = self.player_rooms_lookup()?;
            let hands = seg.hands();
            let mut err_msg: Option<String> = None;
            seg.try_for_each_all_player_hands(|rec| {
                if err_msg.is_some() {
                    return;
                }
                let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                    err_msg = Some(format!(
                        "segment {seg_id} PlayerHandRec hand_local_idx {} out of bounds",
                        rec.hand_local_idx
                    ));
                    return;
                };
                if lookup.get(rec.player_id) != Some(hand.room_id) {
                    err_msg = Some(format!(
                        "segment {seg_id} cross-room player_id {} in hand {} (hand.room_id={})",
                        rec.player_id, rec.hand_local_idx, hand.room_id
                    ));
                }
            })?;
            if let Some(detail) = err_msg {
                return Err(StorageError::Corrupt {
                    path: seg.dir().to_path_buf(),
                    detail,
                });
            }
        }
        if let Ok(mut guard) = self.validated_full_room_segs.write() {
            guard.insert(seg_id);
        }
        Ok(())
    }

    /// Validates all hands played by `player_id` and all seated peers in `seg` (with room
    /// parity), sharing `block_cache` to keep multi-segment/multi-PID scans fast.
    pub fn validate_pid_hands_in_segment(
        &self,
        seg: &SegmentReader,
        player_id: u64,
        block_cache: &mut HashMap<(u32, usize), Vec<PlayerHandRec>>,
    ) -> Result<()> {
        let seg_id = self.verify_own_segment(seg)?;
        if let Ok(guard) = self.validated_full_room_segs.read() {
            if guard.contains(&seg_id) {
                return Ok(());
            }
        }
        if let Ok(guard) = self.validated_pid_hands[(seg_id as usize) & 15].read() {
            if guard.contains(&(seg_id, player_id)) {
                return Ok(());
            }
        }
        self.validate_segment_csr_rooms(seg)?;
        let lookup = self.player_rooms_lookup()?;
        let checked_with_hp = seg.validate_pid_hands_with_room_check(
            player_id,
            block_cache,
            |pid, hand_room_id| lookup.get(pid) == Some(hand_room_id),
        )?;
        if !checked_with_hp {
            self.validate_segment_all_player_rooms_and_recs(seg)?;
        }
        if let Ok(mut guard) = self.validated_pid_hands[(seg_id as usize) & 15].write() {
            if guard.len() >= 4_096 {
                guard.clear();
            }
            guard.insert((seg_id, player_id));
        }
        Ok(())
    }

    fn check_member_rooms_in_segment(
        &self,
        seg: &SegmentReader,
        lookup: &PlayerRoomsLookup,
        pids: &[u64],
        query_csr_on_mismatch: bool,
    ) -> Result<()> {
        let hdr = seg.header();
        let seg_id = hdr.segment_id;
        if hdr.n_hands > 0 && hdr.room_mask == 0 {
            return Err(StorageError::Corrupt {
                path: self.root.clone(),
                detail: format!(
                    "segment {seg_id} header has room_mask=0 with {} hands",
                    hdr.n_hands
                ),
            });
        }
        for &pid in pids {
            let room_bad = lookup.get(pid).is_none_or(|rid| {
                rid >= 32 || (hdr.room_mask & (1u32 << (rid as u32))) == 0
            });
            if room_bad
                && (!query_csr_on_mismatch || seg.checked_player_csr_entry_fast(pid)?.is_some())
            {
                return Err(StorageError::Corrupt {
                    path: self.root.clone(),
                    detail: format!(
                        "segment {seg_id} unknown or cross-room player_id {pid} for room_mask 0x{:x}",
                        hdr.room_mask
                    ),
                });
            }
        }
        Ok(())
    }

    /// Fast target-scoped read of `PlayerHandRec` for `members` in `seg`.
    /// Checks target member rooms and per-record invariants inline without hashing payloads,
    /// walking unrelated CSR entries, opening `hand_players.idx`, or decompressing peers.
    pub fn read_multi_player_hands_checked<F>(
        &self,
        seg: &SegmentReader,
        members: &[(u64, Option<i64>, Option<i64>)],
        req_pf_flags: u64,
        parallel_blocks: bool,
        cancel: Option<&AtomicBool>,
        accept: F,
    ) -> Result<Vec<PlayerHandRec>>
    where
        F: Fn(&PlayerHandRec, Option<i64>, Option<i64>) -> bool + Sync,
    {
        let seg_id = self.verify_own_segment(seg)?;
        if members.is_empty() {
            return Ok(Vec::new());
        }
        let hdr = seg.header();
        let lookup = self.player_rooms_lookup()?;
        let multi_room = hdr.room_mask.count_ones() > 1;
        let single_room =
            (hdr.room_mask.count_ones() == 1).then(|| hdr.room_mask.trailing_zeros() as u8);
        let pids: Vec<u64> = members.iter().map(|&(pid, _, _)| pid).collect();
        self.check_member_rooms_in_segment(seg, lookup, &pids, true)?;
        let hands = seg.hands();
        let corrupt_room = AtomicBool::new(false);
        let out = seg.read_multi_player_hands_ephemeral_cancellable(
            members,
            req_pf_flags,
            parallel_blocks,
            cancel,
            |rec, min_ts, max_ts| {
                let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                    corrupt_room.store(true, Ordering::Relaxed);
                    return false;
                };
                if let Some(sr) = single_room {
                    if hand.room_id != sr {
                        corrupt_room.store(true, Ordering::Relaxed);
                        return false;
                    }
                } else if multi_room && lookup.get(rec.player_id) != Some(hand.room_id) {
                    corrupt_room.store(true, Ordering::Relaxed);
                    return false;
                }
                accept(rec, min_ts, max_ts)
            },
        )?;
        if corrupt_room.load(Ordering::Relaxed) {
            return Err(StorageError::Corrupt {
                path: seg.dir().to_path_buf(),
                detail: format!(
                    "segment {seg_id} cross-room or unknown player_id encountered during scan"
                ),
            });
        }
        Ok(out)
    }

    /// Reads all `PlayerHandRec` for a single `player_id` in `seg` using
    /// [`Database::read_multi_player_hands_checked`].
    pub fn read_player_hands_checked(
        &self,
        seg: &SegmentReader,
        player_id: u64,
    ) -> Result<Vec<PlayerHandRec>> {
        self.read_multi_player_hands_checked(
            seg,
            &[(player_id, None, None)],
            0,
            false,
            None,
            |_, _, _| true,
        )
    }

    fn ensure_player_cache_loaded(&mut self) -> Result<()> {
        if self.player_cache.is_some() {
            return Ok(());
        }
        let players = self.meta.load_all_players()?;
        let mut cache: HashMap<u8, FastStrMap<u64>> = HashMap::new();
        for p in &players {
            cache
                .entry(p.room_id)
                .or_default()
                .insert(p.name.clone(), p.player_id);
        }
        if self.player_by_id.get().is_none() {
            let mut by_id: HashMap<u64, (u8, String)> = HashMap::with_capacity(players.len());
            for p in players {
                by_id.insert(p.player_id, (p.room_id, p.name));
            }
            let _ = self.player_by_id.set(by_id);
        }
        self.player_cache = Some(cache);
        Ok(())
    }

    /// Deterministic 64-bit hex signature of the current live database state (active segments,
    /// tombstoned uploads, and live card overlays) for `research_runs` / cache invalidation.
    pub fn db_snapshot_sig(&self) -> String {
        let uuid = if self.manifest.db_uuid.is_empty() {
            legacy_db_uuid(&self.root, self.manifest.created_at)
        } else {
            self.manifest.db_uuid.clone()
        };
        let mut buf = hash_snapshot_sig_header(&uuid, &self.manifest, self.segments.len());
        for seg in &self.segments {
            push_snapshot_seg_header(&mut buf, seg.header());
        }
        let mut tomb: Vec<u32> = self.tombstoned_uploads.iter().copied().collect();
        tomb.sort_unstable();
        buf.extend_from_slice(&(tomb.len() as u64).to_le_bytes());
        for id in tomb {
            buf.extend_from_slice(&id.to_le_bytes());
        }
        let ov_sig = self.dedup.live_overlay_checksum(&self.tombstoned_uploads);
        buf.extend_from_slice(&ov_sig.to_le_bytes());
        let ev_ov_sig = self.dedup.live_ev_overlay_checksum(&self.tombstoned_uploads);
        if ev_ov_sig != 0 {
            buf.extend_from_slice(&ev_ov_sig.to_le_bytes());
        }
        format!("{:016x}", xxhash_rust::xxh3::xxh3_64(&buf))
    }

    /// Deterministic hex hash over a set of player IDs (order-independent) for `cohorts.membership_hash`.
    pub fn compute_membership_hash(player_ids: &[u64]) -> String {
        let mut sorted: Vec<u64> = player_ids.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut buf = Vec::with_capacity(sorted.len() * 8);
        for id in sorted {
            buf.extend_from_slice(&id.to_le_bytes());
        }
        format!("{:016x}", xxhash_rust::xxh3::xxh3_64(&buf))
    }

    /// Inspect underlying SQLite `journal_mode` pragma (expected `"wal"`).
    pub fn sqlite_journal_mode(&self) -> Result<String> {
        self.meta.journal_mode()
    }

    /// Inspect underlying SQLite `foreign_keys` pragma (expected `true`).
    pub fn sqlite_foreign_keys_enabled(&self) -> Result<bool> {
        self.meta.foreign_keys_enabled()
    }

    /// Run passive SQLite WAL checkpoint on `meta.sqlite`.
    pub fn checkpoint_meta_passive(&self) -> Result<()> {
        self.meta.checkpoint_passive()
    }

    #[inline]
    pub fn is_upload_tombstoned(&self, upload_id: u32) -> bool {
        self.tombstoned_uploads.contains(&upload_id)
    }

    #[inline]
    pub fn tombstoned_uploads(&self) -> &HashSet<u32> {
        &self.tombstoned_uploads
    }

    #[inline]
    pub fn has_overlays(&self) -> bool {
        self.dedup.has_live_overlays(&self.tombstoned_uploads)
    }

    #[inline]
    pub fn has_live_ev_overlays(&self) -> bool {
        self.dedup.has_live_ev_overlays(&self.tombstoned_uploads)
    }

    #[inline]
    pub fn apply_card_overlay(&self, rec: &mut PlayerHandRec) -> bool {
        let a = self.dedup.apply_overlay(rec, &self.tombstoned_uploads);
        let b = self.dedup.apply_ev_overlay(rec, None, &self.tombstoned_uploads);
        a || b
    }

    #[inline]
    pub fn apply_hand_and_player_overlays(
        &self,
        hand: &mut HandRec,
        rec: &mut PlayerHandRec,
    ) -> bool {
        self.dedup
            .apply_hand_and_player_overlays(hand, rec, &self.tombstoned_uploads)
    }

    #[inline]
    pub fn apply_ev_to_hand_flags(&self, hand: &mut HandRec) -> bool {
        self.dedup
            .apply_ev_to_hand_flags(hand, &self.tombstoned_uploads)
    }

    /// Lightweight `Sync` read-only view for applying card overlays inside parallel Rayon scans
    /// without capturing `&Database` (whose SQLite `MetaStore` is `!Sync`).
    #[inline]
    pub fn card_overlay_view(&self) -> CardOverlayView<'_> {
        CardOverlayView {
            dedup: &self.dedup,
            tombstoned: &self.tombstoned_uploads,
        }
    }

    fn require_writable(&self) -> Result<()> {
        if self.read_only {
            Err(StorageError::ReadOnly)
        } else if self.pending_commit_recovery_required {
            Err(StorageError::Busy(
                "upload commit failed after manifest publication; reopen database to reconcile pending_upload_commit".into(),
            ))
        } else if self.manifest.compaction_dedup_pending {
            Err(StorageError::Busy(
                "compaction dedup/overlay promotion is pending recovery; finish recovery or reopen database before writing".into(),
            ))
        } else {
            Ok(())
        }
    }

    #[inline]
    fn test_fail_manifest_restore(&self) -> bool {
        #[cfg(test)]
        {
            self.fail_manifest_restore_once
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    #[inline]
    fn test_fail_log_rollback(&self) -> bool {
        #[cfg(test)]
        {
            self.fail_log_rollback_once
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    #[inline]
    fn take_test_fail_ev_overlay_commit(&mut self) -> bool {
        #[cfg(test)]
        {
            std::mem::take(&mut self.fail_ev_overlay_commit_once)
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// An import and a compaction would otherwise target the same next segment directory.
    /// Serialize the check and clone even when two compactions start under shared read locks.
    fn reserve_segment_output(&self) -> Result<Arc<File>> {
        self.require_writable()?;
        let lock = self.writer_lock.as_ref().ok_or(StorageError::ReadOnly)?;
        let owner = lock.lock().unwrap_or_else(|e| e.into_inner());
        if Arc::strong_count(&owner) != 1 {
            return Err(StorageError::Busy("another segment is being prepared".into()));
        }
        Ok(Arc::clone(&owner))
    }

    fn owns_segment_output(&self, reservation: &Arc<File>) -> bool {
        self.writer_lock.as_ref().is_some_and(|lock| {
            Arc::ptr_eq(&lock.lock().unwrap_or_else(|e| e.into_inner()), reservation)
        })
    }

    /// Locate a UID in O(log S) for ordered segments, plus O(log H) for sparse, compacted hands.
    /// Callers check tombstones after the lookup, preserving the last matching segment's priority.
    fn find_hand_location_by_uid(&self, hand_uid: u64) -> Option<HandLocation> {
        let candidates = if let Some(ends) = &self.segment_uid_ends {
            let idx = ends.partition_point(|&end| end < hand_uid);
            std::slice::from_ref(self.segments.get(idx)?)
        } else {
            // Keep reverse manifest order for legacy, unordered or overlapping ranges.
            self.segments.as_slice()
        };
        for seg in candidates.iter().rev() {
            let Some((first_uid, last_uid)) = seg.hand_uid_range() else {
                continue;
            };
            if hand_uid < first_uid || hand_uid > last_uid {
                continue;
            }
            let hands = seg.hands();
            // Fresh uploads have consecutive UIDs. Verify the candidate before trusting the offset.
            let dense_idx = (hand_uid - first_uid) as usize;
            let local_idx = if last_uid - first_uid == (hands.len() - 1) as u64
                && hands.get(dense_idx).is_some_and(|h| h.hand_uid == hand_uid)
            {
                dense_idx
            } else if let Ok(idx) = hands.binary_search_by_key(&hand_uid, |h| h.hand_uid) {
                idx
            } else {
                continue;
            };
            return Some(HandLocation {
                hand_uid,
                segment_id: seg.segment_id(),
                local_idx: local_idx as u32,
                exposed_mask: UNKNOWN_EXPOSED_MASK,
            });
        }
        None
    }

    fn write_manifest_at(root: &Path, snapshot: &DbManifest) -> Result<()> {
        let json = serde_json::to_vec_pretty(snapshot)?;
        atomic_write_file(&root.join("manifest.json"), &json)
    }

    /// Save an arbitrary staged manifest snapshot atomically before mutating `self.manifest` in memory.
    fn write_manifest_snapshot(&self, snapshot: &DbManifest) -> Result<()> {
        Self::write_manifest_at(&self.root, snapshot)
    }

    fn save_manifest(&self) -> Result<()> {
        self.write_manifest_snapshot(&self.manifest)
    }

    pub fn has_pending_finishes(&self) -> bool {
        !self.pending_finishes.is_empty()
    }

    pub fn has_active_uploads(&self) -> bool {
        !self.active_uploads.is_empty()
    }

    /// Start a streaming chunked upload that flushes one immutable v2 segment per chunk
    /// (keeping RAM flat `< 500 MB` even on 100 GB / 90M-hand imports).
    ///
    /// Call [`Database::append_upload_chunk`] zero or more times, then finalize with
    /// [`Database::finish_streaming_upload`] (or [`Database::cancel_streaming_upload`]).
    pub fn begin_streaming_upload(
        &mut self,
        source: impl AsRef<str>,
        opts: IngestOptions,
    ) -> Result<u32> {
        let _writer = self.reserve_segment_output()?;
        self.retry_pending_finishes()?;
        let upload_id = self.manifest.next_upload_id;
        let now = now_unix_secs();
        let source_path = source.as_ref().to_string();

        let initial_rec = UploadRecord {
            upload_id,
            created_at: now,
            source_path: source_path.clone(),
            rooms_json: "[]".to_string(),
            hands_parsed: 0,
            hands_inserted: 0,
            hands_deduped: 0,
            cards_merged: 0,
            hands_quarantined: 0,
            tombstoned: false,
        };
        self.meta.begin_upload(&initial_rec)?;

        self.manifest.next_upload_id = upload_id.saturating_add(1);
        self.manifest.updated_at = now;
        stamp_manifest_mutation(&self.root, &mut self.manifest);
        self.save_manifest()?;

        self.active_uploads.insert(
            upload_id,
            StreamingUploadHandle {
                upload_id,
                source_path,
                options: opts,
                created_at: now,
                chunks_written: 0,
                segment_ids: Vec::new(),
                hands_parsed: 0,
                hands_inserted: 0,
                hands_deduped: 0,
                cards_merged: 0,
                hands_quarantined: 0,
                first_hand_uid: None,
                last_hand_uid: None,
                rooms: BTreeSet::new(),
                pending_summary_deltas: HashMap::new(),
                pending_ev_deltas: HashMap::new(),
                unflushed_from_hand_uid: None,
                quarantine_logged_sqlite: 0,
                hidden_seats: BTreeMap::new(),
            },
        );
        Ok(upload_id)
    }

    /// Inspect metadata & running totals for an active streaming upload.
    pub fn streaming_upload_handle(&self, upload_id: u32) -> Option<&StreamingUploadHandle> {
        self.active_uploads.get(&upload_id)
    }

    fn summary_uploads(&self) -> impl Iterator<Item = &StreamingUploadHandle> {
        self.active_uploads.values().chain(self.pending_finishes.values())
    }

    #[inline]
    fn is_hand_in_any_unflushed_ram(&self, orig_uid: u32, hand_uid: u64) -> bool {
        self.active_uploads
            .get(&orig_uid)
            .or_else(|| self.pending_finishes.get(&orig_uid))
            .and_then(|h| h.unflushed_from_hand_uid)
            .is_some_and(|lo| hand_uid >= lo)
    }

    /// Sum unflushed in-memory hand counts for `pid` across active & pending-finish uploads
    /// (optionally excluding `exclude_upload_id` when its flushing deltas are passed separately).
    fn ram_unflushed_hands_for_pid(&self, pid: u64, exclude_upload_id: Option<u32>) -> u64 {
        let mut sum = 0u64;
        for h in self.summary_uploads() {
            if Some(h.upload_id) == exclude_upload_id {
                continue;
            }
            if let Some(d) = h.pending_summary_deltas.get(&pid) {
                if d.hands > 0 {
                    sum = sum.saturating_add(d.hands as u64);
                }
            }
        }
        sum
    }

    /// Derive the minimum expected `player_summary.hands` currently persisted in SQLite for `pid`
    /// independently of upload completion or EV-delta arrival order: live segment hands minus all
    /// unflushed in-memory hands across uploads.
    fn expected_sqlite_hands_for_pid(
        &self,
        pid: u64,
        exclude_upload_id: Option<u32>,
        current_unflushed_hands: u64,
    ) -> Result<u64> {
        let total_live = self.try_player_hand_count(pid)?;
        let total_ram = self
            .ram_unflushed_hands_for_pid(pid, exclude_upload_id)
            .saturating_add(current_unflushed_hands);
        Ok(total_live.saturating_sub(total_ram))
    }

    /// Partition `ev_map` (`player_id -> (orig_upload_id, hand_uid) -> delta`) into:
    /// 1) `sql_ev_checks`: pre-existing-hand deltas belonging to hands ALREADY flushed to SQLite;
    /// 2) `owner_ram_routes`: deltas belonging strictly to ANOTHER still-unflushed upload whose
    ///    `unflushed_from_hand_uid <= hand_uid` (`(orig_upload_id, player_id, delta)`).
    fn partition_ev_deltas_for_flush(
        &self,
        flushing_upload_id: u32,
        flushing_deltas: &[(u64, PlayerSummaryDelta)],
        ev_map: &HashMap<u64, HashMap<(u32, u64), PlayerSummaryDelta>>,
    ) -> Result<(Vec<(u64, PlayerSummaryDelta, u64)>, Vec<(u32, u64, PlayerSummaryDelta)>)> {
        let mut cur_hands_by_pid: HashMap<u64, u64> = HashMap::with_capacity(ev_map.len());
        if !ev_map.is_empty() {
            for &(pid, d) in flushing_deltas {
                if ev_map.contains_key(&pid) && d.hands > 0 {
                    cur_hands_by_pid
                        .entry(pid)
                        .and_modify(|h| *h = h.saturating_add(d.hands as u64))
                        .or_insert(d.hands as u64);
                }
            }
        }
        let mut sql_ev_checks = Vec::new();
        let mut owner_ram_routes = Vec::new();
        for (&pid, by_hand) in ev_map {
            let mut sql_delta = PlayerSummaryDelta::default();
            let mut sql_cnt = 0u64;
            for (&(orig_uid, hand_uid), &d) in by_hand {
                let in_other_unflushed_ram =
                    orig_uid != flushing_upload_id && self.is_hand_in_any_unflushed_ram(orig_uid, hand_uid);
                if in_other_unflushed_ram {
                    owner_ram_routes.push((orig_uid, pid, d));
                } else {
                    sql_delta.merge(d);
                    sql_cnt += 1;
                }
            }
            if sql_cnt > 0 {
                let cur_hands = cur_hands_by_pid.get(&pid).copied().unwrap_or(0);
                let expected_sql =
                    self.expected_sqlite_hands_for_pid(pid, Some(flushing_upload_id), cur_hands)?;
                let needed = sql_cnt.max(expected_sql);
                sql_ev_checks.push((pid, sql_delta, needed));
            }
        }
        Ok((sql_ev_checks, owner_ram_routes))
    }

    /// Merge EV adjustments ONLY into their true owning unflushed upload's pending summary buffer.
    /// Returns `false` if any owner upload lacks an active positive hand entry for that player.
    fn apply_owner_ram_ev_routes(
        &mut self,
        routes: Vec<(u32, u64, PlayerSummaryDelta)>,
    ) -> bool {
        let mut all_routed = true;
        for (orig_uid, pid, d) in routes {
            let target = self
                .active_uploads
                .get_mut(&orig_uid)
                .or_else(|| self.pending_finishes.get_mut(&orig_uid))
                .and_then(|h| h.pending_summary_deltas.get_mut(&pid).filter(|cur| cur.hands > 0));
            if let Some(entry) = target {
                if d.net_bb_sum != 0.0 || d.ev_bb_sum != 0.0 {
                    entry.merge(d);
                }
            } else {
                all_routed = false;
            }
        }
        all_routed
    }

    // Server jobs end on a failed finish. Recover before the next import or maintenance
    // operation even if nobody retries the old upload ID. Stop on the first persistent error.
    pub fn retry_pending_finishes(&mut self) -> Result<()> {
        while let Some(id) = self.pending_finishes.keys().next().copied() {
            self.finish_streaming_upload(id)?;
        }
        Ok(())
    }

    /// Record hands that were fast-skipped as guaranteed live duplicates directly inside worker threads
    /// so `uploads` totals stay 100% honest without shipping redundant `CanonicalHand` payloads.
    pub fn record_fast_deduped(
        &mut self,
        upload_id: u32,
        deduped_count: u64,
        rooms: &[String],
    ) -> Result<()> {
        if deduped_count == 0 {
            return Ok(());
        }
        self.require_writable()?;
        {
            let handle = self.active_uploads.get_mut(&upload_id).ok_or_else(|| {
                StorageError::NotFound(format!("active streaming upload {upload_id} not found"))
            })?;
            let mut next_rooms = handle.rooms.clone();
            for r in rooms {
                if !r.trim().is_empty() {
                    next_rooms.insert(r.trim().to_string());
                }
            }
            let rec = UploadRecord {
                upload_id,
                created_at: handle.created_at,
                source_path: handle.source_path.clone(),
                rooms_json: serde_json::to_string(&next_rooms)?,
                hands_parsed: handle.hands_parsed.saturating_add(deduped_count),
                hands_inserted: handle.hands_inserted,
                hands_deduped: handle.hands_deduped.saturating_add(deduped_count),
                cards_merged: handle.cards_merged,
                hands_quarantined: handle.hands_quarantined,
                tombstoned: false,
            };
            self.meta.update_upload_totals(&rec)?;
            handle.rooms = next_rooms;
            handle.hands_parsed = rec.hands_parsed;
            handle.hands_deduped = rec.hands_deduped;
        }
        Ok(())
    }

#[inline]
fn board_cards_mask(hand: &HandRec) -> u64 {
    let mut mask = 0u64;
    let nb = (hand.num_boards as usize).min(3);
    for b in 0..nb {
        let len = (hand.board_lens[b] as usize).min(5);
        for c_idx in 0..len {
            let c = hand.boards[b * 5 + c_idx];
            if c < 52 {
                mask |= 1u64 << c;
            }
        }
    }
    mask
}

/// Gives `existing` the names that another copy of the same GG hand has for its hidden seats.
/// The raw text follows, so it still matches the player dictionary.
fn take_names_of_hidden_seats(existing: &mut CanonicalHand, other: &CanonicalHand) {
    let seats: Vec<(u8, &str, bool)> = existing
        .players
        .iter()
        .map(|p| {
            (
                p.rec.seat_no,
                p.player_name.as_str(),
                p.rec.preflop_flags & pf_flags::IS_HERO != 0,
            )
        })
        .collect();
    for (seat_no, hidden, name) in names_of_hidden_seats(&seats, other) {
        existing.raw_text = replace_word(&existing.raw_text, &hidden, &name);
        if let Some(p) = existing.players.iter_mut().find(|p| p.rec.seat_no == seat_no) {
            p.player_name = name;
        }
    }
}

/// Validates that revealing `incoming` hole cards onto `existing` introduces zero duplicate
/// or conflicting cards against already-known cards on `existing`, other seats, or boards.
fn hole_cards_compatible_for_merge(
    existing_len: u8,
    existing_cards: &[u8; 6],
    inc_len: u8,
    inc_cards: &[u8; 6],
    other_seats_and_boards_mask: u64,
) -> bool {
    let il = inc_len as usize;
    let el = (existing_len as usize).min(6);
    if il == 0 || il > 6 || il <= el {
        return false;
    }
    let mut inc_mask = 0u64;
    for &c in &inc_cards[..il] {
        if c >= 52 {
            return false;
        }
        let bit = 1u64 << c;
        if (inc_mask & bit) != 0 || (other_seats_and_boards_mask & bit) != 0 {
            return false;
        }
        inc_mask |= bit;
    }
    for &ec in &existing_cards[..el] {
        if ec >= 52 || (inc_mask & (1u64 << ec)) == 0 {
            return false;
        }
    }
    true
}

fn summarize_events_accounting_inputs(
    hand_rec: &HandRec,
    events: &[EventV2Rec],
) -> (Units, Units, Units, bool, Units, Units) {
    let mut put_in: Units = 0;
    let mut returned: Units = 0;
    let mut collected: Units = 0;
    let mut has_cashout = (hand_rec.flags & hand_flags::HAS_CASHOUT) != 0;
    let mut splash_ev_sum: Units = 0;
    for ev in events {
        match ActionKind::from_u8(ev.action) {
            ActionKind::SplashDrop => {
                splash_ev_sum += ev.amount.max(0);
            }
            ActionKind::PostAnte
            | ActionKind::PostSb
            | ActionKind::PostBb
            | ActionKind::PostDead
            | ActionKind::PostStraddle
            | ActionKind::PostAutoAllin
            | ActionKind::Call
            | ActionKind::Bet
            | ActionKind::Raise
            | ActionKind::AllIn => {
                put_in += ev.amount.max(0);
            }
            ActionKind::UncalledReturn => {
                returned += ev.amount.max(0);
            }
            ActionKind::Collect => {
                collected += ev.amount.max(0);
            }
            ActionKind::CashOut => {
                has_cashout = true;
                collected += ev.amount.max(0);
            }
            _ => {}
        }
    }
    let initial_pot = if !events.is_empty() {
        events[0].pot_before.max(0)
    } else {
        0
    };
    (
        put_in,
        returned,
        collected,
        has_cashout,
        initial_pot,
        splash_ev_sum,
    )
}

fn default_reconstructed_accounting(
    hand_rec: &HandRec,
    total_put: Units,
    total_ret: Units,
    total_col: Units,
    has_cashout: bool,
    initial_pot: Units,
    splash_ev_sum: Units,
    has_events: bool,
) -> (meta::HandAccountingExt, bool) {
    let splash_dropped_units = initial_pot.max(hand_rec.splash_units.max(0));
    let splash_fee_units = (splash_dropped_units - hand_rec.splash_units).max(0);
    let residual =
        total_put - total_ret - total_col - hand_rec.rake_units + splash_dropped_units - splash_fee_units;
    let (jackpot_units, cashout_fee_units) = if has_cashout {
        (0, residual)
    } else {
        let jp = residual.max(0);
        (jp, residual - jp)
    };
    let splash_ev_conflict =
        has_events && splash_ev_sum > 0 && initial_pot > 0 && splash_ev_sum != initial_pot;
    let ambiguous = (hand_rec.splash_units != 0 && !has_events)
        || (has_events && initial_pot < hand_rec.splash_units)
        || splash_ev_conflict
        || has_cashout
        || (!has_cashout && residual < 0);
    (
        meta::HandAccountingExt {
            splash_fee_units,
            splash_dropped_units,
            jackpot_units,
            cashout_fee_units,
            declared_net_layers: Vec::new(),
        },
        ambiguous,
    )
}

fn hand_accounting_ext_if_needed(hand: &CanonicalHand) -> Option<meta::HandAccountingExt> {
    let actual = meta::HandAccountingExt {
        splash_fee_units: hand.accounting.splash_fee_units,
        splash_dropped_units: hand.accounting.splash_dropped_units,
        jackpot_units: hand.accounting.jackpot_units,
        cashout_fee_units: hand.accounting.cashout_fee_units,
        declared_net_layers: hand.accounting.declared_net_layers.clone(),
    };
    let (ev_put, ev_ret, ev_col, has_cashout, initial_pot, splash_ev_sum) =
        Self::summarize_events_accounting_inputs(&hand.hand_rec, &hand.events);
    let (def, ambiguous) = Self::default_reconstructed_accounting(
        &hand.hand_rec,
        ev_put,
        ev_ret,
        ev_col,
        has_cashout,
        initial_pot,
        splash_ev_sum,
        !hand.events.is_empty(),
    );
    if ambiguous || actual != def || !actual.declared_net_layers.is_empty() {
        Some(actual)
    } else {
        None
    }
}

fn rebuild_canonical_hand_from_stored(
    hand_rec: HandRec,
    events: Vec<EventV2Rec>,
    mut players: Vec<PlayerHandRec>,
    raw_text: String,
    ext_accounting: Option<meta::HandAccountingExt>,
) -> (CanonicalHand, bool) {
    players.sort_unstable_by_key(|p| p.seat_idx);
    let n = players.len();
    let mut put_in = vec![0 as Units; n];
    let mut ret = vec![0 as Units; n];
    let mut col = vec![0 as Units; n];
    let mut folded_street: Vec<Option<Street>> = vec![None; n];
    let mut is_allin = vec![false; n];
    let mut allin_street: Vec<Option<Street>> = vec![None; n];
    let mut has_active_event = vec![false; n];
    let mut has_cashout = (hand_rec.flags & hand_flags::HAS_CASHOUT) != 0;
    let mut splash_ev_sum: Units = 0;

    for ev in &events {
        let act = ActionKind::from_u8(ev.action);
        if act == ActionKind::SplashDrop {
            splash_ev_sum += ev.amount.max(0);
            continue;
        }
        let s = ev.actor_seat as usize;
        if s >= n {
            continue;
        }
        let st = Street::from_u8(ev.street);
        match act {
            ActionKind::PostAnte
            | ActionKind::PostSb
            | ActionKind::PostBb
            | ActionKind::PostDead
            | ActionKind::PostStraddle
            | ActionKind::PostAutoAllin
            | ActionKind::Call
            | ActionKind::Bet
            | ActionKind::Raise
            | ActionKind::AllIn => {
                if matches!(
                    act,
                    ActionKind::Call | ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn
                ) {
                    has_active_event[s] = true;
                }
                put_in[s] += ev.amount.max(0);
                if (ev.flags & (ev_flags::STRICT_ALLIN | ev_flags::H2N_ALLIN_15BB)) != 0
                    || act == ActionKind::AllIn
                    || act == ActionKind::PostAutoAllin
                {
                    is_allin[s] = true;
                    allin_street[s].get_or_insert(st);
                }
            }
            ActionKind::UncalledReturn => {
                ret[s] += ev.amount.max(0);
            }
            ActionKind::Collect => {
                has_active_event[s] = true;
                col[s] += ev.amount.max(0);
            }
            ActionKind::CashOut => {
                has_cashout = true;
                has_active_event[s] = true;
                col[s] += ev.amount.max(0);
            }
            ActionKind::Fold => {
                has_active_event[s] = true;
                folded_street[s].get_or_insert(st);
            }
            ActionKind::Check | ActionKind::Show | ActionKind::Muck => {
                has_active_event[s] = true;
            }
            _ => {}
        }
    }

    let has_full_board = hand_rec.board_lens[0]
        .max(hand_rec.board_lens[1])
        .max(hand_rec.board_lens[2])
        >= 5;
    let total_put: Units = put_in.iter().sum();
    let total_ret: Units = ret.iter().sum();
    let total_col: Units = col.iter().sum();
    let initial_pot = if !events.is_empty() {
        events[0].pot_before.max(0)
    } else {
        0
    };
    let (recovered, accounting_ambiguous) = if let Some(ext) = ext_accounting {
        (ext, false)
    } else if !raw_text.is_empty() {
        if let Some(sp) = pd_model::pot_layers::parse_declared_pots_from_raw_text(&raw_text)
            .filter(|sp| sp.first_error().is_none())
        {
            let has_events = !events.is_empty();
            let mut raw_ambiguous = false;
            let (splash_dropped_units, splash_fee_units) = if sp.splash_fee > 0 {
                let from_raw = hand_rec.splash_units + sp.splash_fee;
                if from_raw < 0 || (has_events && from_raw != initial_pot) {
                    raw_ambiguous = true;
                }
                let sd = from_raw.max(0);
                (sd, sp.splash_fee)
            } else {
                if has_events
                    && (initial_pot < hand_rec.splash_units
                        || (splash_ev_sum > 0 && initial_pot > 0 && splash_ev_sum != initial_pot))
                {
                    raw_ambiguous = true;
                }
                let sd = initial_pot.max(hand_rec.splash_units.max(0));
                (sd, (sd - hand_rec.splash_units).max(0))
            };
            let residual = total_put - total_ret - total_col - hand_rec.rake_units
                + splash_dropped_units
                - splash_fee_units;
            let (jackpot_units, cashout_fee_units) = if sp.jackpot > 0 {
                (sp.jackpot, residual - sp.jackpot)
            } else if has_cashout {
                (0, residual)
            } else {
                let jp = residual.max(0);
                (jp, residual - jp)
            };
            (
                meta::HandAccountingExt {
                    splash_fee_units,
                    splash_dropped_units,
                    jackpot_units,
                    cashout_fee_units,
                    declared_net_layers: Vec::new(),
                },
                raw_ambiguous || (!has_cashout && residual < 0),
            )
        } else {
            Self::default_reconstructed_accounting(
                &hand_rec,
                total_put,
                total_ret,
                total_col,
                has_cashout,
                initial_pot,
                splash_ev_sum,
                !events.is_empty(),
            )
        }
    } else {
        Self::default_reconstructed_accounting(
            &hand_rec,
            total_put,
            total_ret,
            total_col,
            has_cashout,
            initial_pot,
            splash_ev_sum,
            !events.is_empty(),
        )
    };
    let splash_dropped_units = recovered.splash_dropped_units;
    let splash_fee_units = recovered.splash_fee_units;
    let jackpot_units = recovered.jackpot_units;
    let cashout_fee_units = recovered.cashout_fee_units;
    let declared_net_layers = recovered.declared_net_layers;

    let canonical_players: Vec<CanonicalPlayer> = players
        .into_iter()
        .enumerate()
        .map(|(i, rec)| {
            let has_active_flag = (rec.preflop_flags
                & (pf_flags::SAW_FLOP
                    | pf_flags::SAW_TURN
                    | pf_flags::SAW_RIVER
                    | pf_flags::WENT_TO_SD
                    | pf_flags::WON_ANY_POT
                    | pf_flags::BB_WALK))
                != 0;
            let eff_folded_street = if folded_street[i].is_some() {
                folded_street[i]
            } else if !has_active_event[i] && !has_active_flag && (has_full_board || !is_allin[i]) {
                Some(Street::Preflop)
            } else {
                None
            };
            CanonicalPlayer {
                player_name: String::new(),
                rec,
                total_put_in: put_in[i],
                total_returned: ret[i],
                total_collected: col[i],
                folded_street: eff_folded_street,
                is_allin: is_allin[i],
                allin_street: allin_street[i],
            }
        })
        .collect();

    (
        CanonicalHand {
            hand_rec,
            events,
            players: canonical_players,
            accounting: HandAccounting {
                total_put_in: total_put,
                total_returned: total_ret,
                total_collected: total_col,
                rake_units: hand_rec.rake_units,
                splash_fee_units,
                splash_dropped_units,
                jackpot_units,
                cashout_fee_units,
                declared_net_layers,
                imbalance_units: 0,
            },
            room_hand_id: String::new(),
            tournament_id: None,
            table_name: String::new(),
            raw_text,
        },
        accounting_ambiguous,
    )
}

    /// Phase 1 (brief write lock) of lock-free streaming chunk ingest: deduplicates against
    /// `dedup.idx`, resolves players in SQLite, reserves segment/hand UIDs, and builds an
    /// uncommitted [`PreparedChunkWork`] whose heavy parallel sort + Zstd compression executes
    /// completely OFF the DB write lock via [`PreparedChunkWork::build_segment`].
    pub fn prepare_upload_chunk(
        &mut self,
        upload_id: u32,
        hands: Vec<CanonicalHand>,
        quarantined_in: Vec<(String, String, QuarantineReason)>,
    ) -> Result<PreparedChunkWork> {
        let writer_lock = self.reserve_segment_output()?;
        self.dedup.ensure_dedup_loaded()?;
        let prepared_overlay_count = self.dedup.on_disk_overlay_count();
        let prepared_ev_overlay_count = self.dedup.on_disk_ev_overlay_count();
        let prepared_ev_backfill_pending = self.manifest.ev_overlay_backfill_pending;
        let prepared_tombstoned_count = self.tombstoned_uploads.len();

        let (source_str, opts, created_at) = {
            let handle = self.active_uploads.get(&upload_id).ok_or_else(|| {
                StorageError::NotFound(format!("active streaming upload {upload_id} not found"))
            })?;
            (handle.source_path.clone(), handle.options, handle.created_at)
        };

        let hands_parsed = hands.len() as u64;

        // Deduplicate repeated quarantine entries against live quarantine_log so re-importing
        // the exact same pack never doubles Quarantine counts.
        let mut pending_fingerprints = HashSet::new();
        let quarantined: Vec<(String, String, QuarantineReason)> = if quarantined_in.is_empty() {
            Vec::new()
        } else {
            if self.quarantine_seen.is_none() {
                self.quarantine_seen = Some(self.meta.load_live_quarantine_fingerprints()?);
            }
            let seen = self.quarantine_seen.as_ref().unwrap();
            let mut unique_q = Vec::with_capacity(quarantined_in.len());
            for (room_hint, raw_snippet, reason) in quarantined_in {
                let reason_s = reason.to_string();
                let fp = quarantine_fingerprint(&room_hint, &reason_s, &raw_snippet);
                if !seen.contains(&fp) && pending_fingerprints.insert(fp) {
                    unique_q.push((room_hint, raw_snippet, reason));
                }
            }
            unique_q
        };
        let hands_quarantined = quarantined.len() as u64;

        let mut chunk_rooms: BTreeSet<String> = BTreeSet::new();
        for (room_hint, _, _) in &quarantined {
            if !room_hint.trim().is_empty() {
                chunk_rooms.insert(room_hint.trim().to_string());
            }
        }

        // Lazy allocations: zero wasted capacity when a chunk is 100% duplicates!
        let hands_cap = hands.len();
        let mut accepted: Vec<CanonicalHand> = Vec::new();
        let mut batch_seen: HashMap<u64, usize, BuildHasherDefault<IdentityU64Hasher>> =
            HashMap::default();
        let mut new_overlays: Vec<CardOverlayRec> = Vec::new();
        let mut new_ev_overlays: Vec<EvOverlayRec> = Vec::new();
        let mut same_upload_unflushed_ev_deltas: Vec<(u64, PlayerSummaryDelta)> = Vec::new();
        let mut preexisting_ev_deltas: Vec<(u32, u64, u64, PlayerSummaryDelta)> = Vec::new();
        let mut known_seat_cards: HashMap<(u64, u8), (u8, [u8; 6])> = HashMap::new();
        struct TouchedCommittedEvHand {
            seg_id: u32,
            local_idx: u32,
            ev_upload_id: u32,
            orig_hand: HandRec,
            orig_players: Vec<PlayerHandRec>,
            cur_players: Vec<PlayerHandRec>,
        }
        let mut touched_ev_hands: HashMap<u64, TouchedCommittedEvHand> = HashMap::new();
        // Chunk-local bounded cache (<=64 blocks, dropped on return) for duplicate card-merge lookups.
        let mut dup_block_cache: HashMap<(u32, usize), Vec<PlayerHandRec>> = HashMap::new();
        let mut pending_mask_updates: Vec<(u64, u64)> = Vec::new();

        let mut hands_deduped = 0u64;
        let mut cards_merged = 0u64;
        let mut hidden_seats: BTreeMap<String, HiddenSeats> = BTreeMap::new();

        for mut hand in hands {
            let room = Room::from_u8(hand.hand_rec.room_id);
            chunk_rooms.insert(room.as_str().to_string());

            if hand.hand_rec.dedup_key == 0 && !hand.room_hand_id.is_empty() {
                hand.hand_rec.dedup_key = compute_hand_dedup_key(room, &hand.room_hand_id);
            }
            let dkey = hand.hand_rec.dedup_key;

            // 1. Check in-chunk duplicate first
            if let Some(&prev_idx) = batch_seen.get(&dkey) {
                hands_deduped += 1;
                let existing = &mut accepted[prev_idx];
                if room == Room::GGPoker {
                    Self::take_names_of_hidden_seats(existing, &hand);
                }
                let board_mask = Self::board_cards_mask(&existing.hand_rec);
                let mut merged_any_in_hand = false;
                for inc_p in &hand.players {
                    if inc_p.rec.hole_len == 0 {
                        continue;
                    }
                    let mut other_mask = board_mask;
                    for op in &existing.players {
                        if op.rec.seat_no == inc_p.rec.seat_no {
                            continue;
                        }
                        let ol = (op.rec.hole_len as usize).min(6);
                        for &c in &op.rec.hole_cards[..ol] {
                            if c < 52 {
                                other_mask |= 1u64 << c;
                            }
                        }
                    }
                    if let Some(ex_p) = existing
                        .players
                        .iter_mut()
                        .find(|p| p.rec.seat_no == inc_p.rec.seat_no)
                    {
                        if Self::hole_cards_compatible_for_merge(
                            ex_p.rec.hole_len,
                            &ex_p.rec.hole_cards,
                            inc_p.rec.hole_len,
                            &inc_p.rec.hole_cards,
                            other_mask,
                        ) {
                            ex_p.rec.hole_len = inc_p.rec.hole_len;
                            ex_p.rec.hole_cards = inc_p.rec.hole_cards;
                            ex_p.rec.preflop_flags |= pf_flags::HAS_HOLE_CARDS;
                            merged_any_in_hand = true;
                            cards_merged += 1;
                        }
                    }
                }
                let mut exposed_cnt = 0usize;
                for p in &existing.players {
                    if p.rec.hole_len > 0 {
                        exposed_cnt += 1;
                    }
                }
                if exposed_cnt >= 2 {
                    existing.hand_rec.flags |= hand_flags::HAS_EXPOSED_CARDS;
                }
                if merged_any_in_hand {
                    pd_equity::enrich_hand(existing);
                    let _ = pd_equity::compute_allin_ev_in_place(existing);
                }
                continue;
            }

            // 2. Check existing committed live hand in dedup.idx
            if let Some(loc) = self.dedup.get_by_dedup_key(dkey) {
                let seg = self.segment_by_id(loc.segment_id).ok_or_else(|| StorageError::Corrupt {
                    path: self.root.join("dedup.idx"),
                    detail: format!(
                        "dedup entry references missing segment {} for hand_uid {}",
                        loc.segment_id, loc.hand_uid
                    ),
                })?;
                let existing_hand = seg.hand(loc.local_idx).ok_or_else(|| StorageError::Corrupt {
                    path: seg.dir().join("hands.bin"),
                    detail: format!(
                        "dedup entry points to invalid local_idx {} in segment {}",
                        loc.local_idx, loc.segment_id
                    ),
                })?;
                if existing_hand.dedup_key != dkey || existing_hand.hand_uid != loc.hand_uid {
                    return Err(StorageError::Corrupt {
                        path: self.root.join("dedup.idx"),
                        detail: format!(
                            "dedup key/UID mismatch: idx=({dkey}, {}) != segment=({}, {})",
                            loc.hand_uid, existing_hand.dedup_key, existing_hand.hand_uid
                        ),
                    });
                }
                if !self.tombstoned_uploads.contains(&existing_hand.upload_id) {
                    hands_deduped += 1;
                    let mut incoming_mask: u64 = 0;
                    for p in &hand.players {
                        if p.rec.hole_len > 0 {
                            incoming_mask |= seat_exposed_bit(p.rec.seat_no);
                        }
                    }
                    // Fast-path O(1) skip: `loc.exposed_mask` bit is set ONLY when stored
                    // seat already holds FULL hole cards (`>= full_hole_card_count`), so
                    // `(incoming_mask & !loc.exposed_mask) == 0` guarantees zero possible merge,
                    // UNLESS this legacy DB still has unbackfilled card overlays needing EV heal.
                    let needs_legacy_ev_heal = self.manifest.ev_overlay_backfill_pending
                        && self
                            .dedup
                            .has_live_card_overlay_for_hand(loc.hand_uid, &self.tombstoned_uploads)
                        && !self
                            .dedup
                            .has_live_ev_overlay_for_hand(loc.hand_uid, &self.tombstoned_uploads);
                    let has_named_gg_hero = room == Room::GGPoker
                        && hand.players.iter().any(|p| {
                            p.rec.preflop_flags & pf_flags::IS_HERO != 0
                                && !p.player_name.is_empty()
                                && !p.player_name.eq_ignore_ascii_case("hero")
                        });
                    if !needs_legacy_ev_heal
                        && !has_named_gg_hero
                        && (incoming_mask == 0
                            || ((incoming_mask
                                & (UNKNOWN_EXPOSED_MASK | dedup::OVERFLOW_EXPOSED_BIT))
                                == 0
                                && loc.exposed_mask != UNKNOWN_EXPOSED_MASK
                                && (incoming_mask & !loc.exposed_mask) == 0))
                    {
                        continue;
                    }

                    let full_len = full_hole_card_count(existing_hand.game_type);
                    let base_players = seg.try_hand_players_ephemeral_cached(
                        loc.local_idx,
                        &mut dup_block_cache,
                    )?;
                    let mut resolved_mask: u64 = if loc.exposed_mask != UNKNOWN_EXPOSED_MASK {
                        loc.exposed_mask
                    } else {
                        0
                    };
                    for bp in &base_players {
                        if bp.hole_len >= full_len {
                            resolved_mask |= seat_exposed_bit(bp.seat_no);
                        }
                    }

                    // Ensure we know current cards across every seat (base + committed overlays + chunk overlays)
                    let mut seat_cards: Vec<(u8, u8, [u8; 6])> = Vec::with_capacity(base_players.len());
                    for bp in &base_players {
                        let key = (loc.hand_uid, bp.seat_no);
                        let cur = if let Some(&cached) = known_seat_cards.get(&key) {
                            cached
                        } else if let Some(ov) = self.dedup.best_overlay(
                            loc.hand_uid,
                            bp.seat_no,
                            bp.hole_len,
                            &self.tombstoned_uploads,
                        ) {
                            let val = (ov.hole_len, ov.hole_cards);
                            known_seat_cards.insert(key, val);
                            val
                        } else {
                            let val = (bp.hole_len, bp.hole_cards);
                            known_seat_cards.insert(key, val);
                            val
                        };
                        if cur.0 >= full_len {
                            resolved_mask |= seat_exposed_bit(bp.seat_no);
                        }
                        seat_cards.push((bp.seat_no, cur.0, cur.1));
                    }

                    let board_mask = Self::board_cards_mask(existing_hand);
                    let mut merged_any_for_hand = false;
                    for inc_p in &hand.players {
                        if inc_p.rec.hole_len == 0 {
                            continue;
                        }
                        let seat_bit = seat_exposed_bit(inc_p.rec.seat_no);
                        if seat_bit != dedup::OVERFLOW_EXPOSED_BIT
                            && resolved_mask != UNKNOWN_EXPOSED_MASK
                            && (resolved_mask & seat_bit) != 0
                            && inc_p.rec.hole_len <= full_len
                        {
                            continue;
                        }
                        let Some(sc_idx) = seat_cards.iter().position(|(sn, _, _)| *sn == inc_p.rec.seat_no) else {
                            continue;
                        };
                        let mut other_mask = board_mask;
                        for (i, &(_, ol, oc)) in seat_cards.iter().enumerate() {
                            if i == sc_idx {
                                continue;
                            }
                            let cl = (ol as usize).min(6);
                            for &c in &oc[..cl] {
                                if c < 52 {
                                    other_mask |= 1u64 << c;
                                }
                            }
                        }
                        let (_, cur_len, cur_cards) = seat_cards[sc_idx];
                        if cur_len >= full_len {
                            resolved_mask |= seat_bit;
                        }
                        if Self::hole_cards_compatible_for_merge(
                            cur_len,
                            &cur_cards,
                            inc_p.rec.hole_len,
                            &inc_p.rec.hole_cards,
                            other_mask,
                        ) {
                            new_overlays.push(CardOverlayRec {
                                hand_uid: loc.hand_uid,
                                upload_id,
                                seat_no: inc_p.rec.seat_no,
                                hole_len: inc_p.rec.hole_len,
                                hole_cards: inc_p.rec.hole_cards,
                                _pad: [0; 4],
                            });
                            known_seat_cards.insert(
                                (loc.hand_uid, inc_p.rec.seat_no),
                                (inc_p.rec.hole_len, inc_p.rec.hole_cards),
                            );
                            seat_cards[sc_idx].1 = inc_p.rec.hole_len;
                            seat_cards[sc_idx].2 = inc_p.rec.hole_cards;
                            if inc_p.rec.hole_len >= full_len {
                                resolved_mask |= seat_bit;
                            }
                            merged_any_for_hand = true;
                            cards_merged += 1;
                        }
                    }

                    if (merged_any_for_hand || has_named_gg_hero) && room == Room::GGPoker {
                        let mut stored = Vec::with_capacity(base_players.len());
                        for bp in &base_players {
                            if let Some((_, name)) = self.try_player_name_owned(bp.player_id)? {
                                stored.push((
                                    bp.seat_no,
                                    name,
                                    bp.preflop_flags & pf_flags::IS_HERO != 0,
                                ));
                            }
                        }
                        for (_, hidden, name) in names_of_hidden_seats(&stored, &hand) {
                            let seats = hidden_seats.entry(name).or_default();
                            seats.hands += 1;
                            seats.ids.insert(hidden);
                        }
                    }

                    if merged_any_for_hand || needs_legacy_ev_heal {
                        let legacy_uid = if merged_any_for_hand {
                            upload_id
                        } else {
                            let u = self
                                .dedup
                                .max_live_card_overlay_upload_id(loc.hand_uid, &self.tombstoned_uploads);
                            if u != 0 { u } else { upload_id }
                        };
                        let entry = touched_ev_hands.entry(loc.hand_uid).or_insert_with(|| {
                            let mut orig_hand = *existing_hand;
                            let mut orig_players = base_players.clone();
                            for p in &mut orig_players {
                                self.dedup.apply_hand_and_player_overlays(
                                    &mut orig_hand,
                                    p,
                                    &self.tombstoned_uploads,
                                );
                            }
                            let cur_players = orig_players.clone();
                            TouchedCommittedEvHand {
                                seg_id: loc.segment_id,
                                local_idx: loc.local_idx,
                                ev_upload_id: legacy_uid,
                                orig_hand,
                                orig_players,
                                cur_players,
                            }
                        });
                        if merged_any_for_hand {
                            entry.ev_upload_id = upload_id;
                        }
                        for cp in &mut entry.cur_players {
                            if let Some(&(_, cl, cc)) = seat_cards.iter().find(|&&(sn, _, _)| sn == cp.seat_no) {
                                cp.hole_len = cl;
                                cp.hole_cards = cc;
                                if cl > 0 {
                                    cp.preflop_flags |= pf_flags::HAS_HOLE_CARDS;
                                }
                            }
                        }
                    }

                    let clean_mask = dedup::normalize_exposed_mask(resolved_mask);
                    if loc.exposed_mask != clean_mask {
                        pending_mask_updates.push((dkey, clean_mask));
                    }
                    continue;
                }
            }

            // 3. Fresh hand to insert (lazily reserve once first non-duplicate arrives -> 0 wasted RAM on 100% dupes)
            if accepted.is_empty() {
                accepted.reserve(hands_cap);
                batch_seen.reserve(hands_cap);
            }
            batch_seen.insert(dkey, accepted.len());
            accepted.push(hand);
        }

        let touched_ext_map = if !touched_ev_hands.is_empty() && self.meta.has_any_hand_accounting_ext()? {
            let mut touched_uids: Vec<u64> = touched_ev_hands.keys().copied().collect();
            touched_uids.sort_unstable();
            self.meta.load_hand_accounting_ext(&touched_uids)?
        } else {
            HashMap::new()
        };

        for (hand_uid, touched) in touched_ev_hands {
            let Some(seg) = self.segment_by_id(touched.seg_id) else {
                continue;
            };
            let events = seg.read_hand_events(&touched.orig_hand)?;
            let has_allin = touched
                .cur_players
                .iter()
                .any(|p| (p.preflop_flags & pf_flags::HAD_ALLIN) != 0)
                || events.iter().any(|e| {
                    (e.flags & (ev_flags::STRICT_ALLIN | ev_flags::H2N_ALLIN_15BB)) != 0
                        || matches!(
                            ActionKind::from_u8(e.action),
                            ActionKind::AllIn | ActionKind::PostAutoAllin
                        )
                });
            let raw_text = if has_allin {
                seg.read_raw_hand_opt(touched.local_idx)?.unwrap_or_default()
            } else {
                String::new()
            };
            let mut upd_hand = touched.orig_hand;
            let mut exposed_cnt = 0usize;
            for p in &touched.cur_players {
                if p.hole_len > 0 {
                    exposed_cnt += 1;
                }
            }
            if exposed_cnt >= 2 {
                upd_hand.flags |= hand_flags::HAS_EXPOSED_CARDS;
            }
            let stored_ext = match seg.accounting_ext_for(hand_uid)? {
                Some(ext) => Some(ext),
                None => touched_ext_map.get(&hand_uid).cloned(),
            };
            let (mut ch, accounting_ambiguous) = Self::rebuild_canonical_hand_from_stored(
                upd_hand,
                events,
                touched.cur_players,
                raw_text,
                stored_ext,
            );
            pd_equity::enrich_hand(&mut ch);
            if accounting_ambiguous {
                ch.hand_rec.flags = (ch.hand_rec.flags & !hand_flags::HAS_ALLIN_EQUITY)
                    | hand_flags::ALLIN_EV_CONFLICTING_POT;
                for cp in &mut ch.players {
                    cp.rec.ev_net_units = cp.rec.net_units;
                }
            } else {
                let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
            }

            let new_flags_byte = ev_overlay_flags_from_u32(ch.hand_rec.flags);
            let flags_changed = (ch.hand_rec.flags
                & (hand_flags::HAS_ALLIN_EQUITY
                    | hand_flags::ALLIN_EV_CONFLICTING_POT
                    | hand_flags::HAS_EXPOSED_CARDS
                    | hand_flags::ALLIN_EV_TOO_MANY_PLAYERS))
                != (touched.orig_hand.flags
                    & (hand_flags::HAS_ALLIN_EQUITY
                        | hand_flags::ALLIN_EV_CONFLICTING_POT
                        | hand_flags::HAS_EXPOSED_CARDS
                        | hand_flags::ALLIN_EV_TOO_MANY_PLAYERS));
            let any_player_changed = ch.players.iter().any(|cp| {
                touched
                    .orig_players
                    .iter()
                    .find(|op| op.seat_no == cp.rec.seat_no)
                    .is_some_and(|op| {
                        cp.rec.ev_net_units != op.ev_net_units
                            || cp.rec.flop_hand_class != op.flop_hand_class
                            || cp.rec.turn_hand_class != op.turn_hand_class
                            || cp.rec.river_hand_class != op.river_hand_class
                    })
            });
            if flags_changed || any_player_changed {
                let bb_f = (ch.hand_rec.bb_units.max(1)) as f64;
                let same_unflushed_owner = touched.orig_hand.upload_id == upload_id
                    && self
                        .active_uploads
                        .get(&upload_id)
                        .and_then(|h| h.unflushed_from_hand_uid)
                        .is_some_and(|lo| hand_uid >= lo);
                for cp in &ch.players {
                    if let Some(op) = touched.orig_players.iter().find(|o| o.seat_no == cp.rec.seat_no) {
                        let mut d = PlayerSummaryDelta::default();
                        if cp.rec.ev_net_units != op.ev_net_units {
                            d.ev_bb_sum = ((cp.rec.ev_net_units - op.ev_net_units) as f64) / bb_f;
                        }
                        if same_unflushed_owner {
                            if d.ev_bb_sum != 0.0 {
                                same_upload_unflushed_ev_deltas.push((op.player_id, d));
                            }
                        } else {
                            preexisting_ev_deltas.push((
                                touched.orig_hand.upload_id,
                                hand_uid,
                                op.player_id,
                                d,
                            ));
                        }
                    }
                    new_ev_overlays.push(EvOverlayRec {
                        hand_uid,
                        ev_net_units: cp.rec.ev_net_units,
                        upload_id: touched.ev_upload_id,
                        seat_no: cp.rec.seat_no,
                        flags: new_flags_byte,
                        flop_hand_class: cp.rec.flop_hand_class,
                        turn_hand_class: cp.rec.turn_hand_class,
                        river_hand_class: cp.rec.river_hand_class,
                        _pad: [0; 3],
                        ev_seq: 0,
                    });
                }
            }
        }

        // Single-pass player resolution: assign cached `player_id` immediately so the push pass skips
        // hash lookups for all already-known players, and collect unique missing `(room_id, &str)`
        // without redundant `String::clone()` on intra-chunk repeats!
        let mut est_events: usize = 0;
        let mut est_players: usize = 0;
        if !accepted.is_empty() {
            self.ensure_player_cache_loaded()?;
            let missing_vec: Vec<(u8, String)> = {
                let player_cache = self
                    .player_cache
                    .as_ref()
                    .expect("player_cache populated above");
                let mut missing_set: HashSet<(u8, &str), BuildHasherDefault<FxBytesHasher>> =
                    HashSet::default();
                for h in &mut accepted {
                    est_events += h.events.len().min(u16::MAX as usize);
                    est_players += h.players.len();
                    let rid = h.hand_rec.room_id;
                    if let Some(room_map) = player_cache.get(&rid) {
                        for p in &mut h.players {
                            if let Some(&pid) = room_map.get(p.player_name.as_str()) {
                                p.rec.player_id = pid;
                            } else {
                                p.rec.player_id = 0;
                                missing_set.insert((rid, p.player_name.as_str()));
                            }
                        }
                    } else {
                        for p in &mut h.players {
                            p.rec.player_id = 0;
                            missing_set.insert((rid, p.player_name.as_str()));
                        }
                    }
                }
                missing_set
                    .into_iter()
                    .map(|(rid, name)| (rid, name.to_owned()))
                    .collect()
            };
            if !missing_vec.is_empty() {
                let resolved = self.meta.ensure_players_batch(&missing_vec)?;
                let cache = self
                    .player_cache
                    .as_mut()
                    .expect("player_cache populated above");
                for (rid, name, pid) in resolved {
                    cache.entry(rid).or_default().insert(name.clone(), pid);
                    if let Some(by_id) = self.player_by_id.get_mut() {
                        by_id.insert(pid, (rid, name.clone()));
                    }
                    if let Ok(mut pt) = self.player_point_cache.write() {
                        if pt.len() >= 65_536 {
                            pt.clear();
                        }
                        pt.insert(pid, Some((rid, name)));
                    }
                }
                self.invalidate_player_room_caches();
            }
        }

        let hands_inserted = accepted.len() as u64;
        let mut segment_id: Option<u32> = None;
        let mut segment_dir: Option<PathBuf> = None;
        let mut writer_opt: Option<SegmentWriter> = None;
        let mut new_dedup_entries: Vec<DedupEntry> = Vec::with_capacity(accepted.len());
        let mut new_dedup_masks: Vec<u64> = Vec::with_capacity(accepted.len());
        let mut first_hand_uid: Option<u64> = None;
        let mut last_hand_uid: Option<u64> = None;
        let mut next_hand_uid = self.manifest.next_hand_uid;
        let mut next_segment_id = self.manifest.next_segment_id;

        if !accepted.is_empty() {
            let seg_id = next_segment_id;
            next_segment_id = next_segment_id.checked_add(1).ok_or_else(|| StorageError::Corrupt {
                path: self.root.join("manifest.json"),
                detail: "next_segment_id overflow".into(),
            })?;
            if self.segment_idx_by_id.contains_key(&seg_id) {
                return Err(StorageError::Corrupt {
                    path: self.root.join("manifest.json"),
                    detail: format!("next_segment_id {seg_id} collides with active segment"),
                });
            }
            let seg_dir = self.root.join("segments").join(segment_dir_name(seg_id));
            let mut writer = SegmentWriter::with_capacity(
                &seg_dir,
                seg_id,
                upload_id,
                opts.store_raw_text,
                accepted.len(),
                est_events,
                est_players,
            );
            let mut player_recs_buf: Vec<PlayerHandRec> = Vec::with_capacity(10);

            for mut hand in accepted {
                let hand_uid = next_hand_uid;
                next_hand_uid = next_hand_uid.checked_add(1).ok_or_else(|| StorageError::Corrupt {
                    path: self.root.join("manifest.json"),
                    detail: "next_hand_uid overflow".into(),
                })?;
                if first_hand_uid.is_none() {
                    first_hand_uid = Some(hand_uid);
                }
                last_hand_uid = Some(hand_uid);

                if let Some(ext) = Self::hand_accounting_ext_if_needed(&hand) {
                    writer.push_accounting_ext(hand_uid, ext);
                }
                hand.hand_rec.hand_uid = hand_uid;
                hand.hand_rec.upload_id = upload_id;
                let rid = hand.hand_rec.room_id;
                let full_len = full_hole_card_count(hand.hand_rec.game_type);

                player_recs_buf.clear();
                let mut room_map_opt: Option<&FastStrMap<u64>> = None;
                let mut hand_exposed_mask: u64 = 0;
                for mut p in hand.players {
                    let pid = if p.rec.player_id != 0 {
                        p.rec.player_id
                    } else {
                        let room_map = *room_map_opt.get_or_insert_with(|| {
                            self.player_cache
                                .as_ref()
                                .expect("player_cache populated above")
                                .get(&rid)
                                .expect("player_cache populated above")
                        });
                        *room_map
                            .get(p.player_name.as_str())
                            .expect("player_cache populated above")
                    };
                    writer.register_player_dict(pid, rid, &p.player_name);
                    p.rec.player_id = pid;
                    p.rec.hand_uid = hand_uid;
                    p.rec.upload_id = upload_id;
                    if p.rec.hole_len >= full_len {
                        hand_exposed_mask |= seat_exposed_bit(p.rec.seat_no);
                    }
                    player_recs_buf.push(p.rec);
                }

                let tournament_hash = hand
                    .tournament_id
                    .as_deref()
                    .map(|t| compute_tournament_hash(Room::from_u8(hand.hand_rec.room_id), t))
                    .unwrap_or(0);
                let room_hand_id_num = hand.room_hand_id.trim().parse::<u64>().unwrap_or(0);
                let local_idx = writer.push_hand_with_meta(
                    hand.hand_rec,
                    &hand.events,
                    &player_recs_buf,
                    &hand.raw_text,
                    tournament_hash,
                    room_hand_id_num,
                );
                new_dedup_entries.push(DedupEntry {
                    dedup_key: hand.hand_rec.dedup_key,
                    hand_uid,
                    segment_id: seg_id,
                    local_idx,
                });
                new_dedup_masks.push(hand_exposed_mask);
            }

            segment_id = Some(seg_id);
            segment_dir = Some(seg_dir);
            writer_opt = Some(writer);
        }

        Ok(PreparedChunkWork {
            writer_lock,
            prepared_overlay_count,
            prepared_ev_overlay_count,
            prepared_ev_backfill_pending,
            prepared_tombstoned_count,
            pending_mask_updates,
            pending_fingerprints,
            upload_id,
            source_str,
            created_at,
            hands_parsed,
            hands_inserted,
            hands_deduped,
            cards_merged,
            hands_quarantined,
            first_hand_uid,
            last_hand_uid,
            next_hand_uid,
            next_segment_id,
            segment_id,
            segment_dir,
            writer: writer_opt,
            new_dedup_entries,
            new_dedup_masks,
            new_overlays,
            new_ev_overlays,
            same_upload_unflushed_ev_deltas,
            preexisting_ev_deltas,
            quarantined,
            chunk_rooms,
            hidden_seats,
        })
    }

    /// Phase 3 (brief write lock) of lock-free streaming chunk ingest: persists dedup/overlay/quarantine,
    /// commits SQLite totals/summaries, registers the built segment, and updates `manifest.json`.
    pub fn commit_prepared_chunk(&mut self, built: BuiltChunkWork) -> Result<ChunkReceipt> {
        self.require_writable()?;
        if !self.owns_segment_output(&built.writer_lock) {
            return Err(StorageError::Busy("chunk belongs to another database".into()));
        }
        let BuiltChunkWork {
            writer_lock: _,
            prepared_overlay_count,
            prepared_ev_overlay_count,
            prepared_ev_backfill_pending,
            prepared_tombstoned_count,
            pending_mask_updates,
            pending_fingerprints,
            upload_id,
            source_str,
            created_at,
            hands_parsed,
            hands_inserted,
            hands_deduped,
            cards_merged,
            hands_quarantined,
            first_hand_uid,
            last_hand_uid,
            next_hand_uid,
            next_segment_id,
            segment_id: new_segment_id,
            segment_dir: _,
            reader: new_reader,
            expected_accounting_ext_hash,
            new_dedup_entries,
            new_dedup_masks,
            new_overlays,
            new_ev_overlays,
            summary_deltas,
            preexisting_ev_deltas,
            quarantined,
            chunk_rooms,
            hidden_seats,
        } = built;

        let uncommitted_seg_dir = new_reader.as_ref().map(|r| r.dir().to_path_buf());
        let drop_uncommitted_segment = |reader: Option<SegmentReader>| {
            drop(reader);
            if let Some(ref dir) = uncommitted_seg_dir {
                let _ = fs::remove_dir_all(dir);
            }
        };

        if (!new_overlays.is_empty() || !new_ev_overlays.is_empty())
            && (self.dedup.on_disk_overlay_count() != prepared_overlay_count
                || self.dedup.on_disk_ev_overlay_count() != prepared_ev_overlay_count
                || self.manifest.ev_overlay_backfill_pending != prepared_ev_backfill_pending
                || self.tombstoned_uploads.len() != prepared_tombstoned_count)
        {
            drop_uncommitted_segment(new_reader);
            return Err(StorageError::Busy(
                "overlay or EV state changed since chunk was prepared; re-prepare chunk".into(),
            ));
        }

        let (
            chunk_index,
            rooms,
            upload_rec,
            flush,
            deltas,
            ev_map,
            prev_q_logged,
            prev_first_uid,
            prev_last_uid,
        ) = {
            let Some(handle) = self.active_uploads.get(&upload_id) else {
                drop_uncommitted_segment(new_reader);
                return Err(StorageError::NotFound(format!("inactive upload {upload_id}")));
            };
            let chunk_index = handle.chunks_written.saturating_add(1);
            let rooms: BTreeSet<_> = handle.rooms.union(&chunk_rooms).cloned().collect();
            let upload_rec = UploadRecord {
                upload_id,
                created_at,
                source_path: source_str,
                rooms_json: serde_json::to_string(&rooms)?,
                hands_parsed: handle.hands_parsed + hands_parsed,
                hands_inserted: handle.hands_inserted + hands_inserted,
                hands_deduped: handle.hands_deduped + hands_deduped,
                cards_merged: handle.cards_merged + cards_merged,
                hands_quarantined: handle.hands_quarantined + hands_quarantined,
                tombstoned: false,
            };

            // Flush the first chunk, every 20 chunks or at 500k distinct pending players.
            let pending = &handle.pending_summary_deltas;
            let flush = chunk_index == 1
                || chunk_index % SUMMARY_FLUSH_INTERVAL_CHUNKS == 0
                || (pending.len() + summary_deltas.len() >= SUMMARY_FLUSH_MAX_PLAYERS
                    && pending.len()
                        + summary_deltas
                            .iter()
                            .filter(|(pid, _)| !pending.contains_key(pid))
                            .count()
                        >= SUMMARY_FLUSH_MAX_PLAYERS);
            let mut deltas = summary_deltas;
            if flush && !pending.is_empty() {
                // Merge into a temporary vector only on flush. Keep the existing map intact
                // and index just this chunk instead of copying the whole accumulator.
                let mut incoming: HashMap<_, _> = deltas.into_iter().collect();
                deltas = Vec::with_capacity(pending.len() + incoming.len());
                for (&pid, &previous) in pending.iter() {
                    let mut combined = previous;
                    if let Some(d) = incoming.remove(&pid) {
                        combined.merge(d);
                    }
                    deltas.push((pid, combined));
                }
                deltas.extend(incoming);
            }
            let ev_map: HashMap<u64, HashMap<(u32, u64), PlayerSummaryDelta>> = if flush
                && (!handle.pending_ev_deltas.is_empty() || !preexisting_ev_deltas.is_empty())
            {
                let mut merged_ev = handle.pending_ev_deltas.clone();
                for &(orig_uid, huid, pid, d) in &preexisting_ev_deltas {
                    merged_ev
                        .entry(pid)
                        .or_default()
                        .entry((orig_uid, huid))
                        .or_default()
                        .merge(d);
                }
                merged_ev
            } else {
                HashMap::new()
            };
            (
                chunk_index,
                rooms,
                upload_rec,
                flush,
                deltas,
                ev_map,
                handle.quarantine_logged_sqlite,
                handle.first_hand_uid,
                handle.last_hand_uid,
            )
        };

        let sqlite_ev_for_gen = self.meta.get_ev_overlay_committed_for_gen()?;
        let eff_ev_before =
            effective_ev_overlay_committed_count(&self.manifest, sqlite_ev_for_gen);
        if let Some(exp_ev) = eff_ev_before {
            let on_disk_ev = self.dedup.on_disk_ev_overlay_count();
            if on_disk_ev != exp_ev {
                drop_uncommitted_segment(new_reader);
                return Err(StorageError::Corrupt {
                    path: self.root.join("ev_overlay.log"),
                    detail: format!(
                        "ev_overlay.log count mismatch before chunk commit: on_disk={on_disk_ev}, expected={exp_ev}"
                    ),
                });
            }
        }

        let has_new_seg = new_segment_id.is_some();
        let other_pending = self
            .summary_uploads()
            .any(|h| {
                h.upload_id != upload_id
                    && (!h.pending_summary_deltas.is_empty() || !h.pending_ev_deltas.is_empty())
            });
        let this_has_summary_work = !deltas.is_empty()
            || !ev_map.is_empty()
            || !preexisting_ev_deltas.is_empty()
            || self.active_uploads.get(&upload_id).is_some_and(|h| {
                !h.pending_summary_deltas.is_empty() || !h.pending_ev_deltas.is_empty()
            });
        let next_dirty = self.summary_dirty_on_open || other_pending || this_has_summary_work;
        let dirty_changed = next_dirty != self.manifest.summary_dirty;
        let manifest_needs_write = has_new_seg
            || dirty_changed
            || !new_overlays.is_empty()
            || !new_ev_overlays.is_empty()
            || !new_dedup_entries.is_empty()
            || !quarantined.is_empty();

        let mut next_manifest = self.manifest.clone();
        let next_commit_seq = if manifest_needs_write {
            let seq = self.manifest.upload_commit_seq.saturating_add(1).max(1);
            next_manifest.upload_commit_seq = seq;
            next_manifest.summary_dirty = next_dirty;
            if has_new_seg || !new_dedup_entries.is_empty() {
                next_manifest.manifest_generation =
                    self.manifest.manifest_generation.saturating_add(1).max(1);
                next_manifest.next_hand_uid = next_hand_uid;
                next_manifest.next_segment_id = next_segment_id;
                next_manifest.dedup_committed_count = Some(
                    self.manifest
                        .dedup_committed_count
                        .unwrap_or_else(|| self.dedup.on_disk_entry_count())
                        + new_dedup_entries.len() as u64,
                );
            }
            if !new_overlays.is_empty() || next_manifest.overlay_committed_count.is_some() {
                next_manifest.overlay_committed_count = Some(
                    self.manifest
                        .overlay_committed_count
                        .unwrap_or_else(|| self.dedup.on_disk_overlay_count())
                        + new_overlays.len() as u64,
                );
            }
            if !new_ev_overlays.is_empty() || eff_ev_before.is_some() {
                next_manifest.ev_overlay_committed_count = Some(
                    eff_ev_before.unwrap_or_else(|| self.dedup.on_disk_ev_overlay_count())
                        + new_ev_overlays.len() as u64,
                );
            }
            if let Some(seg_id) = new_segment_id {
                next_manifest.active_segments.push(seg_id);
                if let Some(ref reader) = new_reader {
                    match ManifestSegmentBinding::from_reader_with_expected_acct(
                        reader,
                        expected_accounting_ext_hash,
                    ) {
                        Ok(binding) => {
                            next_manifest.segment_bindings.insert(seg_id, binding);
                        }
                        Err(err) => {
                            drop_uncommitted_segment(new_reader);
                            return Err(err);
                        }
                    }
                }
            }
            Some(seq)
        } else {
            None
        };

        let root_ref = &self.root;
        let q_path = root_ref
            .join("quarantine")
            .join(format!("upload_{upload_id:06}.jsonl"));
        let mut manifest_published = false;
        let commit_res = self.dedup.try_commit_chunk_logs(
            &new_dedup_entries,
            &new_dedup_masks,
            &new_overlays,
            &new_ev_overlays,
            |logs| {
                let (jsonl_prev_bytes, jsonl_committed_bytes, jsonl_slice_hash) =
                    if !quarantined.is_empty() {
                        let mut q_buf = Vec::with_capacity(quarantined.len() * 256);
                        for (room_hint, raw_snippet, reason) in &quarantined {
                            let line = serde_json::json!({
                                "upload_id": upload_id,
                                "source_path": &upload_rec.source_path,
                                "room_hint": room_hint,
                                "reason": reason.to_string(),
                                "raw_snippet": raw_snippet,
                            });
                            serde_json::to_writer(&mut q_buf, &line)?;
                            q_buf.push(b'\n');
                        }
                        let slice_hash =
                            format!("{:016x}", xxhash_rust::xxh3::xxh3_64(&q_buf));
                        let file = OpenOptions::new()
                            .create(true)
                            .truncate(false)
                            .write(true)
                            .open(&q_path)?;
                        let (tracked_file, prev_len) = logs.track_with_len(file)?;
                        tracked_file.write_all(&q_buf)?;
                        tracked_file.sync_all()?;
                        use std::io::Seek as _;
                        let end_len = tracked_file
                            .stream_position()
                            .unwrap_or(prev_len + (q_buf.len() as u64));
                        (prev_len, end_len, Some(slice_hash))
                    } else {
                        (0, 0, None)
                    };
                if let Some(seq) = next_commit_seq {
                    next_manifest.pending_upload_commit = Some(PendingUploadCommit {
                        seq,
                        upload_id: upload_rec.upload_id,
                        created_at: upload_rec.created_at,
                        source_path: upload_rec.source_path.clone(),
                        rooms_json: upload_rec.rooms_json.clone(),
                        hands_parsed: upload_rec.hands_parsed,
                        hands_inserted: upload_rec.hands_inserted,
                        hands_deduped: upload_rec.hands_deduped,
                        cards_merged: upload_rec.cards_merged,
                        hands_quarantined: upload_rec.hands_quarantined,
                        quarantined_in_chunk: hands_quarantined,
                        quarantine_jsonl_prev_bytes: jsonl_prev_bytes,
                        quarantine_jsonl_committed_bytes: jsonl_committed_bytes,
                        quarantine_jsonl_slice_hash: jsonl_slice_hash,
                        quarantine_prev_sqlite_count: prev_q_logged,
                    });
                    next_manifest.updated_at = now_unix_secs();
                    stamp_manifest_mutation(root_ref, &mut next_manifest);
                }
                self.meta.commit_upload_chunk_and_publish(
                    &upload_rec,
                    &quarantined,
                    prev_q_logged,
                    next_commit_seq,
                    || {
                        if manifest_needs_write {
                            Self::write_manifest_at(root_ref, &next_manifest)?;
                            manifest_published = true;
                        }
                        Ok(())
                    },
                )
            },
        );
        if let Err((err, logs)) = commit_res {
            if !manifest_published {
                let rollback_res = if self.test_fail_log_rollback() {
                    drop(logs);
                    Err(StorageError::Io(std::io::Error::other(
                        "injected log rollback failure",
                    )))
                } else {
                    logs.rollback()
                };
                if let Err(rb_err) = rollback_res {
                    drop_uncommitted_segment(new_reader);
                    self.pending_commit_recovery_required = true;
                    return Err(StorageError::Corrupt {
                        path: self.root.clone(),
                        detail: format!("{err}; log rollback failed (reopen required): {rb_err}"),
                    });
                }
                drop_uncommitted_segment(new_reader);
                return Err(err);
            }
            let restore_res = if self.test_fail_manifest_restore() {
                Err(StorageError::Io(std::io::Error::other(
                    "injected manifest restoration failure",
                )))
            } else {
                Self::write_manifest_at(&self.root, &self.manifest)
            };
            if restore_res.is_ok() {
                let rollback_res = if self.test_fail_log_rollback() {
                    drop(logs);
                    Err(StorageError::Io(std::io::Error::other(
                        "injected log rollback failure",
                    )))
                } else {
                    logs.rollback()
                };
                if let Err(rb_err) = rollback_res {
                    drop_uncommitted_segment(new_reader);
                    self.pending_commit_recovery_required = true;
                    return Err(StorageError::Corrupt {
                        path: self.root.clone(),
                        detail: format!("{err}; log rollback failed (reopen required): {rb_err}"),
                    });
                }
                drop_uncommitted_segment(new_reader);
            } else {
                // Keep all logs, quarantine JSONL, and new segment directory intact so
                // `next_manifest` on disk reconciles cleanly on next reopen.
                drop(logs);
                drop(new_reader);
                self.pending_commit_recovery_required = true;
            }
            return Err(err);
        }

        // Manifest, SQLite upload/quarantine row, and dedup/overlay logs are all durably committed.
        self.manifest = next_manifest;
        let new_seg_hdr = new_reader.as_ref().map(|r| *r.header());
        if let Some(handle) = self.active_uploads.get_mut(&upload_id) {
            handle.chunks_written = chunk_index;
            handle.segment_ids.extend(new_segment_id);
            handle.rooms = rooms;
            handle.hands_parsed = upload_rec.hands_parsed;
            handle.hands_inserted = upload_rec.hands_inserted;
            handle.hands_deduped = upload_rec.hands_deduped;
            handle.cards_merged = upload_rec.cards_merged;
            handle.hands_quarantined = upload_rec.hands_quarantined;
            handle.quarantine_logged_sqlite =
                handle.quarantine_logged_sqlite.saturating_add(hands_quarantined);
            handle.first_hand_uid = prev_first_uid.or(first_hand_uid);
            handle.last_hand_uid = last_hand_uid.or(prev_last_uid);
            for (player, seats) in hidden_seats {
                handle.hidden_seats.entry(player).or_default().merge(seats);
            }
        }
        // Dropped, cancelled or failed preparations must not suppress a later retry.
        self.dedup.set_exposed_masks_batch(&pending_mask_updates);
        if let Some(seen) = &mut self.quarantine_seen {
            seen.extend(pending_fingerprints);
        }

        if let Some(reader) = new_reader {
            let idx = self.segments.len();
            self.segments.push(reader);
            self.index_segment(idx);
            self.invalidate_player_room_caches();
        }
        if let Some(hdr) = new_seg_hdr {
            self.update_live_counts_on_segment_append(&hdr);
        } else {
            self.cached_disk_bytes
                .store(DISK_BYTES_UNSET, Ordering::Relaxed);
        }

        // Flush `player_summary` strictly AFTER manifest + segment publication so a manifest write
        // failure can never leak phantom summary hands into SQLite.
        let can_clear_dirty = !self.summary_dirty_on_open
            && !self.summary_uploads().any(|h| {
                h.upload_id != upload_id
                    && (!h.pending_summary_deltas.is_empty() || !h.pending_ev_deltas.is_empty())
            });
        if flush && (!deltas.is_empty() || !ev_map.is_empty()) {
            let (sql_ev_checks, owner_ram_routes) =
                match self.partition_ev_deltas_for_flush(upload_id, &deltas, &ev_map) {
                    Ok(v) => v,
                    Err(err) => {
                        if let Some(handle) = self.active_uploads.get_mut(&upload_id) {
                            handle.pending_summary_deltas = deltas.into_iter().collect();
                            handle.pending_ev_deltas = ev_map;
                            if let Some(fuid) = first_hand_uid {
                                handle.unflushed_from_hand_uid.get_or_insert(fuid);
                            }
                        }
                        return Err(err);
                    }
                };
            let target_gen = can_clear_dirty.then_some(self.manifest.manifest_generation);
            let unapplied = match self.meta.apply_ingest_summary_deltas_with_gen_returning_unapplied(
                &sql_ev_checks,
                &deltas,
                target_gen,
            ) {
                Ok(u) => u,
                Err(err) => {
                    if let Some(handle) = self.active_uploads.get_mut(&upload_id) {
                        handle.pending_summary_deltas = deltas.into_iter().collect();
                        handle.pending_ev_deltas = ev_map;
                        if let Some(fuid) = first_hand_uid {
                            handle.unflushed_from_hand_uid.get_or_insert(fuid);
                        }
                    }
                    return Err(err);
                }
            };
            if let Some(handle) = self.active_uploads.get_mut(&upload_id) {
                handle.pending_summary_deltas.clear();
                handle.pending_ev_deltas.clear();
                handle.unflushed_from_hand_uid = None;
            }
            let ram_routed_ok = self.apply_owner_ram_ev_routes(owner_ram_routes);
            let routed_all = unapplied.is_empty() && ram_routed_ok;
            if !routed_all {
                self.summary_dirty_on_open = true;
                let _ = self.meta.set_summary_dirty_flag(true);
            }
            if !routed_all && !self.manifest.summary_dirty {
                let mut dirty_manifest = self.manifest.clone();
                dirty_manifest.summary_dirty = true;
                dirty_manifest.updated_at = now_unix_secs();
                self.write_manifest_snapshot(&dirty_manifest)?;
                self.manifest = dirty_manifest;
            } else if routed_all && can_clear_dirty && self.manifest.summary_dirty {
                let mut clean_manifest = self.manifest.clone();
                clean_manifest.summary_dirty = false;
                clean_manifest.updated_at = now_unix_secs();
                self.write_manifest_snapshot(&clean_manifest)?;
                self.manifest = clean_manifest;
            }
        } else if !deltas.is_empty() || !preexisting_ev_deltas.is_empty() {
            let mut sql_check_pids: Vec<u64> = Vec::new();
            for &(orig_uid, huid, pid, _) in &preexisting_ev_deltas {
                if !self.is_hand_in_any_unflushed_ram(orig_uid, huid)
                    && !sql_check_pids.contains(&pid)
                {
                    sql_check_pids.push(pid);
                }
            }
            if let Some(handle) = self.active_uploads.get_mut(&upload_id) {
                if let Some(fuid) = first_hand_uid {
                    handle.unflushed_from_hand_uid.get_or_insert(fuid);
                }
                for (pid, d) in deltas {
                    handle
                        .pending_summary_deltas
                        .entry(pid)
                        .or_default()
                        .merge(d);
                }
                for (orig_uid, huid, pid, d) in preexisting_ev_deltas {
                    handle
                        .pending_ev_deltas
                        .entry(pid)
                        .or_default()
                        .entry((orig_uid, huid))
                        .or_default()
                        .merge(d);
                }
            }
            if !sql_check_pids.is_empty() {
                let mut check_reqs: Vec<(u64, u64)> = Vec::new();
                if let Some(handle) = self.active_uploads.get(&upload_id) {
                    for pid in sql_check_pids {
                        if let Some(by_hand) = handle.pending_ev_deltas.get(&pid) {
                            let sql_cnt = by_hand
                                .keys()
                                .filter(|&&(orig_uid, huid)| {
                                    !self.is_hand_in_any_unflushed_ram(orig_uid, huid)
                                })
                                .count() as u64;
                            if sql_cnt > 0 {
                                let needed = sql_cnt
                                    .max(self.expected_sqlite_hands_for_pid(pid, None, 0)?);
                                check_reqs.push((pid, needed));
                            }
                        }
                    }
                }
                let mut any_missing_sql = false;
                for (pid, needed) in check_reqs {
                    let have = self.meta.get_player_summary(pid)?.map_or(0, |r| r.hands);
                    if have < needed {
                        any_missing_sql = true;
                        break;
                    }
                }
                if any_missing_sql {
                    self.summary_dirty_on_open = true;
                    let _ = self.meta.set_summary_dirty_flag(true);
                    if !self.manifest.summary_dirty {
                        let mut dirty_manifest = self.manifest.clone();
                        dirty_manifest.summary_dirty = true;
                        dirty_manifest.updated_at = now_unix_secs();
                        self.write_manifest_snapshot(&dirty_manifest)?;
                        self.manifest = dirty_manifest;
                    }
                }
            }
        } else if flush && can_clear_dirty && self.manifest.summary_dirty {
            self.meta
                .set_summary_generation(self.manifest.manifest_generation)?;
            let mut clean_manifest = self.manifest.clone();
            clean_manifest.summary_dirty = false;
            clean_manifest.updated_at = now_unix_secs();
            self.write_manifest_snapshot(&clean_manifest)?;
            self.manifest = clean_manifest;
        }

        if !new_dedup_entries.is_empty() && self.meta.has_hand_bookmarks_with_dedup()? {
            let rebind_pairs: Vec<(u64, u64)> = new_dedup_entries
                .iter()
                .map(|e| (e.dedup_key, e.hand_uid))
                .collect();
            let _ = self.meta.rebind_hand_bookmarks_by_dedup(&rebind_pairs)?;
        }

        Ok(ChunkReceipt {
            upload_id,
            chunk_index,
            segment_id: new_segment_id,
            hands_parsed,
            hands_inserted,
            hands_deduped,
            cards_merged,
            hands_quarantined,
            first_hand_uid,
            last_hand_uid,
            rooms: chunk_rooms.into_iter().collect(),
        })
    }

    /// Flush one chunk of verified `CanonicalHand`s and quarantined entries into an active
    /// streaming upload, writing at most one immutable v2 segment and updating `dedup.idx`,
    /// `card_overlay.log`, `uploads`, `quarantine_log`, and `player_summary` incrementally.
    pub fn append_upload_chunk(
        &mut self,
        upload_id: u32,
        hands: Vec<CanonicalHand>,
        quarantined: Vec<(String, String, QuarantineReason)>,
    ) -> Result<ChunkReceipt> {
        let prepared = self.prepare_upload_chunk(upload_id, hands, quarantined)?;
        let built = prepared.build_segment()?;
        self.commit_prepared_chunk(built)
    }

    /// Finalize an active streaming upload, flushing any deferred `player_summary` deltas into
    /// SQLite in a single transaction, and return its cumulative [`UploadReceipt`].
    /// If the flush fails, retry this ID before the next import, rollback or compaction
    /// commit. Those operations finish the closed upload automatically.
    pub fn finish_streaming_upload(&mut self, upload_id: u32) -> Result<UploadReceipt> {
        self.require_writable()?;
        let mut handle = self
            .active_uploads
            .remove(&upload_id)
            .or_else(|| self.pending_finishes.remove(&upload_id))
            .ok_or_else(|| {
                StorageError::NotFound(format!("active streaming upload {upload_id} not found"))
            })?;
        // No worker can append after finish, even when SQLite needs a retry.
        if self.active_uploads.is_empty() {
            self.dedup.unload_dedup_index();
            self.quarantine_seen = None;
        }
        let still_dirty = self.summary_dirty_on_open
            || self.summary_uploads().any(|h| {
                !h.pending_summary_deltas.is_empty() || !h.pending_ev_deltas.is_empty()
            });
        let target_gen = (!still_dirty).then_some(self.manifest.manifest_generation);
        let mut routed_all = true;
        if !handle.pending_summary_deltas.is_empty() || !handle.pending_ev_deltas.is_empty() {
            let mut deltas: Vec<(u64, PlayerSummaryDelta)> =
                std::mem::take(&mut handle.pending_summary_deltas)
                    .into_iter()
                    .collect();
            deltas.sort_unstable_by_key(|(pid, _)| *pid);
            let ev_map = std::mem::take(&mut handle.pending_ev_deltas);
            let (sql_ev_checks, owner_ram_routes) =
                match self.partition_ev_deltas_for_flush(upload_id, &deltas, &ev_map) {
                    Ok(v) => v,
                    Err(err) => {
                        handle.pending_summary_deltas = deltas.into_iter().collect();
                        handle.pending_ev_deltas = ev_map;
                        self.pending_finishes.insert(upload_id, handle);
                        return Err(err);
                    }
                };
            let unapplied = match self.meta.apply_ingest_summary_deltas_with_gen_returning_unapplied(
                &sql_ev_checks,
                &deltas,
                target_gen,
            ) {
                Ok(u) => u,
                Err(err) => {
                    // Preserve deltas for reads and retries without blocking rollback or compaction.
                    handle.pending_summary_deltas = deltas.into_iter().collect();
                    handle.pending_ev_deltas = ev_map;
                    self.pending_finishes.insert(upload_id, handle);
                    return Err(err);
                }
            };
            handle.unflushed_from_hand_uid = None;
            let ram_routed_ok = self.apply_owner_ram_ev_routes(owner_ram_routes);
            routed_all = unapplied.is_empty() && ram_routed_ok;
            if !routed_all {
                self.summary_dirty_on_open = true;
                let _ = self.meta.set_summary_dirty_flag(true);
            }
        } else if !still_dirty && self.manifest.summary_dirty {
            self.meta
                .set_summary_generation(self.manifest.manifest_generation)?;
        }
        let next_still_dirty = still_dirty || !routed_all;
        self.cached_disk_bytes
            .store(DISK_BYTES_UNSET, Ordering::Relaxed);
        if self.manifest.summary_dirty != next_still_dirty
            || self.manifest.pending_upload_commit.is_some()
        {
            let mut next_manifest = self.manifest.clone();
            next_manifest.summary_dirty = next_still_dirty;
            next_manifest.pending_upload_commit = None;
            next_manifest.updated_at = now_unix_secs();
            self.write_manifest_snapshot(&next_manifest)?;
            self.manifest = next_manifest;
        }
        if self.active_uploads.is_empty() {
            let _ = self.meta.checkpoint_passive();
        }
        Ok(UploadReceipt {
            upload_id: handle.upload_id,
            segment_id: handle.segment_ids.last().copied(),
            hands_parsed: handle.hands_parsed,
            hands_inserted: handle.hands_inserted,
            hands_deduped: handle.hands_deduped,
            cards_merged: handle.cards_merged,
            hands_quarantined: handle.hands_quarantined,
            first_hand_uid: handle.first_hand_uid,
            last_hand_uid: handle.last_hand_uid,
            rooms: handle.rooms.into_iter().collect(),
            hidden_seats: handle.hidden_seats,
        })
    }

    /// Cancel an active streaming upload. If `rollback_committed` is `true`, all chunks already
    /// committed under `upload_id` are immediately tombstoned and subtracted from `player_summary`.
    /// If zero hands/overlays/quarantine were processed, removes the empty upload row cleanly.
    pub fn cancel_streaming_upload(
        &mut self,
        upload_id: u32,
        rollback_committed: bool,
    ) -> Result<UploadReceipt> {
        let receipt = self.finish_streaming_upload(upload_id)?;
        if receipt.hands_parsed == 0
            && receipt.hands_inserted == 0
            && receipt.hands_deduped == 0
            && receipt.cards_merged == 0
            && receipt.hands_quarantined == 0
        {
            let _ = self.meta.delete_empty_upload(upload_id);
        } else if rollback_committed {
            let _ = self.rollback_upload(upload_id)?;
        }
        Ok(receipt)
    }

    /// Ingest a batch of verified `CanonicalHand`s and quarantined entries with explicit [`IngestOptions`].
    pub fn ingest_hands_with_options(
        &mut self,
        source: impl AsRef<str>,
        hands: Vec<CanonicalHand>,
        quarantined: Vec<(String, String, QuarantineReason)>,
        opts: IngestOptions,
    ) -> Result<UploadReceipt> {
        let upload_id = self.begin_streaming_upload(source, opts)?;
        match self.append_upload_chunk(upload_id, hands, quarantined) {
            Ok(_) => self.finish_streaming_upload(upload_id),
            Err(err) => {
                let removed = self.active_uploads.remove(&upload_id);
                if !self.pending_commit_recovery_required
                    && removed.is_some_and(|h| {
                        !h.pending_summary_deltas.is_empty()
                            || !h.pending_ev_deltas.is_empty()
                            || h.hands_inserted > 0
                            || h.cards_merged > 0
                    })
                {
                    self.summary_dirty_on_open = true;
                    if !self.manifest.summary_dirty {
                        let mut dirty_manifest = self.manifest.clone();
                        dirty_manifest.summary_dirty = true;
                        dirty_manifest.updated_at = now_unix_secs();
                        if self.write_manifest_snapshot(&dirty_manifest).is_ok() {
                            self.manifest = dirty_manifest;
                        }
                    }
                    let _ = self.meta.set_summary_dirty_flag(true);
                }
                Err(err)
            }
        }
    }

    /// Ingest a batch of verified `CanonicalHand`s and quarantined `(room_hint, raw_snippet, QuarantineReason)` entries
    /// as a single atomic `upload_id` (with `store_raw_text = true`).
    ///
    /// Delegates cleanly to the streaming v2 chunked upload pipeline.
    pub fn ingest_hands(
        &mut self,
        source: impl AsRef<str>,
        hands: Vec<CanonicalHand>,
        quarantined: Vec<(String, String, QuarantineReason)>,
    ) -> Result<UploadReceipt> {
        self.ingest_hands_with_options(source, hands, quarantined, IngestOptions::default())
    }

    /// Iterate all live hands for `player_id` across all active segments using O(1) Bloom pruning
    /// + O(log P) CSR binary search, automatically merging `card_overlay.log` hole cards and
    /// skipping tombstoned `upload_id`s.
    pub fn iter_player_hands(&self, player_id: u64) -> PlayerHandIter<'_> {
        PlayerHandIter {
            db: self,
            player_id,
            seg_idx: 0,
            current_slice: &[],
            pos_in_slice: 0,
        }
    }

    /// Union of `header.game_mask` across all non-tombstoned segments containing `player_id`.
    /// Uses O(log P) CSR binary searches in memory (0 disk scans!). Returns `u32::MAX` if a segment
    /// containing `player_id` has an unpopulated (`0`) legacy `game_mask`.
    pub fn player_segments_game_mask(&self, player_id: u64) -> u32 {
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let mut mask = 0u32;
        for seg in &self.segments {
            let hdr = seg.header();
            if has_tombstones
                && hdr.upload_id != 0
                && self.tombstoned_uploads.contains(&hdr.upload_id)
            {
                continue;
            }
            if seg.player_csr_entry(player_id).is_some() {
                if hdr.game_mask == 0 {
                    return u32::MAX;
                }
                mask |= hdr.game_mask;
            }
        }
        mask
    }

    fn for_each_player_hand_control<F>(
        &self,
        player_id: u64,
        game_type_filter: Option<GameType>,
        mut f: F,
    ) where
        F: FnMut(PlayerHandItem<'_>) -> bool,
    {
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let has_overlays = self.dedup.has_live_overlays(&self.tombstoned_uploads);
        let mut keep_going = true;
        let gt_filter = game_type_filter.map(|g| (g as u8, 1u32 << (g as u8)));

        for seg in &self.segments {
            if !keep_going {
                break;
            }
            let hdr = seg.header();
            if has_tombstones
                && hdr.upload_id != 0
                && self.tombstoned_uploads.contains(&hdr.upload_id)
            {
                continue;
            }
            if let Some((_, gt_bit)) = gt_filter {
                if hdr.game_mask != 0 && (hdr.game_mask & gt_bit) == 0 {
                    continue;
                }
            }
            let seg_id = hdr.segment_id;
            let hands = seg.hands();
            seg.for_each_player_hand_rec(player_id, |raw_rec| {
                if !keep_going {
                    return;
                }
                if has_tombstones && self.tombstoned_uploads.contains(&raw_rec.upload_id) {
                    return;
                }
                if let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) {
                    if let Some((gt_u8, _)) = gt_filter {
                        if hand.game_type != gt_u8 {
                            return;
                        }
                    }
                    let mut rec = raw_rec;
                    let mut hand_val = *hand;
                    if has_overlays {
                        self.dedup.apply_hand_and_player_overlays(
                            &mut hand_val,
                            &mut rec,
                            &self.tombstoned_uploads,
                        );
                    }
                    seg.with_hand_events(hand, |events| {
                        keep_going = f(PlayerHandItem {
                            player: rec,
                            hand: &hand_val,
                            events,
                            segment_id: seg_id,
                        });
                    });
                }
            });
        }
    }

    /// Tight bounded-RAM callback scan over all live hands for `player_id`
    /// (uses 16-slot LRU block cache on v2/v3, with merged `card_overlay.log` hole cards & tombstoned `upload_id` filtering).
    pub fn for_each_player_hand<F>(&self, player_id: u64, mut f: F)
    where
        F: FnMut(PlayerHandItem<'_>),
    {
        self.for_each_player_hand_control(player_id, None, |item| {
            f(item);
            true
        });
    }

    /// Zero-event header-only scan over all live hands for `player_id`,
    /// preserving tombstone and hole-card overlay merging at pure mmap speed.
    pub fn for_each_player_hand_header<F>(&self, player_id: u64, mut f: F)
    where
        F: FnMut(&HandRec, &PlayerHandRec),
    {
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let has_overlays = self.dedup.has_live_overlays(&self.tombstoned_uploads);

        for seg in &self.segments {
            let hdr = seg.header();
            if has_tombstones
                && hdr.upload_id != 0
                && self.tombstoned_uploads.contains(&hdr.upload_id)
            {
                continue;
            }
            let hands = seg.hands();
            seg.for_each_player_hand_rec(player_id, |raw_rec| {
                if has_tombstones && self.tombstoned_uploads.contains(&raw_rec.upload_id) {
                    return;
                }
                if let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) {
                    let mut rec = raw_rec;
                    let mut hand_val = *hand;
                    if has_overlays {
                        self.dedup.apply_hand_and_player_overlays(
                            &mut hand_val,
                            &mut rec,
                            &self.tombstoned_uploads,
                        );
                    }
                    f(&hand_val, &rec);
                }
            });
        }
    }

    /// Tight bounded-RAM callback scan over all live hands for `player_id` matching a single `GameType`,
    /// skipping segments whose `header.game_mask` contains zero hands of that discipline.
    pub fn for_each_player_hand_game<F>(&self, player_id: u64, game_type: GameType, mut f: F)
    where
        F: FnMut(PlayerHandItem<'_>),
    {
        self.for_each_player_hand_control(player_id, Some(game_type), |item| {
            f(item);
            true
        });
    }

    /// Ephemeral, cooperatively cancellable single-player scan over an explicit list of segment
    /// indices (`seg_indices`), visiting either hands matching `game_type` (`want_same_game == true`)
    /// or non-matching hands (`want_same_game == false`).
    ///
    /// Decompresses `player_hands.zst` and `events.zst` blocks ephemerally in reusable thread-local
    /// buffers (sorted by `hand_local_idx`, zero LRU cache bloat, zero unnecessary event decoding
    /// for skipped hands). Returns `Ok(true)` if finished cleanly or `Ok(false)` if cancelled.
    pub fn scan_player_game_segments_cancellable<F>(
        &self,
        player_id: u64,
        seg_indices: &[usize],
        game_type: GameType,
        want_same_game: bool,
        is_cancelled: &dyn Fn() -> bool,
        mut f: F,
    ) -> Result<bool>
    where
        F: FnMut(&HandRec, &PlayerHandRec, &[EventV2Rec]),
    {
        if seg_indices.is_empty() {
            return Ok(!is_cancelled());
        }
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let target_gt = game_type as u8;

        let has_overlays = self.has_overlays() || self.has_live_ev_overlays();

        for &seg_idx in seg_indices {
            if is_cancelled() {
                return Ok(false);
            }
            let Some(seg) = self.segments.get(seg_idx) else {
                continue;
            };
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && self.tombstoned_uploads.contains(&hdr.upload_id) {
                continue;
            }
            let hands = seg.hands();
            let mut recs = self.read_multi_player_hands_checked(
                seg,
                &[(player_id, None, None)],
                0,
                false,
                None,
                |raw_rec, _, _| {
                    if has_tombstones && self.tombstoned_uploads.contains(&raw_rec.upload_id) {
                        return false;
                    }
                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        return false;
                    };
                    (hand.game_type == target_gt) == want_same_game
                },
            )?;
            if recs.is_empty() {
                continue;
            }
            if recs.len() > 1 {
                recs.sort_unstable_by_key(|r| r.hand_local_idx);
            }
            let is_v2 = seg.is_v2();
            let completed = segment::with_event_blk_buf(|ev_buf| -> Result<bool> {
                let mut cur_blk: Option<(usize, u64, usize)> = None;
                for (idx_r, rec) in recs.iter().enumerate() {
                    if (idx_r & 63) == 0 && is_cancelled() {
                        return Ok(false);
                    }
                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                        continue;
                    };
                    let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                        &[]
                    } else if !is_v2 {
                        seg.try_hand_events_v1(hand)?
                    } else {
                        let b_idx = seg.event_block_for_hand_idx(rec.hand_local_idx);
                        if cur_blk.is_none_or(|(b, _, _)| b != b_idx) {
                            if is_cancelled() {
                                return Ok(false);
                            }
                            cur_blk = seg
                                .read_event_block_into(b_idx, ev_buf)?
                                .map(|(_, _, base_off, len)| (b_idx, base_off, len));
                        }
                        if let Some((_, base_off, ev_len)) = cur_blk {
                            let s_off = hand.event_offset.saturating_sub(base_off) as usize;
                            let e_off = s_off.saturating_add(hand.event_count as usize);
                            ev_buf[..ev_len].get(s_off..e_off).unwrap_or(&[])
                        } else {
                            &[]
                        }
                    };
                    let mut hand_val = *hand;
                    let mut rec_val = *rec;
                    if has_overlays {
                        self.dedup.apply_hand_and_player_overlays(
                            &mut hand_val,
                            &mut rec_val,
                            &self.tombstoned_uploads,
                        );
                    }
                    f(&hand_val, &rec_val, ev_slice);
                }
                Ok(true)
            })?;
            if !completed {
                return Ok(false);
            }
        }
        Ok(!is_cancelled())
    }

    /// Parallel segment-level fold over all live hands for `player_id`, merging card overlays and
    /// filtering tombstones while lazily decompressing `events.zst` ONLY when `with_events` is invoked.
    ///
    /// Preserves exact deterministic segment order and returns `Ok(None)` if `is_cancelled()` fires.
    pub fn fold_player_hands_lazy_events_parallel<S, Init, F>(
        &self,
        player_id: u64,
        is_cancelled: &(dyn Fn() -> bool + Sync),
        init_seg: Init,
        visit: F,
    ) -> Result<Option<Vec<S>>>
    where
        S: Send,
        Init: Fn() -> S + Sync,
        F: Fn(&mut S, &HandRec, &PlayerHandRec, &mut dyn FnMut(&mut dyn FnMut(&[EventV2Rec])))
            + Sync,
    {
        if is_cancelled() {
            return Ok(None);
        }
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let tombstoned = &self.tombstoned_uploads;
        let mut matching_segs: Vec<&SegmentReader> = Vec::new();
        for seg in &self.segments {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                continue;
            }
            if seg.checked_player_csr_entry(player_id)?.is_some_and(|e| e.count > 0) {
                matching_segs.push(seg);
            }
        }

        if matching_segs.is_empty() {
            return Ok(Some(Vec::new()));
        }

        let has_overlays = self.dedup.has_live_overlays(tombstoned);
        let has_ev_overlays = self.dedup.has_live_ev_overlays(tombstoned);

        let process_seg = |seg: &SegmentReader| -> Result<Option<S>> {
            if is_cancelled() {
                return Ok(None);
            }
            let mut acc = init_seg();
            let hands = seg.hands();
            let is_v2 = seg.is_v2();
            let mut aborted = false;
            let mut seen = 0usize;
            let mut err: Option<StorageError> = None;

            segment::with_event_blk_buf(|ev_buf| {
                let mut cur_blk: Option<(usize, u64, usize)> = None;
                seg.for_each_player_hand_rec(player_id, |raw_rec| {
                    if aborted || err.is_some() {
                        return;
                    }
                    if (seen & 255) == 0 && is_cancelled() {
                        aborted = true;
                        return;
                    }
                    seen += 1;
                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                        return;
                    }
                    let Some(base_hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        return;
                    };
                    let mut rec = raw_rec;
                    if has_overlays {
                        self.dedup.apply_overlay(&mut rec, tombstoned);
                    }
                    let mut hand_buf: HandRec;
                    let hand: &HandRec = if has_ev_overlays {
                        hand_buf = *base_hand;
                        self.dedup
                            .apply_ev_overlay(&mut rec, Some(&mut hand_buf.flags), tombstoned);
                        &hand_buf
                    } else {
                        base_hand
                    };
                    let mut with_events = |cb: &mut dyn FnMut(&[EventV2Rec])| {
                        let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                            &[]
                        } else if !is_v2 {
                            if let Err(e) = seg.ensure_events_binding_valid() {
                                err = Some(e);
                                return;
                            }
                            seg.hand_events(hand)
                        } else {
                            let b_idx = seg.event_block_for_hand_idx(rec.hand_local_idx);
                            if cur_blk.is_none_or(|(b, _, _)| b != b_idx) {
                                if is_cancelled() {
                                    aborted = true;
                                    return;
                                }
                                match seg.read_event_block_into(b_idx, ev_buf) {
                                    Ok(info) => {
                                        cur_blk =
                                            info.map(|(_, _, base_off, len)| (b_idx, base_off, len));
                                    }
                                    Err(e) => {
                                        err = Some(e);
                                        return;
                                    }
                                }
                            }
                            if let Some((_, base_off, ev_len)) = cur_blk {
                                let s_off = hand.event_offset.saturating_sub(base_off) as usize;
                                let e_off = s_off.saturating_add(hand.event_count as usize);
                                ev_buf[..ev_len].get(s_off..e_off).unwrap_or(&[])
                            } else {
                                &[]
                            }
                        };
                        cb(ev_slice);
                    };
                    visit(&mut acc, hand, &rec, &mut with_events);
                });
            });

            if let Some(e) = err {
                return Err(e);
            }
            if aborted || is_cancelled() {
                return Ok(None);
            }
            Ok(Some(acc))
        };

        let parts: Vec<Result<Option<S>>> = if matching_segs.len() >= 4 {
            matching_segs.into_par_iter().map(process_seg).collect()
        } else {
            matching_segs.into_iter().map(process_seg).collect()
        };

        if is_cancelled() {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(parts.len());
        for p in parts {
            match p? {
                Some(s) => out.push(s),
                None => return Ok(None),
            }
        }
        Ok(Some(out))
    }

    /// Fallible bounded-RAM streaming variant of [`Database::for_each_player_hand`].
    pub fn try_for_each_player_hand<E, F>(
        &self,
        player_id: u64,
        mut f: F,
    ) -> std::result::Result<(), E>
    where
        F: FnMut(PlayerHandItem<'_>) -> std::result::Result<(), E>,
    {
        let mut err: Option<E> = None;
        self.for_each_player_hand_control(player_id, None, |item| match f(item) {
            Ok(()) => true,
            Err(e) => {
                err = Some(e);
                false
            }
        });
        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Fallible bounded-RAM scan over all live hands for `player_id`, propagating CSR,
    /// player-block, bounds, and event-decompression errors instead of silently substituting zeros.
    pub fn try_for_each_player_hand_checked<F>(&self, player_id: u64, mut f: F) -> Result<()>
    where
        F: FnMut(&HandRec, &PlayerHandRec, &[EventV2Rec]) -> Result<()>,
    {
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let has_overlays = self.has_overlays() || self.has_live_ev_overlays();

        for seg in &self.segments {
            let hdr = seg.header();
            if has_tombstones
                && hdr.upload_id != 0
                && self.tombstoned_uploads.contains(&hdr.upload_id)
            {
                continue;
            }
            if seg
                .checked_player_csr_entry(player_id)?
                .is_none_or(|e| e.count == 0)
            {
                continue;
            }
            seg.ensure_events_binding_valid()?;
            let hands = seg.hands();
            seg.try_for_each_player_hand_rec_while(player_id, |raw_rec| {
                if has_tombstones && self.tombstoned_uploads.contains(&raw_rec.upload_id) {
                    return Ok(true);
                }
                let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                    return Err(StorageError::Corrupt {
                        path: seg.dir().join("hands.bin"),
                        detail: format!(
                            "player_id {player_id} hand_local_idx {} out of bounds (len={})",
                            raw_rec.hand_local_idx,
                            hands.len()
                        ),
                    });
                };
                let mut rec_val = raw_rec;
                let mut hand_val = *hand;
                if has_overlays {
                    self.dedup.apply_hand_and_player_overlays(
                        &mut hand_val,
                        &mut rec_val,
                        &self.tombstoned_uploads,
                    );
                }
                seg.try_with_hand_events(hand, |events| f(&hand_val, &rec_val, events))??;
                Ok(true)
            })?;
        }
        Ok(())
    }

    /// Scan all live hands across the entire database using bounded-RAM LRU block caching (skipping tombstoned uploads).
    pub fn for_each_hand<F>(&self, mut f: F)
    where
        F: FnMut(&HandRec, &[EventV2Rec], u32),
    {
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        for seg in &self.segments {
            let hdr = seg.header();
            if has_tombstones
                && hdr.upload_id != 0
                && self.tombstoned_uploads.contains(&hdr.upload_id)
            {
                continue;
            }
            let seg_id = hdr.segment_id;
            for hand in seg.hands() {
                if has_tombstones && self.tombstoned_uploads.contains(&hand.upload_id) {
                    continue;
                }
                seg.with_hand_events(hand, |events| {
                    f(hand, events, seg_id);
                });
            }
        }
    }

    /// Count live hands for `player_id` using Bloom pruning + CSR binary search (zero decompression for non-compacted segments).
    pub fn player_hand_count(&self, player_id: u64) -> u64 {
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let mut total = 0u64;
        for seg in &self.segments {
            let hdr = seg.header();
            if has_tombstones
                && hdr.upload_id != 0
                && self.tombstoned_uploads.contains(&hdr.upload_id)
            {
                continue;
            }
            let Some(entry) = seg.player_csr_entry(player_id) else {
                continue;
            };
            if entry.count == 0 {
                continue;
            }
            if !has_tombstones || hdr.upload_id != 0 {
                total += entry.count as u64;
            } else {
                seg.for_each_player_hand_rec(player_id, |r| {
                    if !self.tombstoned_uploads.contains(&r.upload_id) {
                        total += 1;
                    }
                });
            }
        }
        total
    }

    /// Fallible variant of [`Database::player_hand_count`] that validates the target player's
    /// CSR lookup without full-file payload hashing or peer decompression.
    pub fn try_player_hand_count(&self, player_id: u64) -> Result<u64> {
        self.try_player_hand_count_cancellable(player_id, &|| false)
    }

    /// Cancellable variant of [`Database::try_player_hand_count`] for hot UI/replayer paths.
    pub fn try_player_hand_count_cancellable(
        &self,
        player_id: u64,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<u64> {
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let mut total = 0u64;
        for (seg_idx, seg) in self.segments.iter().enumerate() {
            if (seg_idx & 63) == 0 && is_cancelled() {
                return Err(StorageError::Cancelled);
            }
            let hdr = seg.header();
            if has_tombstones
                && hdr.upload_id != 0
                && self.tombstoned_uploads.contains(&hdr.upload_id)
            {
                continue;
            }
            let Some(entry) = seg.checked_player_csr_entry_fast(player_id)? else {
                continue;
            };
            if entry.count == 0 {
                continue;
            }
            if !has_tombstones || hdr.upload_id != 0 {
                total += entry.count as u64;
            } else {
                let recs = self.read_multi_player_hands_checked(
                    seg,
                    &[(player_id, None, None)],
                    0,
                    false,
                    None,
                    |r, _, _| !self.tombstoned_uploads.contains(&r.upload_id),
                )?;
                total += recs.len() as u64;
            }
        }
        Ok(total)
    }

    /// Count live hands for `player_id` optionally bounded to inclusive UTC timestamp range `[min_ts, max_ts]`.
    pub fn count_player_hands_in_time_window(
        &self,
        player_id: u64,
        min_ts: Option<i64>,
        max_ts: Option<i64>,
    ) -> Result<u64> {
        if min_ts.is_none() && max_ts.is_none() {
            return self.try_player_hand_count(player_id);
        }
        if let (Some(lo), Some(hi)) = (min_ts, max_ts) {
            if lo > hi {
                return Ok(0);
            }
        }
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let lookup = self.player_rooms_lookup()?;
        let mut total = 0u64;
        for seg in &self.segments {
            let hdr = seg.header();
            if has_tombstones
                && hdr.upload_id != 0
                && self.tombstoned_uploads.contains(&hdr.upload_id)
            {
                continue;
            }
            if let Some(lo) = min_ts {
                if hdr.max_timestamp_utc < lo {
                    continue;
                }
            }
            if let Some(hi) = max_ts {
                if hdr.min_timestamp_utc > hi {
                    continue;
                }
            }
            let Some(entry) = seg.checked_player_csr_entry_fast(player_id)? else {
                continue;
            };
            if entry.count == 0 {
                continue;
            }
            let fully_in_window = min_ts.is_none_or(|lo| hdr.min_timestamp_utc >= lo)
                && max_ts.is_none_or(|hi| hdr.max_timestamp_utc <= hi);
            if fully_in_window && (!has_tombstones || hdr.upload_id != 0) {
                self.check_member_rooms_in_segment(seg, lookup, &[player_id], false)?;
                total += entry.count as u64;
                continue;
            }
            let hands = seg.hands();
            let recs = self.read_multi_player_hands_checked(
                seg,
                &[(player_id, min_ts, max_ts)],
                0,
                false,
                None,
                |raw_rec, lo, hi| {
                    if has_tombstones && self.tombstoned_uploads.contains(&raw_rec.upload_id) {
                        return false;
                    }
                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        return false;
                    };
                    if has_tombstones && self.tombstoned_uploads.contains(&hand.upload_id) {
                        return false;
                    }
                    lo.is_none_or(|v| hand.timestamp_utc >= v)
                        && hi.is_none_or(|v| hand.timestamp_utc <= v)
                },
            )?;
            total = total.saturating_add(recs.len() as u64);
        }
        Ok(total)
    }

    /// Count unique live hands for `player_id` matching AT LEAST ONE inclusive `[min_ts, max_ts]` window
    /// (deduplicates overlapping windows so merged alias windows never double-count).
    pub fn count_player_hands_in_time_windows(
        &self,
        player_id: u64,
        windows: &[(Option<i64>, Option<i64>)],
    ) -> Result<u64> {
        let valid_windows: Vec<(Option<i64>, Option<i64>)> = windows
            .iter()
            .copied()
            .filter(|&(lo, hi)| lo.zip(hi).is_none_or(|(a, b)| a <= b))
            .collect();
        if valid_windows.is_empty() {
            return Ok(0);
        }
        if valid_windows.len() == 1 {
            return self.count_player_hands_in_time_window(
                player_id,
                valid_windows[0].0,
                valid_windows[0].1,
            );
        }
        if valid_windows.iter().any(|&(lo, hi)| lo.is_none() && hi.is_none()) {
            return self.try_player_hand_count(player_id);
        }
        let overall_lo = if valid_windows.iter().any(|&(lo, _)| lo.is_none()) {
            None
        } else {
            valid_windows.iter().filter_map(|&(lo, _)| lo).min()
        };
        let overall_hi = if valid_windows.iter().any(|&(_, hi)| hi.is_none()) {
            None
        } else {
            valid_windows.iter().filter_map(|&(_, hi)| hi).max()
        };
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let lookup = self.player_rooms_lookup()?;
        let mut total = 0u64;
        for seg in &self.segments {
            let hdr = seg.header();
            if has_tombstones
                && hdr.upload_id != 0
                && self.tombstoned_uploads.contains(&hdr.upload_id)
            {
                continue;
            }
            if !valid_windows.iter().any(|&(lo, hi)| {
                lo.is_none_or(|v| hdr.max_timestamp_utc >= v)
                    && hi.is_none_or(|v| hdr.min_timestamp_utc <= v)
            }) {
                continue;
            }
            let Some(entry) = seg.checked_player_csr_entry_fast(player_id)? else {
                continue;
            };
            if entry.count == 0 {
                continue;
            }
            let fully_in_some_window = valid_windows.iter().any(|&(lo, hi)| {
                lo.is_none_or(|v| hdr.min_timestamp_utc >= v)
                    && hi.is_none_or(|v| hdr.max_timestamp_utc <= v)
            });
            if fully_in_some_window && (!has_tombstones || hdr.upload_id != 0) {
                self.check_member_rooms_in_segment(seg, lookup, &[player_id], false)?;
                total += entry.count as u64;
                continue;
            }
            let hands = seg.hands();
            let recs = self.read_multi_player_hands_checked(
                seg,
                &[(player_id, overall_lo, overall_hi)],
                0,
                false,
                None,
                |raw_rec, _, _| {
                    if has_tombstones && self.tombstoned_uploads.contains(&raw_rec.upload_id) {
                        return false;
                    }
                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        return false;
                    };
                    if has_tombstones && self.tombstoned_uploads.contains(&hand.upload_id) {
                        return false;
                    }
                    valid_windows.iter().any(|&(lo, hi)| {
                        lo.is_none_or(|v| hand.timestamp_utc >= v)
                            && hi.is_none_or(|v| hand.timestamp_utc <= v)
                    })
                },
            )?;
            total = total.saturating_add(recs.len() as u64);
        }
        Ok(total)
    }

    /// Zero-allocation header timestamp lookup by `hand_uid`, returning `None` if absent or tombstoned.
    pub fn hand_timestamp_utc_by_uid(&self, hand_uid: u64) -> Option<i64> {
        let loc = self.find_hand_location_by_uid(hand_uid)?;
        let seg = self.segment_by_id(loc.segment_id)?;
        let base_hand = seg.hand(loc.local_idx)?;
        if self.tombstoned_uploads.contains(&base_hand.upload_id) {
            return None;
        }
        Some(base_hand.timestamp_utc)
    }

    /// Zero-allocation liveness check by `hand_uid`, returning `false` if absent or tombstoned.
    pub fn hand_uid_is_live(&self, hand_uid: u64) -> bool {
        self.hand_timestamp_utc_by_uid(hand_uid).is_some()
    }

    /// Zero-allocation header `dedup_key` lookup by `hand_uid`, returning `None` if absent or tombstoned.
    pub fn hand_dedup_key_by_uid(&self, hand_uid: u64) -> Option<u64> {
        let loc = self.find_hand_location_by_uid(hand_uid)?;
        let seg = self.segment_by_id(loc.segment_id)?;
        let base_hand = seg.hand(loc.local_idx)?;
        if self.tombstoned_uploads.contains(&base_hand.upload_id) {
            return None;
        }
        Some(base_hand.dedup_key)
    }

    /// Fast summary-only hand lookup (`HandRec` + `Vec<PlayerHandRec>` with card overlays),
    /// skipping decompression of `events.zst` and `raw_blocks.zst`. Ideal for mistake/hand cards.
    pub fn get_hand_summary_by_uid(&self, hand_uid: u64) -> Result<Option<(HandRec, Vec<PlayerHandRec>)>> {
        let Some(loc) = self.find_hand_location_by_uid(hand_uid) else {
            return Ok(None);
        };
        let Some(seg) = self.segment_by_id(loc.segment_id) else {
            return Ok(None);
        };
        self.validate_segment_csr_rooms_core(seg)?;
        let Some(&base_hand) = seg.hand(loc.local_idx) else {
            return Ok(None);
        };
        if self.tombstoned_uploads.contains(&base_hand.upload_id) {
            return Ok(None);
        }
        let mut hand = base_hand;
        let mut players = seg.try_hand_players(loc.local_idx)?;
        let mut exposed_cnt = 0usize;
        for p in &mut players {
            self.validate_player_room(p.player_id, base_hand.room_id, "get_hand_by_uid")?;
            self.dedup
                .apply_hand_and_player_overlays(&mut hand, p, &self.tombstoned_uploads);
            if p.hole_len > 0 {
                exposed_cnt += 1;
            }
        }
        if exposed_cnt >= 2 {
            hand.flags |= hand_flags::HAS_EXPOSED_CARDS;
        }
        Ok(Some((hand, players)))
    }

    /// Retrieve a full hand (`HandRec`, `Vec<EventV2Rec>`, `Vec<PlayerHandRec>`, verbatim `raw_text`)
    /// by `hand_uid`, with merged `card_overlay.log` hole cards. Returns `Ok(None)` if absent or tombstoned.
    /// When the hand's segment was ingested with `store_raw_text = false`, `raw_text` is empty `""`.
    pub fn get_hand_by_uid(&self, hand_uid: u64) -> Result<Option<StoredHand>> {
        let Some(loc) = self.find_hand_location_by_uid(hand_uid) else {
            return Ok(None);
        };
        let Some(seg) = self.segment_by_id(loc.segment_id) else {
            return Ok(None);
        };
        self.validate_segment_csr_rooms_core(seg)?;
        let Some(&base_hand) = seg.hand(loc.local_idx) else {
            return Ok(None);
        };
        if self.tombstoned_uploads.contains(&base_hand.upload_id) {
            return Ok(None);
        }

        let mut hand = base_hand;
        let events = seg.read_hand_events(&hand)?;
        let mut players = seg.try_hand_players(loc.local_idx)?;
        let mut exposed_cnt = 0usize;
        for p in &mut players {
            self.validate_player_room(p.player_id, base_hand.room_id, "get_hand_by_uid")?;
            self.dedup
                .apply_hand_and_player_overlays(&mut hand, p, &self.tombstoned_uploads);
            if p.hole_len > 0 {
                exposed_cnt += 1;
            }
        }
        if exposed_cnt >= 2 {
            hand.flags |= hand_flags::HAS_EXPOSED_CARDS;
        }
        let raw_text = seg.read_raw_hand(loc.local_idx)?;
        let room_hand_id_num = seg.room_hand_id_u64(loc.local_idx);

        Ok(Some(StoredHand {
            hand,
            events,
            players,
            raw_text,
            segment_id: loc.segment_id,
            local_idx: loc.local_idx,
            room_hand_id_num,
        }))
    }

    /// Batch retrieval of `StoredHand` records (`HandRec`, `Vec<EventV2Rec>`, `Vec<PlayerHandRec>`)
    /// sorted by `(segment_id, local_idx)` so adjacent hands reuse decompressed zstd blocks,
    /// while skipping `raw_blocks.zst` decompression (`raw_text` is empty).
    pub fn get_hand_records_batch_no_raw(
        &self,
        hand_uids: &[u64],
    ) -> Result<Vec<Option<StoredHand>>> {
        let mut out: Vec<Option<StoredHand>> = vec![None; hand_uids.len()];
        if hand_uids.is_empty() {
            return Ok(out);
        }
        let mut locs: Vec<(u32, u32, usize)> = Vec::with_capacity(hand_uids.len());
        for (pos, &uid) in hand_uids.iter().enumerate() {
            if let Some(loc) = self.find_hand_location_by_uid(uid) {
                locs.push((loc.segment_id, loc.local_idx, pos));
            }
        }
        locs.sort_unstable();

        let mut cur_seg_id: u32 = u32::MAX;
        let mut cur_seg: Option<&SegmentReader> = None;
        let mut player_blk_cache: HashMap<(u32, usize), Vec<PlayerHandRec>> = HashMap::new();
        let mut last_key: Option<(u32, u32)> = None;
        let mut last_stored: Option<StoredHand> = None;

        for (seg_id, local_idx, pos) in locs {
            if last_key == Some((seg_id, local_idx)) {
                out[pos] = last_stored.clone();
                continue;
            }
            if seg_id != cur_seg_id {
                cur_seg_id = seg_id;
                player_blk_cache.clear();
                cur_seg = self.segment_by_id(seg_id);
                if let Some(seg) = cur_seg {
                    self.validate_segment_csr_rooms_core(seg)?;
                }
            }
            let Some(seg) = cur_seg else {
                last_key = Some((seg_id, local_idx));
                last_stored = None;
                continue;
            };
            let Some(&base_hand) = seg.hand(local_idx) else {
                last_key = Some((seg_id, local_idx));
                last_stored = None;
                continue;
            };
            if self.tombstoned_uploads.contains(&base_hand.upload_id) {
                last_key = Some((seg_id, local_idx));
                last_stored = None;
                continue;
            }

            let mut hand = base_hand;
            let events = seg.read_hand_events(&hand)?;
            let mut players =
                seg.try_hand_players_ephemeral_cached(local_idx, &mut player_blk_cache)?;
            let mut exposed_cnt = 0usize;
            for p in &mut players {
                self.validate_player_room(
                    p.player_id,
                    base_hand.room_id,
                    "get_hand_records_batch_no_raw",
                )?;
                self.dedup
                    .apply_hand_and_player_overlays(&mut hand, p, &self.tombstoned_uploads);
                if p.hole_len > 0 {
                    exposed_cnt += 1;
                }
            }
            if exposed_cnt >= 2 {
                hand.flags |= hand_flags::HAS_EXPOSED_CARDS;
            }
            let stored = StoredHand {
                hand,
                events,
                players,
                raw_text: String::new(),
                segment_id: seg_id,
                local_idx,
                room_hand_id_num: seg.room_hand_id_u64(local_idx),
            };
            last_key = Some((seg_id, local_idx));
            last_stored = Some(stored.clone());
            out[pos] = Some(stored);
        }
        Ok(out)
    }

    /// Extract full `StoredHand` records by `hand_uid` from a closed `.pddb` directory WITHOUT
    /// opening the full database (zero `dedup.idx` load, zero scanning unrelated segments).
    /// Reads `manifest.json`, binary-searches segment UID bounds via 2-seek `hands.bin` probes,
    /// opens only matching segments sequentially (dropping each immediately), and merges any
    /// matching live `card_overlay.log` entries.
    pub fn extract_hands_from_inactive_db(
        root: impl AsRef<Path>,
        hand_uids: &[u64],
    ) -> Result<HashMap<u64, StoredHand>> {
        let mut out = HashMap::new();
        if hand_uids.is_empty() {
            return Ok(out);
        }
        let root = root.as_ref();
        let manifest_path = root.join("manifest.json");
        if !manifest_path.is_file() {
            return Ok(out);
        }
        let manifest: DbManifest = serde_json::from_str(&fs::read_to_string(&manifest_path)?)?;
        ensure_manifest_compaction_clean(&manifest_path, &manifest)?;
        validate_active_segment_ids(&manifest.active_segments, &manifest_path)?;
        if manifest.active_segments.is_empty() && manifest.pending_upload_commit.is_none() {
            return Ok(out);
        }

        let mut target_uids = hand_uids.to_vec();
        target_uids.sort_unstable();
        target_uids.dedup();
        let target_set: HashSet<u64> = target_uids.iter().copied().collect();

        let (tombstoned_uploads, sqlite_ev_for_gen): (HashSet<u32>, Option<(u64, u64)>) = {
            use rusqlite::OptionalExtension as _;
            let meta_path = root.join("meta.sqlite");
            if !meta_path.is_file() {
                return Err(StorageError::Corrupt {
                    path: meta_path,
                    detail:
                        "missing meta.sqlite; cannot verify rolled-back uploads or EV overlay metadata"
                            .into(),
                });
            }
            let mut set = HashSet::new();
            let mut ev_pair: Option<(u64, u64)> = None;
            let mut applied_upload_seq: u64 = 0;
            {
                let conn = rusqlite::Connection::open_with_flags(
                    &meta_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                let _ = conn.busy_timeout(std::time::Duration::from_millis(2_000));
                {
                    let mut stmt = conn.prepare("SELECT upload_id FROM uploads WHERE tombstoned != 0")?;
                    let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
                    for row in rows {
                        let uid = row?;
                        if uid >= 0 {
                            set.insert(uid as u32);
                        }
                    }
                }
                let has_db_settings = conn
                    .query_row(
                        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='db_settings'",
                        [],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
                    .is_some();
                if has_db_settings {
                    if let Some(raw) = conn
                        .query_row(
                            "SELECT value FROM db_settings WHERE key = ?1",
                            rusqlite::params![meta::SETTING_UPLOAD_COMMIT_SEQ],
                            |r| r.get::<_, String>(0),
                        )
                        .optional()?
                    {
                        applied_upload_seq =
                            meta::MetaStore::parse_upload_commit_seq_setting(&raw, &meta_path)?;
                    }
                    if let Some(raw) = conn
                        .query_row(
                            "SELECT value FROM db_settings WHERE key = ?1",
                            rusqlite::params![meta::SETTING_EV_OVERLAY_COMMITTED],
                            |r| r.get::<_, String>(0),
                        )
                        .optional()?
                    {
                        ev_pair = Some(meta::MetaStore::parse_ev_overlay_committed_setting(
                            &raw, &meta_path,
                        )?);
                    }
                }
            }
            ensure_pending_upload_reconciled(&manifest_path, &manifest, applied_upload_seq)?;
            (set, ev_pair)
        };
        if manifest.active_segments.is_empty() {
            return Ok(out);
        }

        let overlays_by_uid: HashMap<u64, Vec<CardOverlayRec>> = {
            let mut map: HashMap<u64, Vec<CardOverlayRec>> = HashMap::new();
            let ov_path = root.join("card_overlay.log");
            let recs = dedup::read_overlays_for_uids_bounded(
                &ov_path,
                &target_set,
                manifest.overlay_committed_count,
            )?;
            for rec in recs {
                if !tombstoned_uploads.contains(&rec.upload_id) {
                    map.entry(rec.hand_uid).or_default().push(rec);
                }
            }
            map
        };

        let eff_ev_committed = effective_ev_overlay_committed_count(&manifest, sqlite_ev_for_gen);
        let ev_overlays_by_uid: HashMap<u64, Vec<EvOverlayRec>> = {
            let mut map: HashMap<u64, Vec<EvOverlayRec>> = HashMap::new();
            let ev_ov_path = root.join("ev_overlay.log");
            let recs = dedup::read_ev_overlays_for_uids_bounded(
                &ev_ov_path,
                &target_set,
                eff_ev_committed,
            )?;
            for rec in recs {
                if !tombstoned_uploads.contains(&rec.upload_id) {
                    map.entry(rec.hand_uid).or_default().push(rec);
                }
            }
            map
        };

        fn read_segment_uid_bounds(seg_dir: &Path) -> Option<(u64, u64)> {
            let hands_path = seg_dir.join("hands.bin");
            let mut f = File::open(&hands_path).ok()?;
            let len = f.metadata().ok()?.len() as usize;
            let rec_size = std::mem::size_of::<HandRec>();
            if len < rec_size || rec_size == 0 {
                return None;
            }
            let last_offset = ((len / rec_size).checked_sub(1)? * rec_size) as u64;
            let mut buf = vec![0u8; rec_size];
            f.read_exact(&mut buf).ok()?;
            let first: HandRec = bytemuck::pod_read_unaligned(&buf);
            if last_offset == 0 {
                return Some((first.hand_uid, first.hand_uid));
            }
            f.seek(SeekFrom::Start(last_offset)).ok()?;
            f.read_exact(&mut buf).ok()?;
            let last: HandRec = bytemuck::pod_read_unaligned(&buf);
            Some((first.hand_uid, last.hand_uid))
        }

        let segments_dir = root.join("segments");
        let seg_ids = &manifest.active_segments;
        let seg_count = seg_ids.len();
        let mut bounds_cache: HashMap<usize, Option<(u64, u64)>> = HashMap::new();
        let mut probe_bounds = |idx: usize| -> Option<(u64, u64)> {
            if let Some(&cached) = bounds_cache.get(&idx) {
                return cached;
            }
            let seg_dir = segments_dir.join(segment_dir_name(seg_ids[idx]));
            let res = read_segment_uid_bounds(&seg_dir);
            bounds_cache.insert(idx, res);
            res
        };

        let mut seg_to_uids: BTreeMap<u32, Vec<u64>> = BTreeMap::new();
        let mut fallback_uids: Vec<u64> = Vec::new();
        for &uid in &target_uids {
            let mut lo = 0usize;
            let mut hi = seg_count;
            let mut hit_seg: Option<u32> = None;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let Some((min_u, max_u)) = probe_bounds(mid) else {
                    break;
                };
                if uid < min_u {
                    hi = mid;
                } else if uid > max_u {
                    lo = mid + 1;
                } else {
                    hit_seg = Some(seg_ids[mid]);
                    break;
                }
            }
            if let Some(sid) = hit_seg {
                seg_to_uids.entry(sid).or_default().push(uid);
            } else {
                fallback_uids.push(uid);
            }
        }

        if !fallback_uids.is_empty() {
            // This subsequence of target_uids is sorted. Probe only IDs within each range,
            // even when missing files or out-of-order segments force a fallback scan.
            for idx in 0..seg_count {
                if let Some((min_u, max_u)) = probe_bounds(idx) {
                    let start = fallback_uids.partition_point(|&uid| uid < min_u);
                    let end = fallback_uids.partition_point(|&uid| uid <= max_u);
                    if start < end {
                        seg_to_uids.entry(seg_ids[idx]).or_default()
                            .extend_from_slice(&fallback_uids[start..end]);
                    }
                }
            }
        }

        let mut dict_lookup_cache: Option<PlayerRoomsLookup> = None;
        for (seg_id, mut uids) in seg_to_uids {
            uids.sort_unstable();
            uids.dedup();
            let seg_dir = segments_dir.join(segment_dir_name(seg_id));
            let seg = SegmentReader::open(&seg_dir)?;
            let man_binding = manifest.segment_bindings.get(&seg_id);
            validate_segment_reader_against_manifest(seg_id, &seg, man_binding)?;
            seg.ensure_csr_valid()?;
            validate_segment_csr_against_manifest(seg_id, &seg, man_binding)?;
            validate_segment_hands_binding(seg_id, &seg, man_binding)?;
            let has_payload_binding = seg.has_payload_binding()
                || man_binding.is_some_and(|mb| !mb.player_hands_logical_hash.is_empty());
            if has_payload_binding && !seg.has_full_zst_integrity()? {
                seg.ensure_all_player_hands_valid_streaming()?;
            }
            seg.ensure_events_binding_valid()?;
            seg.ensure_raw_binding_valid()?;
            let needs_dict_check = seg
                .segment_binding()
                .is_some_and(|b| (b.flags & segment::SEGMENT_BINDING_FLAG_HAS_DICT) != 0)
                || man_binding.is_some_and(|b| !b.dict_hash.is_empty());
            if needs_dict_check {
                if dict_lookup_cache.is_none() {
                    let meta_path = root.join("meta.sqlite");
                    if !meta_path.is_file() {
                        return Err(StorageError::Corrupt {
                            path: root.to_path_buf(),
                            detail: "missing meta.sqlite for dictionary-bound segment".into(),
                        });
                    }
                    let m = MetaStore::open_or_create(&meta_path, true)?;
                    let rows = m.list_player_rooms_and_name_hashes()?;
                    dict_lookup_cache = Some(PlayerRoomsLookup::from_rows_with_names(&rows));
                }
                if let Some(ref lookup) = dict_lookup_cache {
                    check_segment_dict_against_lookup(&seg, man_binding, lookup, root)?;
                }
            }
            let hands = seg.hands();
            for uid in uids {
                if out.contains_key(&uid) {
                    continue;
                }
                let Ok(local_idx) = hands.binary_search_by_key(&uid, |h| h.hand_uid) else {
                    continue;
                };
                let local_u32 = local_idx as u32;
                let Some(&base_hand) = seg.hand(local_u32) else {
                    continue;
                };
                if tombstoned_uploads.contains(&base_hand.upload_id) {
                    continue;
                }
                let mut hand = base_hand;
                let events = seg.read_hand_events(&hand)?;
                let mut players = seg.try_hand_players(local_u32)?;
                if let Some(ovs) = overlays_by_uid.get(&uid) {
                    for p in &mut players {
                        let mut best: Option<&CardOverlayRec> = None;
                        let mut best_len = p.hole_len;
                        for ov in ovs {
                            if ov.seat_no == p.seat_no && ov.hole_len > best_len {
                                best_len = ov.hole_len;
                                best = Some(ov);
                            }
                        }
                        if let Some(ov) = best {
                            p.hole_len = ov.hole_len;
                            p.hole_cards = ov.hole_cards;
                            p.preflop_flags |= pf_flags::HAS_HOLE_CARDS;
                        }
                    }
                }
                if let Some(ev_ovs) = ev_overlays_by_uid.get(&uid) {
                    let mut best_for_hand: Option<&EvOverlayRec> = None;
                    for p in &mut players {
                        let mut best: Option<&EvOverlayRec> = None;
                        for ev in ev_ovs {
                            if ev.seat_no == p.seat_no
                                && best.is_none_or(|b| dedup::ev_rec_order_key(ev) >= dedup::ev_rec_order_key(b))
                            {
                                best = Some(ev);
                            }
                        }
                        if let Some(ev) = best {
                            p.ev_net_units = ev.ev_net_units;
                            p.flop_hand_class = ev.flop_hand_class;
                            p.turn_hand_class = ev.turn_hand_class;
                            p.river_hand_class = ev.river_hand_class;
                            if best_for_hand.is_none_or(|b| {
                                dedup::ev_rec_order_key(ev) >= dedup::ev_rec_order_key(b)
                            }) {
                                best_for_hand = Some(ev);
                            }
                        }
                    }
                    if let Some(ev) = best_for_hand {
                        dedup::apply_ev_rec_flags_to_u32(ev, &mut hand.flags);
                    }
                }
                let exposed_cnt = players.iter().filter(|p| p.hole_len > 0).count();
                if exposed_cnt >= 2 {
                    hand.flags |= hand_flags::HAS_EXPOSED_CARDS;
                }
                let raw_text = seg.read_raw_hand(local_u32)?;
                let room_hand_id_num = seg.room_hand_id_u64(local_u32);
                out.insert(
                    uid,
                    StoredHand {
                        hand,
                        events,
                        players,
                        raw_text,
                        segment_id: seg_id,
                        local_idx: local_u32,
                        room_hand_id_num,
                    },
                );
            }
        }

        Ok(out)
    }

    /// Fast CSR-indexed batch lookup `dedup_key -> live hand_uid` scoped to `player_ids`.
    /// Uses O(1) Bloom pruning + O(log P) `player_csr.idx` lookup (instant even on 270M-hand DBs),
    /// skipping tombstoned uploads.
    pub fn lookup_hand_uids_by_dedup_keys_for_players(
        &self,
        player_ids: &[u64],
        keys: &HashSet<u64>,
    ) -> HashMap<u64, u64> {
        let mut out = HashMap::with_capacity(keys.len().min(4096));
        if keys.is_empty() || player_ids.is_empty() {
            return out;
        }
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        for seg in self.segments.iter().rev() {
            let hdr = seg.header();
            if has_tombstones
                && hdr.upload_id != 0
                && self.tombstoned_uploads.contains(&hdr.upload_id)
            {
                continue;
            }
            let hands = seg.hands();
            for &pid in player_ids {
                if seg.player_csr_entry(pid).is_none() {
                    continue;
                }
                seg.for_each_player_hand_rec(pid, |rec| {
                    if has_tombstones && self.tombstoned_uploads.contains(&rec.upload_id) {
                        return;
                    }
                    if let Some(h) = hands.get(rec.hand_local_idx as usize) {
                        if keys.contains(&h.dedup_key) && !out.contains_key(&h.dedup_key) {
                            out.insert(h.dedup_key, h.hand_uid);
                        }
                    }
                });
                if out.len() >= keys.len() {
                    return out;
                }
            }
        }
        out
    }

    /// Batch lookup `dedup_key -> live hand_uid` in O(K) when `dedup.idx` is loaded (verifying liveness
    /// against `tombstoned_uploads`), or in a single linear mmap scan over `hands.bin` on databases
    /// with `<= 2_000_000` live hands (returns `Err(StorageError::Busy)` when full scans are unavailable
    /// on large DBs; use [`Database::lookup_hand_uids_by_dedup_keys_for_players`] when a subject is known).
    pub fn lookup_hand_uids_by_dedup_keys(
        &self,
        keys: &HashSet<u64>,
    ) -> Result<HashMap<u64, u64>> {
        self.lookup_hand_uids_by_dedup_keys_with_scan_limit(keys, 2_000_000)
    }

    pub(crate) fn lookup_hand_uids_by_dedup_keys_with_scan_limit(
        &self,
        keys: &HashSet<u64>,
        max_linear_scan_hands: u64,
    ) -> Result<HashMap<u64, u64>> {
        let mut out = HashMap::with_capacity(keys.len().min(4096));
        if keys.is_empty() {
            return Ok(out);
        }
        if self.dedup.is_dedup_loaded() && !self.manifest.compaction_dedup_pending {
            for &k in keys {
                if let Some(loc) = self.dedup.get_by_dedup_key(k) {
                    if let Some(seg) = self.segment_by_id(loc.segment_id) {
                        if let Some(h) = seg.hand(loc.local_idx) {
                            if !self.tombstoned_uploads.contains(&h.upload_id) {
                                out.insert(k, loc.hand_uid);
                            }
                        }
                    }
                }
            }
            return Ok(out);
        }
        if self.fast_live_hand_count() > max_linear_scan_hands {
            return Err(StorageError::Busy(if self.manifest.compaction_dedup_pending {
                "batch dedup lookup unavailable on large database while compaction dedup recovery is pending; finish recovery or reopen database"
                    .into()
            } else {
                "batch dedup lookup unavailable on large database without loaded dedup index; use player-scoped lookup"
                    .into()
            }));
        }
        for seg in self.segments.iter().rev() {
            let hdr = seg.header();
            if hdr.upload_id != 0 && self.tombstoned_uploads.contains(&hdr.upload_id) {
                continue;
            }
            for h in seg.hands().iter().rev() {
                if keys.contains(&h.dedup_key)
                    && !out.contains_key(&h.dedup_key)
                    && !self.tombstoned_uploads.contains(&h.upload_id)
                {
                    out.insert(h.dedup_key, h.hand_uid);
                    if out.len() >= keys.len() {
                        return Ok(out);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Retrieve a full live hand by its canonical `dedup_key` (e.g. from `compute_hand_dedup_key`).
    pub fn get_hand_by_dedup_key(&self, dedup_key: u64) -> Result<Option<StoredHand>> {
        if self.dedup.is_dedup_loaded() && !self.manifest.compaction_dedup_pending {
            let Some(loc) = self.dedup.get_by_dedup_key(dedup_key) else {
                return Ok(None);
            };
            return self.get_hand_by_uid(loc.hand_uid);
        }
        // Read-only / lazy-dedup fallback: scan mmap `hands.bin` directly without loading 500 MB `dedup.idx`.
        for seg in self.segments.iter().rev() {
            let hdr = seg.header();
            if hdr.upload_id != 0 && self.tombstoned_uploads.contains(&hdr.upload_id) {
                continue;
            }
            for h in seg.hands().iter().rev() {
                if h.dedup_key == dedup_key && !self.tombstoned_uploads.contains(&h.upload_id) {
                    return self.get_hand_by_uid(h.hand_uid);
                }
            }
        }
        Ok(None)
    }

    /// Returns `true` if `hand_uid` exists, is live, and its segment stores verbatim raw text.
    pub fn hand_has_raw_text(&self, hand_uid: u64) -> bool {
        let Some(loc) = self.find_hand_location_by_uid(hand_uid) else {
            return false;
        };
        let Some(seg) = self.segment_by_id(loc.segment_id) else {
            return false;
        };
        let Some(hand) = seg.hand(loc.local_idx) else {
            return false;
        };
        !self.tombstoned_uploads.contains(&hand.upload_id) && seg.has_raw_text()
    }

    /// Direct O(1) raw-text lookup when caller already holds `(segment_id, local_idx)`.
    /// Returns `Ok(String::new())` if that segment was written with `store_raw_text = false`.
    pub fn raw_text_by_location(&self, segment_id: u32, local_idx: u32) -> Result<String> {
        let seg = self
            .segment_by_id(segment_id)
            .ok_or(StorageError::MissingSegment(segment_id))?;
        seg.read_raw_hand(local_idx)
    }

    /// Fast raw-text-only retrieval by `hand_uid` (uses segment's 4-slot zstd block cache).
    /// Returns `Ok(None)` if hand is missing, tombstoned, or its segment did not store raw text.
    pub fn get_raw_hand_by_uid(&self, hand_uid: u64) -> Result<Option<String>> {
        let Some(loc) = self.find_hand_location_by_uid(hand_uid) else {
            return Ok(None);
        };
        let Some(seg) = self.segment_by_id(loc.segment_id) else {
            return Ok(None);
        };
        self.validate_segment_csr_rooms_core(seg)?;
        let Some(hand) = seg.hand(loc.local_idx) else {
            return Ok(None);
        };
        if self.tombstoned_uploads.contains(&hand.upload_id) {
            return Ok(None);
        }
        seg.read_raw_hand_opt(loc.local_idx)
    }

    /// Uncached raw-text retrieval by `hand_uid` (bypasses block cache for cold latency checks).
    /// Returns `Ok(None)` if hand is missing, tombstoned, or its segment did not store raw text.
    pub fn get_raw_hand_by_uid_uncached(&self, hand_uid: u64) -> Result<Option<String>> {
        let Some(loc) = self.find_hand_location_by_uid(hand_uid) else {
            return Ok(None);
        };
        let Some(seg) = self.segment_by_id(loc.segment_id) else {
            return Ok(None);
        };
        self.validate_segment_csr_rooms_core(seg)?;
        let Some(hand) = seg.hand(loc.local_idx) else {
            return Ok(None);
        };
        if self.tombstoned_uploads.contains(&hand.upload_id) {
            return Ok(None);
        }
        if !seg.has_raw_text() {
            seg.ensure_raw_binding_valid()?;
            return Ok(None);
        }
        seg.read_raw_hand_uncached(loc.local_idx).map(Some)
    }

    /// Batch-fetch raw hand histories for export (`uids` in caller order), reading only
    /// `raw_index.bin` + block-sorted `raw_blocks.zst` without decoding `player_hands` or `events`.
    /// Each slot returns `None` (missing/tombstoned), `Some(None)` (stored without raw text),
    /// or `Some(Some(raw_text))`.
    pub fn read_raw_hands_batch_for_export(
        &self,
        uids: &[u64],
    ) -> Result<Vec<Option<Option<String>>>> {
        let mut out: Vec<Option<Option<String>>> = vec![None; uids.len()];
        if uids.is_empty() {
            return Ok(out);
        }
        let mut by_seg: HashMap<u32, Vec<(usize, u32)>> = HashMap::new();
        for (req_idx, &uid) in uids.iter().enumerate() {
            let Some(loc) = self.find_hand_location_by_uid(uid) else {
                continue;
            };
            let Some(seg) = self.segment_by_id(loc.segment_id) else {
                continue;
            };
            let Some(&hand) = seg.hand(loc.local_idx) else {
                continue;
            };
            if self.tombstoned_uploads.contains(&hand.upload_id) {
                continue;
            }
            by_seg
                .entry(loc.segment_id)
                .or_default()
                .push((req_idx, loc.local_idx));
        }
        let mut seg_ids: Vec<u32> = by_seg.keys().copied().collect();
        seg_ids.sort_unstable();
        for seg_id in seg_ids {
            let Some(seg) = self.segment_by_id(seg_id) else {
                continue;
            };
            let Some(reqs) = by_seg.get(&seg_id) else {
                continue;
            };
            seg.read_raw_hands_indexed_batch(reqs, &mut out)?;
        }
        Ok(out)
    }

    /// Instant rollback: marks `upload_id` as `tombstoned = 1` in `meta.sqlite`, updates
    /// in-memory filters immediately, and subtracts the rolled-back upload's exact contribution
    /// from `player_summary` (scanning only segments touching `upload_id`).
    /// Physical space is reclaimed on [`Database::compact_segments`].
    pub fn rollback_upload(&mut self, upload_id: u32) -> Result<bool> {
        self.require_writable()?;
        if !self.active_uploads.is_empty() {
            return Err(StorageError::Busy(
                "cannot rollback an upload while an import is in progress".into(),
            ));
        }
        // Flush all positive contributions before subtracting any committed hands.
        self.retry_pending_finishes()?;
        if self.meta.get_upload(upload_id)?.is_none_or(|u| u.tombstoned) {
            return Ok(false);
        }
        let missing_uids = self.meta.list_hand_bookmark_uids_missing_dedup()?;
        if !missing_uids.is_empty() {
            let mut pairs = Vec::with_capacity(missing_uids.len());
            for uid in missing_uids {
                if let Some(dk) = self.hand_dedup_key_by_uid(uid) {
                    if dk != 0 {
                        pairs.push((uid, dk));
                    }
                }
            }
            if !pairs.is_empty() {
                let _ = self.meta.backfill_hand_bookmarks_dedup(&pairs)?;
            }
        }
        // Read all affected blocks before changing liveness. A failed scan or SQL write must
        // leave both the previous totals and the upload available for a later retry.
        let mut neg_deltas = HashMap::new();
        let mut ev_overlay_deltas: HashMap<u64, (PlayerSummaryDelta, HashSet<u64>)> = HashMap::new();
        let mut ev_buf = Vec::new();
        let mut ph_buf = Vec::new();
        let mut is_target = Vec::new();
        let mut masks_vec = Vec::new();
        for seg in &self.segments {
            Self::scan_segment_summary_deltas(
                seg,
                -1,
                Some(upload_id),
                &self.tombstoned_uploads,
                Some(&self.dedup),
                None,
                &mut ev_buf,
                &mut ph_buf,
                &mut is_target,
                &mut masks_vec,
                &mut neg_deltas,
            )?;
        }
        let affected_overlay_uids = self.dedup.overlay_hand_uids_for_upload(upload_id);
        let mut replacement_ev_recs: Vec<EvOverlayRec> = Vec::new();
        if !affected_overlay_uids.is_empty() {
            let mut tombstoned_after = self.tombstoned_uploads.clone();
            tombstoned_after.insert(upload_id);
            let mut sorted_uids: Vec<u64> = affected_overlay_uids.iter().copied().collect();
            sorted_uids.sort_unstable();
            let rb_ext_map = if self.meta.has_any_hand_accounting_ext()? {
                self.meta.load_hand_accounting_ext(&sorted_uids)?
            } else {
                HashMap::new()
            };
            for hand_uid in sorted_uids {
                let Some(loc) = self.find_hand_location_by_uid(hand_uid) else {
                    continue;
                };
                let Some(seg) = self.segment_by_id(loc.segment_id) else {
                    continue;
                };
                let Some(&base_hand) = seg.hand(loc.local_idx) else {
                    continue;
                };
                if base_hand.upload_id == upload_id
                    || self.tombstoned_uploads.contains(&base_hand.upload_id)
                {
                    continue;
                }
                let base_players = seg.try_hand_players(loc.local_idx)?;

                // Pre-rollback EV view (before `upload_id` is tombstoned) for player_summary delta.
                let mut old_players = base_players.clone();
                for p in &mut old_players {
                    self.dedup.apply_ev_overlay(p, None, &self.tombstoned_uploads);
                }

                // What surviving `ev_overlay.log` records (excluding `upload_id`) would yield WITHOUT
                // appending a new record. We must override whenever this diverges from true post-rollback state.
                let mut surviving_ev_hand = base_hand;
                let mut surviving_ev_players = base_players.clone();
                for p in &mut surviving_ev_players {
                    self.dedup.apply_ev_overlay(
                        p,
                        Some(&mut surviving_ev_hand.flags),
                        &tombstoned_after,
                    );
                }

                let mut surviving_players = base_players.clone();
                let mut max_card_upload_id: u32 = 0;
                for p in &mut surviving_players {
                    if let Some(ov) = self.dedup.best_overlay(
                        hand_uid,
                        p.seat_no,
                        p.hole_len,
                        &tombstoned_after,
                    ) {
                        p.hole_len = ov.hole_len;
                        p.hole_cards = ov.hole_cards;
                        p.preflop_flags |= pf_flags::HAS_HOLE_CARDS;
                        max_card_upload_id = max_card_upload_id.max(ov.upload_id);
                    }
                }

                let bb_f = (base_hand.bb_units.max(1)) as f64;
                if max_card_upload_id == 0 {
                    let ev_mask = hand_flags::HAS_ALLIN_EQUITY
                        | hand_flags::ALLIN_EV_CONFLICTING_POT
                        | hand_flags::HAS_EXPOSED_CARDS;
                    let flags_diverge =
                        (surviving_ev_hand.flags & ev_mask) != (base_hand.flags & ev_mask);
                    let players_diverge = base_players.iter().any(|bp| {
                        surviving_ev_players
                            .iter()
                            .find(|sp| sp.seat_no == bp.seat_no)
                            .is_some_and(|sp| {
                                sp.ev_net_units != bp.ev_net_units
                                    || sp.flop_hand_class != bp.flop_hand_class
                                    || sp.turn_hand_class != bp.turn_hand_class
                                    || sp.river_hand_class != bp.river_hand_class
                            })
                    });
                    let any_old_ev_diff = base_players.iter().any(|bp| {
                        old_players
                            .iter()
                            .find(|o| o.seat_no == bp.seat_no)
                            .is_some_and(|o| bp.ev_net_units != o.ev_net_units)
                    });
                    if flags_diverge || players_diverge || any_old_ev_diff {
                        for base_rec in &base_players {
                            let old_ev = old_players
                                .iter()
                                .find(|o| o.seat_no == base_rec.seat_no)
                                .map_or(base_rec.ev_net_units, |o| o.ev_net_units);
                            let diff_units = (base_rec.ev_net_units as i128) - (old_ev as i128);
                            let ent = ev_overlay_deltas
                                .entry(base_rec.player_id)
                                .or_insert_with(|| (PlayerSummaryDelta::default(), HashSet::new()));
                            if diff_units != 0 {
                                ent.0.ev_bb_sum += (diff_units as f64) / bb_f;
                            }
                            ent.1.insert(hand_uid);
                        }
                    }
                    if flags_diverge || players_diverge {
                        let base_flags_byte = ev_overlay_flags_from_u32(base_hand.flags);
                        for bp in &base_players {
                            replacement_ev_recs.push(EvOverlayRec {
                                hand_uid,
                                ev_net_units: bp.ev_net_units,
                                upload_id: base_hand.upload_id,
                                seat_no: bp.seat_no,
                                flags: base_flags_byte,
                                flop_hand_class: bp.flop_hand_class,
                                turn_hand_class: bp.turn_hand_class,
                                river_hand_class: bp.river_hand_class,
                                _pad: [0; 3],
                                ev_seq: 0,
                            });
                        }
                    }
                    continue;
                }

                let events = seg.read_hand_events(&base_hand)?;
                let raw_text = seg.read_raw_hand_opt(loc.local_idx)?.unwrap_or_default();
                let mut upd_hand = base_hand;
                let exposed_cnt = surviving_players.iter().filter(|p| p.hole_len > 0).count();
                if exposed_cnt >= 2 {
                    upd_hand.flags |= hand_flags::HAS_EXPOSED_CARDS;
                }
                let ext = match seg.accounting_ext_for(hand_uid)? {
                    Some(e) => Some(e),
                    None => rb_ext_map.get(&hand_uid).cloned(),
                };
                let (mut ch, accounting_ambiguous) = Self::rebuild_canonical_hand_from_stored(
                    upd_hand,
                    events,
                    surviving_players,
                    raw_text,
                    ext,
                );
                pd_equity::enrich_hand(&mut ch);
                if accounting_ambiguous {
                    ch.hand_rec.flags = (ch.hand_rec.flags & !hand_flags::HAS_ALLIN_EQUITY)
                        | hand_flags::ALLIN_EV_CONFLICTING_POT;
                    for cp in &mut ch.players {
                        cp.rec.ev_net_units = cp.rec.net_units;
                    }
                } else {
                    let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
                }

                let ev_mask = hand_flags::HAS_ALLIN_EQUITY
                    | hand_flags::ALLIN_EV_CONFLICTING_POT
                    | hand_flags::HAS_EXPOSED_CARDS
                    | hand_flags::ALLIN_EV_TOO_MANY_PLAYERS;
                let flags_changed =
                    (ch.hand_rec.flags & ev_mask) != (surviving_ev_hand.flags & ev_mask);
                let any_player_changed = ch.players.iter().any(|cp| {
                    surviving_ev_players
                        .iter()
                        .find(|sp| sp.seat_no == cp.rec.seat_no)
                        .is_some_and(|sp| {
                            cp.rec.ev_net_units != sp.ev_net_units
                                || cp.rec.flop_hand_class != sp.flop_hand_class
                                || cp.rec.turn_hand_class != sp.turn_hand_class
                                || cp.rec.river_hand_class != sp.river_hand_class
                        })
                });
                let new_flags_byte = ev_overlay_flags_from_u32(ch.hand_rec.flags);

                let track_surviving = flags_changed
                    || any_player_changed
                    || ch.players.iter().any(|cp| {
                        old_players
                            .iter()
                            .find(|o| o.seat_no == cp.rec.seat_no)
                            .is_some_and(|o| cp.rec.ev_net_units != o.ev_net_units)
                    });
                for cp in &ch.players {
                    let old_rec = old_players.iter().find(|o| o.seat_no == cp.rec.seat_no);
                    if track_surviving {
                        if let Some(op) = old_rec {
                            let diff_units = (cp.rec.ev_net_units as i128) - (op.ev_net_units as i128);
                            let ent = ev_overlay_deltas
                                .entry(op.player_id)
                                .or_insert_with(|| (PlayerSummaryDelta::default(), HashSet::new()));
                            if diff_units != 0 {
                                ent.0.ev_bb_sum += (diff_units as f64) / bb_f;
                            }
                            ent.1.insert(hand_uid);
                        }
                    }
                    if flags_changed || any_player_changed {
                        replacement_ev_recs.push(EvOverlayRec {
                            hand_uid,
                            ev_net_units: cp.rec.ev_net_units,
                            upload_id: max_card_upload_id,
                            seat_no: cp.rec.seat_no,
                            flags: new_flags_byte,
                            flop_hand_class: cp.rec.flop_hand_class,
                            turn_hand_class: cp.rec.turn_hand_class,
                            river_hand_class: cp.rec.river_hand_class,
                            _pad: [0; 3],
                            ev_seq: 0,
                        });
                    }
                }
            }
        }
        // UNKNOWN is conservative even if the ensuing transaction fails.
        self.dedup.invalidate_masks_for_overlay_upload(upload_id)?;
        let deltas: Vec<_> = neg_deltas.into_iter().collect();
        let mut surviving_ev_checks: Vec<(u64, PlayerSummaryDelta, u64)> =
            Vec::with_capacity(ev_overlay_deltas.len());
        for (pid, (d, huids)) in ev_overlay_deltas {
            let rolled_back_hands = deltas
                .iter()
                .find(|&&(dpid, _)| dpid == pid)
                .map_or(0, |(_, delta)| (-delta.hands).max(0) as u64);
            let surviving_expected = self
                .try_player_hand_count(pid)?
                .saturating_sub(rolled_back_hands);
            let needed = (huids.len() as u64).max(surviving_expected);
            surviving_ev_checks.push((pid, d, needed));
        }
        let sqlite_ev_for_gen = self.meta.get_ev_overlay_committed_for_gen()?;
        let expected_prev_ev =
            effective_ev_overlay_committed_count(&self.manifest, sqlite_ev_for_gen);
        let fail_log_rb = self.test_fail_log_rollback();
        let fail_ev_commit = self.take_test_fail_ev_overlay_commit();
        let manifest_gen = self.manifest.manifest_generation;
        let has_ev_append = !replacement_ev_recs.is_empty();
        let ev_log_path = self.root.join("ev_overlay.log");
        let meta_ref = &mut self.meta;
        let mut had_unapplied = false;
        let committed_ev_opt = match self.dedup.commit_ev_overlays_append(
            &replacement_ev_recs,
            expected_prev_ev,
            fail_log_rb,
            |new_ev_cnt| {
                if fail_ev_commit {
                    return Err(StorageError::Io(std::io::Error::other(
                        "injected rollback SQLite failure after EV overlay append",
                    )));
                }
                let ev_pair = has_ev_append.then_some((manifest_gen, new_ev_cnt));
                let (changed, unapplied) = meta_ref.rollback_upload_with_summary_and_ev_count(
                    upload_id,
                    &deltas,
                    &surviving_ev_checks,
                    ev_pair,
                )?;
                had_unapplied = unapplied;
                Ok(changed)
            },
        ) {
            Ok(v) => v,
            Err(dedup::EvOverlayCommitError::Storage(err)) => return Err(err),
            Err(dedup::EvOverlayCommitError::RollbackFailed {
                commit_err,
                rollback_err,
            }) => {
                self.pending_commit_recovery_required = true;
                let prefix = match commit_err {
                    Some(ce) => format!("{ce}; "),
                    None => "ev_overlay rollback aborted; ".to_string(),
                };
                return Err(StorageError::Corrupt {
                    path: ev_log_path,
                    detail: format!("{prefix}log rollback failed (reopen required): {rollback_err}"),
                });
            }
        };
        let updated = committed_ev_opt.is_some();
        if let Some(committed_ev_cnt) = committed_ev_opt {
            if had_unapplied {
                self.summary_dirty_on_open = true;
            }
            self.tombstoned_uploads.insert(upload_id);
            self.quarantine_seen = None;
            self.invalidate_disk_bytes_cache();
            self.invalidate_player_room_caches();
            let mut next_manifest = self.manifest.clone();
            next_manifest.pending_upload_commit = None;
            if has_ev_append {
                next_manifest.ev_overlay_committed_count = Some(committed_ev_cnt);
            }
            if had_unapplied {
                next_manifest.summary_dirty = true;
            }
            next_manifest.updated_at = now_unix_secs();
            stamp_manifest_mutation(&self.root, &mut next_manifest);
            self.write_manifest_snapshot(&next_manifest)?;
            self.manifest = next_manifest;
        }
        Ok(updated)
    }

    /// Backfill `ev_overlay.log` once for legacy pre-v5.0.103 databases that have live entries in
    /// `card_overlay.log` while `manifest.ev_overlay_committed_count` is still `None` or deferred
    /// (`manifest.ev_overlay_backfill_pending == true`).
    pub fn backfill_missing_ev_overlays(&mut self, update_summaries: bool) -> Result<u64> {
        self.backfill_missing_ev_overlays_cancellable(update_summaries, None)
    }

    pub fn backfill_missing_ev_overlays_cancellable(
        &mut self,
        update_summaries: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<u64> {
        if self.read_only {
            return Ok(0);
        }
        self.require_writable()?;
        if self.manifest.ev_overlay_committed_count.is_some()
            && !self.manifest.ev_overlay_backfill_pending
        {
            return Ok(0);
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }
        let sqlite_ev_for_gen = self.meta.get_ev_overlay_committed_for_gen()?;
        let expected_prev_ev =
            effective_ev_overlay_committed_count(&self.manifest, sqlite_ev_for_gen);
        let ensure_clean_ev_log = |exp_opt: Option<u64>| -> Result<u64> {
            let on_disk = self.dedup.on_disk_ev_overlay_count();
            if let Some(exp) = exp_opt {
                if on_disk != exp {
                    return Err(StorageError::Corrupt {
                        path: self.root.join("ev_overlay.log"),
                        detail: format!(
                            "ev_overlay.log count mismatch during backfill: on_disk={on_disk}, expected={exp}"
                        ),
                    });
                }
                Ok(exp)
            } else {
                Ok(on_disk)
            }
        };
        if !self.dedup.has_live_overlays(&self.tombstoned_uploads) {
            let _ = ensure_clean_ev_log(expected_prev_ev)?;
            if self.manifest.ev_overlay_backfill_pending {
                let mut next_manifest = self.manifest.clone();
                next_manifest.ev_overlay_backfill_pending = false;
                next_manifest.updated_at = now_unix_secs();
                self.write_manifest_snapshot(&next_manifest)?;
                self.manifest = next_manifest;
            }
            return Ok(0);
        }
        let candidate_uids = self
            .dedup
            .live_card_overlay_hand_uids(&self.tombstoned_uploads);
        if candidate_uids.is_empty() {
            let _ = ensure_clean_ev_log(expected_prev_ev)?;
            if self.manifest.ev_overlay_backfill_pending {
                let mut next_manifest = self.manifest.clone();
                next_manifest.ev_overlay_backfill_pending = false;
                next_manifest.updated_at = now_unix_secs();
                self.write_manifest_snapshot(&next_manifest)?;
                self.manifest = next_manifest;
            }
            return Ok(0);
        }

        let mut by_seg: HashMap<u32, Vec<(u32, u64)>> = HashMap::new();
        let mut ext_uids: Vec<u64> = Vec::new();
        for hand_uid in candidate_uids {
            if self
                .dedup
                .has_live_ev_overlay_for_hand(hand_uid, &self.tombstoned_uploads)
            {
                continue;
            }
            let Some(loc) = self.find_hand_location_by_uid(hand_uid) else {
                continue;
            };
            ext_uids.push(hand_uid);
            by_seg
                .entry(loc.segment_id)
                .or_default()
                .push((loc.local_idx, hand_uid));
        }
        ext_uids.sort_unstable();
        let bf_ext_map = if !ext_uids.is_empty() && self.meta.has_any_hand_accounting_ext()? {
            self.meta.load_hand_accounting_ext(&ext_uids)?
        } else {
            HashMap::new()
        };

        let mut seg_batches: Vec<(&SegmentReader, Vec<(u32, u64)>)> = Vec::with_capacity(by_seg.len());
        for (seg_id, mut items) in by_seg {
            if let Some(seg) = self.segment_by_id(seg_id) {
                items.sort_unstable_by_key(|&(local_idx, _)| local_idx);
                seg_batches.push((seg, items));
            }
        }

        let dedup_ref = &self.dedup;
        let tombstoned_ref = &self.tombstoned_uploads;
        let bf_ext_ref = &bf_ext_map;
        let partial_results: Vec<(Vec<EvOverlayRec>, HashMap<u64, (PlayerSummaryDelta, HashSet<u64>)>)> = seg_batches
            .into_par_iter()
            .map(|(seg, items)| -> Result<(Vec<EvOverlayRec>, HashMap<u64, (PlayerSummaryDelta, HashSet<u64>)>)> {
                let mut local_recs = Vec::new();
                let mut local_deltas: HashMap<u64, (PlayerSummaryDelta, HashSet<u64>)> = HashMap::new();
                let mut block_cache: HashMap<(u32, usize), Vec<PlayerHandRec>> = HashMap::new();
                for (i, (local_idx, hand_uid)) in items.into_iter().enumerate() {
                    if (i & 31) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Err(StorageError::Cancelled);
                    }
                    let Some(&base_hand) = seg.hand(local_idx) else {
                        continue;
                    };
                    if tombstoned_ref.contains(&base_hand.upload_id) {
                        continue;
                    }
                    let base_players =
                        seg.try_hand_players_ephemeral_cached(local_idx, &mut block_cache)?;
                    if block_cache.len() > 64 {
                        block_cache.clear();
                    }
                    let mut cur_players = base_players.clone();
                    let mut max_card_upload_id = 0u32;
                    for p in &mut cur_players {
                        if let Some(ov) = dedup_ref.best_overlay(
                            hand_uid,
                            p.seat_no,
                            p.hole_len,
                            tombstoned_ref,
                        ) {
                            p.hole_len = ov.hole_len;
                            p.hole_cards = ov.hole_cards;
                            p.preflop_flags |= pf_flags::HAS_HOLE_CARDS;
                            max_card_upload_id = max_card_upload_id.max(ov.upload_id);
                        }
                    }
                    if max_card_upload_id == 0 {
                        continue;
                    }
                    let events = seg.read_hand_events(&base_hand)?;
                    let has_allin = cur_players
                        .iter()
                        .any(|p| (p.preflop_flags & pf_flags::HAD_ALLIN) != 0)
                        || events.iter().any(|e| {
                            (e.flags & (ev_flags::STRICT_ALLIN | ev_flags::H2N_ALLIN_15BB)) != 0
                                || matches!(
                                    ActionKind::from_u8(e.action),
                                    ActionKind::AllIn | ActionKind::PostAutoAllin
                                )
                        });
                    let raw_text = if has_allin {
                        seg.read_raw_hand_opt(local_idx)?.unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let mut upd_hand = base_hand;
                    let exposed_cnt = cur_players.iter().filter(|p| p.hole_len > 0).count();
                    if exposed_cnt >= 2 {
                        upd_hand.flags |= hand_flags::HAS_EXPOSED_CARDS;
                    }
                    let ext = match seg.accounting_ext_for(hand_uid)? {
                        Some(e) => Some(e),
                        None => bf_ext_ref.get(&hand_uid).cloned(),
                    };
                    let (mut ch, accounting_ambiguous) = Self::rebuild_canonical_hand_from_stored(
                        upd_hand,
                        events,
                        cur_players,
                        raw_text,
                        ext,
                    );
                    pd_equity::enrich_hand(&mut ch);
                    if accounting_ambiguous {
                        ch.hand_rec.flags = (ch.hand_rec.flags & !hand_flags::HAS_ALLIN_EQUITY)
                            | hand_flags::ALLIN_EV_CONFLICTING_POT;
                        for cp in &mut ch.players {
                            cp.rec.ev_net_units = cp.rec.net_units;
                        }
                    } else {
                        let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
                    }

                    let ev_mask = hand_flags::HAS_ALLIN_EQUITY
                        | hand_flags::ALLIN_EV_CONFLICTING_POT
                        | hand_flags::HAS_EXPOSED_CARDS
                        | hand_flags::ALLIN_EV_TOO_MANY_PLAYERS;
                    let flags_changed =
                        (ch.hand_rec.flags & ev_mask) != (base_hand.flags & ev_mask);
                    let any_player_changed = ch.players.iter().any(|cp| {
                        base_players
                            .iter()
                            .find(|bp| bp.seat_no == cp.rec.seat_no)
                            .is_some_and(|bp| {
                                cp.rec.ev_net_units != bp.ev_net_units
                                    || cp.rec.flop_hand_class != bp.flop_hand_class
                                    || cp.rec.turn_hand_class != bp.turn_hand_class
                                    || cp.rec.river_hand_class != bp.river_hand_class
                            })
                    });
                    if !flags_changed && !any_player_changed {
                        continue;
                    }
                    let new_flags_byte = ev_overlay_flags_from_u32(ch.hand_rec.flags);
                    let bb_f = (ch.hand_rec.bb_units.max(1)) as f64;
                    for cp in &ch.players {
                        if let Some(bp) = base_players.iter().find(|b| b.seat_no == cp.rec.seat_no) {
                            let ent = local_deltas
                                .entry(bp.player_id)
                                .or_insert_with(|| (PlayerSummaryDelta::default(), HashSet::new()));
                            if cp.rec.ev_net_units != bp.ev_net_units {
                                ent.0.ev_bb_sum +=
                                    ((cp.rec.ev_net_units - bp.ev_net_units) as f64) / bb_f;
                            }
                            ent.1.insert(hand_uid);
                        }
                        local_recs.push(EvOverlayRec {
                            hand_uid,
                            ev_net_units: cp.rec.ev_net_units,
                            upload_id: max_card_upload_id,
                            seat_no: cp.rec.seat_no,
                            flags: new_flags_byte,
                            flop_hand_class: cp.rec.flop_hand_class,
                            turn_hand_class: cp.rec.turn_hand_class,
                            river_hand_class: cp.rec.river_hand_class,
                            _pad: [0; 3],
                            ev_seq: 0,
                        });
                    }
                }
                Ok((local_recs, local_deltas))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut backfill_recs: Vec<EvOverlayRec> = Vec::new();
        let mut ev_deltas: HashMap<u64, (PlayerSummaryDelta, HashSet<u64>)> = HashMap::new();
        for (recs, deltas) in partial_results {
            backfill_recs.extend(recs);
            for (pid, (d, huids)) in deltas {
                let ent = ev_deltas
                    .entry(pid)
                    .or_insert_with(|| (PlayerSummaryDelta::default(), HashSet::new()));
                ent.0.merge(d);
                ent.1.extend(huids);
            }
        }
        backfill_recs.sort_unstable_by_key(|r| (r.hand_uid, r.seat_no));

        let added = backfill_recs.len() as u64;
        let mut had_unapplied = false;
        let committed_ev_cnt = if !backfill_recs.is_empty() {
            if !update_summaries {
                // Persist `summary_dirty = true` BEFORE committing EV overlays during a deferred
                // summary rebuild and install in-memory dirty flags ONLY after the atomic write succeeds.
                if !self.manifest.summary_dirty {
                    let mut dirty_manifest = self.manifest.clone();
                    dirty_manifest.summary_dirty = true;
                    dirty_manifest.updated_at = now_unix_secs();
                    self.write_manifest_snapshot(&dirty_manifest)?;
                    self.manifest = dirty_manifest;
                }
                self.summary_dirty_on_open = true;
            }
            let ev_checks: Vec<(u64, PlayerSummaryDelta, u64)> = if update_summaries {
                let mut out = Vec::with_capacity(ev_deltas.len());
                for (pid, (d, huids)) in ev_deltas {
                    let expected_sql = self.expected_sqlite_hands_for_pid(pid, None, 0)?;
                    let needed = (huids.len() as u64).max(expected_sql);
                    out.push((pid, d, needed));
                }
                out
            } else {
                Vec::new()
            };
            let fail_log_rb = self.test_fail_log_rollback();
            let fail_ev_commit = self.take_test_fail_ev_overlay_commit();
            let manifest_gen = self.manifest.manifest_generation;
            let ev_log_path = self.root.join("ev_overlay.log");
            let meta_ref = &mut self.meta;
            let committed_cnt = match self.dedup.commit_ev_overlays_append(
                &backfill_recs,
                expected_prev_ev,
                fail_log_rb,
                |new_cnt| {
                    if fail_ev_commit {
                        return Err(StorageError::Io(std::io::Error::other(
                            "injected backfill SQLite failure after EV overlay append",
                        )));
                    }
                    had_unapplied = meta_ref.apply_summary_deltas_and_ev_count(
                        &ev_checks,
                        manifest_gen,
                        new_cnt,
                        !update_summaries,
                    )?;
                    Ok(true)
                },
            ) {
                Ok(Some(cnt)) => cnt,
                Ok(None) => expected_prev_ev.unwrap_or_else(|| self.dedup.on_disk_ev_overlay_count()),
                Err(dedup::EvOverlayCommitError::Storage(err)) => return Err(err),
                Err(dedup::EvOverlayCommitError::RollbackFailed {
                    commit_err,
                    rollback_err,
                }) => {
                    self.pending_commit_recovery_required = true;
                    let prefix = match commit_err {
                        Some(ce) => format!("{ce}; "),
                        None => "ev_overlay backfill aborted; ".to_string(),
                    };
                    return Err(StorageError::Corrupt {
                        path: ev_log_path,
                        detail: format!(
                            "{prefix}log rollback failed (reopen required): {rollback_err}"
                        ),
                    });
                }
            };
            if had_unapplied {
                self.summary_dirty_on_open = true;
            }
            committed_cnt
        } else {
            ensure_clean_ev_log(expected_prev_ev)?
        };
        let mut next_manifest = self.manifest.clone();
        next_manifest.ev_overlay_backfill_pending = false;
        next_manifest.ev_overlay_committed_count = Some(committed_ev_cnt);
        if had_unapplied {
            next_manifest.summary_dirty = true;
        }
        next_manifest.updated_at = now_unix_secs();
        stamp_manifest_mutation(&self.root, &mut next_manifest);
        self.write_manifest_snapshot(&next_manifest)?;
        self.manifest = next_manifest;
        Ok(added)
    }

    /// Recompute `meta.sqlite::player_summary` from scratch across all live (non-tombstoned) hands.
    /// Returns the number of player summary rows written.
    pub fn rebuild_player_summary(&mut self) -> Result<u64> {
        self.rebuild_player_summary_cancellable(None)
    }

    /// Cancellable sequential single-pass recomputation of `meta.sqlite::player_summary`.
    pub fn rebuild_player_summary_cancellable(
        &mut self,
        cancel: Option<&AtomicBool>,
    ) -> Result<u64> {
        self.require_writable()?;
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }
        self.backfill_missing_ev_overlays_cancellable(false, cancel)?;
        let mut deltas: HashMap<u64, PlayerSummaryDelta> = HashMap::new();
        let mut ev_buf = Vec::new();
        let mut ph_buf = Vec::new();
        let mut is_target = Vec::new();
        let mut masks_vec = Vec::new();
        for seg in &self.segments {
            Self::scan_segment_summary_deltas(
                seg,
                1,
                None,
                &self.tombstoned_uploads,
                Some(&self.dedup),
                cancel,
                &mut ev_buf,
                &mut ph_buf,
                &mut is_target,
                &mut masks_vec,
                &mut deltas,
            )?;
        }
        let rows: Vec<(u64, PlayerSummaryDelta)> = deltas.into_iter().collect();
        let written = self
            .meta
            .replace_all_player_summaries_with_gen(&rows, Some(self.manifest.manifest_generation))?;
        // This scan included every committed segment, including unflushed upload chunks.
        for handle in self.active_uploads.values_mut() {
            handle.pending_summary_deltas.clear();
            handle.pending_ev_deltas.clear();
            handle.unflushed_from_hand_uid = None;
        }
        self.pending_finishes.clear();
        self.summary_dirty_on_open = false;
        if self.manifest.summary_dirty {
            let mut next_manifest = self.manifest.clone();
            next_manifest.summary_dirty = false;
            self.write_manifest_snapshot(&next_manifest)?;
            self.manifest = next_manifest;
        }
        Ok(written)
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_segment_summary_deltas(
        seg: &SegmentReader,
        sign: i64,
        only_upload_id: Option<u32>,
        tombstoned: &HashSet<u32>,
        dedup: Option<&DedupStore>,
        cancel: Option<&AtomicBool>,
        ev_buf: &mut Vec<EventV2Rec>,
        ph_buf: &mut Vec<PlayerHandRec>,
        is_target: &mut Vec<bool>,
        masks_vec: &mut Vec<segment::HandSummaryMasks>,
        deltas: &mut HashMap<u64, PlayerSummaryDelta>,
    ) -> Result<()> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }
        let hdr = seg.header();
        if let Some(target_uid) = only_upload_id {
            if hdr.upload_id != 0 && hdr.upload_id != target_uid {
                return Ok(());
            }
        } else if !tombstoned.is_empty()
            && hdr.upload_id != 0
            && tombstoned.contains(&hdr.upload_id)
        {
            return Ok(());
        }

        let hands = seg.hands();
        if hands.is_empty() {
            return Ok(());
        }

        is_target.clear();
        is_target.reserve(hands.len());
        let mut any_match = false;
        if let Some(target_uid) = only_upload_id {
            for h in hands {
                let m = h.upload_id == target_uid;
                any_match |= m;
                is_target.push(m);
            }
        } else if tombstoned.is_empty() || hdr.upload_id != 0 {
            is_target.resize(hands.len(), true);
            any_match = true;
        } else {
            for h in hands {
                let m = !tombstoned.contains(&h.upload_id);
                any_match |= m;
                is_target.push(m);
            }
        }
        if !any_match {
            return Ok(());
        }

        masks_vec.clear();
        masks_vec.resize(hands.len(), segment::HandSummaryMasks::default());
        let n_ev_blocks = seg.event_block_count();
        for b in 0..n_ev_blocks {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(StorageError::Cancelled);
            }
            let Some((h_start, h_end)) = seg.event_block_hand_range(b) else {
                continue;
            };
            if !is_target[h_start..h_end].iter().any(|&m| m) {
                continue;
            }
            let Some((_, _, base_ev_off, ev_len)) = seg.read_event_block_into(b, ev_buf)? else {
                continue;
            };
            let blk_evs = &ev_buf[..ev_len];
            for h_idx in h_start..h_end {
                if !is_target[h_idx] {
                    continue;
                }
                let hand = &hands[h_idx];
                if hand.event_count == 0 {
                    continue;
                }
                let events = hand.event_offset.checked_sub(base_ev_off)
                    .and_then(|start| usize::try_from(start).ok())
                    .and_then(|start| blk_evs.get(start..))
                    .and_then(|events| events.get(..hand.event_count as usize))
                    .ok_or_else(|| StorageError::Corrupt {
                        path: seg.dir().join("event_blocks.idx"),
                        detail: format!("missing events for hand {}", hand.hand_uid),
                    })?;
                masks_vec[h_idx] = segment::scan_hand_summary_masks(events);
            }
        }

        let has_ev_overlays = dedup.is_some_and(|d| d.has_live_ev_overlays(tombstoned));
        let mut player_rows = 0u64;
        seg.for_each_player_block_into_cancellable(cancel, ph_buf, |blk| {
            for rec in blk {
                let h_idx = rec.hand_local_idx as usize;
                if !hands.get(h_idx).is_some_and(|hand| hand.hand_uid == rec.hand_uid) {
                    continue;
                }
                player_rows += 1;
                if is_target[h_idx] {
                    if has_ev_overlays {
                        let mut eff_rec = *rec;
                        if let Some(d) = dedup {
                            d.apply_ev_overlay(&mut eff_rec, None, tombstoned);
                        }
                        accumulate_player_hand_summary(
                            &hands[h_idx],
                            &masks_vec[h_idx],
                            &eff_rec,
                            sign,
                            deltas,
                        );
                    } else {
                        accumulate_player_hand_summary(
                            &hands[h_idx],
                            &masks_vec[h_idx],
                            rec,
                            sign,
                            deltas,
                        );
                    }
                }
            }
        })?;
        if player_rows != hdr.n_player_hands {
            return Err(StorageError::Corrupt {
                path: seg.dir().join("player_blocks.idx"),
                detail: format!("expected {} player rows, found {player_rows}", hdr.n_player_hands),
            });
        }
        Ok(())
    }

    /// Lightweight pre-flight check that compaction (including async pre-backfill staging)
    /// can start cleanly (database writable, no active uploads).
    /// [`Self::begin_compaction_plan`] enforces `!ev_overlay_backfill_pending`.
    pub fn ensure_ready_for_compaction_plan(&self) -> Result<()> {
        let _writer = self.reserve_segment_output()?;
        if !self.active_uploads.is_empty() {
            return Err(StorageError::Busy(
                "cannot compact segments while an import is in progress".into(),
            ));
        }
        Ok(())
    }

    /// Step 1 of non-blocking compaction: capture an immutable plan under a read lock.
    pub fn begin_compaction_plan(&self) -> Result<CompactionPlan> {
        self.ensure_ready_for_compaction_plan()?;
        if self.manifest.ev_overlay_backfill_pending {
            return Err(StorageError::Busy(
                "EV overlay backfill is pending; run backfill_missing_ev_overlays before compaction"
                    .into(),
            ));
        }
        let old_seg_ids: Vec<u32> = self.segments.iter().map(|s| s.segment_id()).collect();
        let hands_total: u64 = self.segments.iter().map(|s| s.header().n_hands).sum();
        let keep_raw_text = self.segments.iter().any(|seg| {
            let hdr = seg.header();
            !(hdr.upload_id != 0 && self.tombstoned_uploads.contains(&hdr.upload_id))
                && seg.has_raw_text()
        });
        let has_overlays = self.dedup.has_overlays() || self.dedup.has_ev_overlays();
        let overlay_hand_uids = if has_overlays {
            Some(self.dedup.overlay_hand_uids_set())
        } else {
            None
        };
        Ok(CompactionPlan {
            segments_before: old_seg_ids.len(),
            old_seg_ids,
            expected_tombstones: self.tombstoned_uploads.clone(),
            hands_total,
            keep_raw_text,
            has_overlays,
            overlay_hand_uids,
            next_seg_id: self.manifest.next_segment_id,
            db_root: self.root.clone(),
            segments_root: self.root.join("segments"),
        })
    }

    /// Step 2 of non-blocking compaction: copy hands from one source segment (`seg_id`) starting at
    /// `*start_local_idx` into `batch`, releasing the DB read lock whenever a 500k-hand output chunk
    /// is ready to sort/compress (`CompactSegmentStep::NeedFlush`).
    ///
    /// Checks `cancel` cooperatively every 2 048 hands and emits progress via `on_progress`.
    pub fn compact_plan_segment<F>(
        &self,
        plan: &mut CompactionPlan,
        batch: &mut CompactionBatch,
        seg_id: u32,
        start_local_idx: &mut usize,
        cancel: &std::sync::atomic::AtomicBool,
        on_progress: &mut F,
    ) -> Result<CompactSegmentStep>
    where
        F: FnMut(CompactionProgress),
    {
        use std::sync::atomic::Ordering;

        if cancel.load(Ordering::Relaxed) {
            return Err(StorageError::Cancelled);
        }

        // A stale plan must fail before a writer can replace a newly committed directory.
        if let Some(lock) = &batch.writer_lock {
            if !self.owns_segment_output(lock) {
                return Err(StorageError::Busy("compaction belongs to another database".into()));
            }
        } else {
            if !self.active_uploads.is_empty()
                || plan.db_root != self.root
                || batch.db_root != self.root
                || plan.next_seg_id != self.manifest.next_segment_id
                || plan.old_seg_ids != self.manifest.active_segments
                || plan.expected_tombstones != self.tombstoned_uploads
            {
                return Err(StorageError::Busy("database changed before compaction".into()));
            }
            batch.writer_lock = Some(self.reserve_segment_output()?);
        }
        if plan.old_seg_ids.get(batch.segments_done) != Some(&seg_id) {
            return Err(StorageError::Busy("unexpected source segment during compaction".into()));
        }
        let Some(&seg_idx) = self.segment_idx_by_id.get(&seg_id) else {
            return Err(StorageError::MissingSegment(seg_id));
        };
        let seg = &self.segments[seg_idx];
        let hdr = seg.header();

        if hdr.upload_id != 0 && self.tombstoned_uploads.contains(&hdr.upload_id) {
            if *start_local_idx == 0 {
                batch.hands_purged += hdr.n_hands;
                batch.hands_done += hdr.n_hands;
                batch.segments_done += 1;
                *start_local_idx = hdr.n_hands as usize;
                on_progress(CompactionProgress {
                    segments_done: batch.segments_done,
                    segments_total: plan.segments_before,
                    hands_done: batch.hands_done,
                    hands_total: plan.hands_total,
                    hands_kept: batch.hands_kept,
                    hands_purged: batch.hands_purged,
                });
            }
            return Ok(CompactSegmentStep::SegmentDone);
        }

        if *start_local_idx == 0 {
            self.validate_segment_all_player_rooms_and_recs(seg)?;
            seg.ensure_events_binding_valid()?;
            seg.ensure_raw_binding_valid()?;
            seg.check_v1_player_hands_binding()?;
        }

        let hands = seg.hands();
        let seg_has_raw = plan.keep_raw_text && seg.has_raw_text();
        // Raw-text availability is stored per segment. Mixing modes turns missing
        // histories into apparently available empty text.
        if batch.cur_writer.as_ref().is_some_and(|(_, _, w)| w.stores_raw_text() != seg_has_raw) {
            if let Some(writer) = batch.take_final_writer() {
                return Ok(CompactSegmentStep::NeedFlush(writer));
            }
        }
        let hp_idx = seg.checked_hand_players_index()?;
        // The display-oriented hand_players fallback skips unreadable blocks. Compaction
        // replaces the source segment, so every path must propagate decompression errors.
        let mut players_buf = Vec::new();
        let len = seg.read_all_player_hands_into_cancellable(Some(cancel), &mut players_buf)?;
        if len != hdr.n_player_hands as usize {
            return Err(StorageError::Corrupt {
                path: seg.dir().join("player_blocks.idx"),
                detail: format!(
                    "segment header promises {} player-hand rows, {len} could be read",
                    hdr.n_player_hands,
                ),
            });
        }
        if hp_idx.is_none() {
            // Legacy segments may lack the reverse index. Group once instead of rescanning
            // and decompressing every player block separately for every hand.
            players_buf.sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));
        }
        let mut hand_players_scratch: Vec<PlayerHandRec> = Vec::with_capacity(10);
        let rooms_lookup = self.player_rooms_lookup()?;
        let seg_sql_ext = if seg.accounting_ext_hash()?.is_none() && self.meta.has_any_hand_accounting_ext()? {
            let uids: Vec<u64> = hands[*start_local_idx..]
                .iter()
                .filter(|h| !self.tombstoned_uploads.contains(&h.upload_id))
                .map(|h| h.hand_uid)
                .collect();
            self.meta.load_hand_accounting_ext(&uids)?
        } else {
            HashMap::new()
        };

        while *start_local_idx < hands.len() {
            let local_idx = *start_local_idx;
            let hand = hands[local_idx];

            if (local_idx & 2047) == 0 && cancel.load(Ordering::Relaxed) {
                return Err(StorageError::Cancelled);
            }

            if self.tombstoned_uploads.contains(&hand.upload_id) {
                batch.hands_purged += 1;
                batch.hands_done += 1;
                *start_local_idx += 1;
                if (batch.hands_done & 2047) == 0 {
                    on_progress(CompactionProgress {
                        segments_done: batch.segments_done,
                        segments_total: plan.segments_before,
                        hands_done: batch.hands_done,
                        hands_total: plan.hands_total,
                        hands_kept: batch.hands_kept,
                        hands_purged: batch.hands_purged,
                    });
                }
                continue;
            }

            // Roll over output segment writer OFF-LOCK when reaching chunk limit
            if batch
                .cur_writer
                .as_ref()
                .is_some_and(|(_, _, w)| w.len() >= COMPACT_MAX_HANDS_PER_SEGMENT)
            {
                let (w_seg_id, w_seg_dir, writer) = batch.cur_writer.take().unwrap();
                on_progress(CompactionProgress {
                    segments_done: batch.segments_done,
                    segments_total: plan.segments_before,
                    hands_done: batch.hands_done,
                    hands_total: plan.hands_total,
                    hands_kept: batch.hands_kept,
                    hands_purged: batch.hands_purged,
                });
                return Ok(CompactSegmentStep::NeedFlush(ReadyCompactionWriter {
                    seg_id: w_seg_id,
                    seg_dir: w_seg_dir,
                    writer,
                }));
            }

            if batch.cur_writer.is_none() {
                let out_seg_id = plan.next_seg_id;
                plan.next_seg_id = plan.next_seg_id.checked_add(1).ok_or_else(|| {
                    StorageError::Corrupt {
                        path: plan.db_root.join("manifest.json"),
                        detail: "segment ID space exhausted during compaction".into(),
                    }
                })?;
                let out_seg_dir = plan.segments_root.join(segment_dir_name(out_seg_id));
                // Compacted segments use upload_id = 0 in header so per-hand tombstoning remains exact
                let mut writer = SegmentWriter::with_options(&out_seg_dir, out_seg_id, 0, seg_has_raw);
                writer.writer_lock = batch.writer_lock.clone();
                batch.cur_writer = Some((out_seg_id, out_seg_dir, writer));
            }

            hand_players_scratch.clear();
            if let Some((hp_offsets, hp_positions)) = hp_idx {
                let p_start = hp_offsets[local_idx] as usize;
                let p_end = hp_offsets[local_idx + 1] as usize;
                for &pos in hp_positions.get(p_start..p_end).unwrap_or(&[]) {
                    if let Some(&r) = players_buf.get(pos as usize) {
                        hand_players_scratch.push(r);
                    }
                }
            } else {
                let start = players_buf.partition_point(|r| (r.hand_local_idx as usize) < local_idx);
                let rows = players_buf[start..].iter()
                    .take_while(|r| r.hand_local_idx as usize == local_idx);
                hand_players_scratch.extend(rows.copied());
            }
            if hand_players_scratch.len() != hand.n_players as usize
                || hand_players_scratch.iter().any(|r| {
                    r.hand_local_idx as usize != local_idx || r.hand_uid != hand.hand_uid
                })
                || hand_players_scratch.windows(2).any(|w| w[0].seat_idx >= w[1].seat_idx)
            {
                return Err(StorageError::Corrupt {
                    path: seg.dir().join("hand_players.idx"),
                    detail: format!("inconsistent player rows for hand {}", hand.hand_uid),
                });
            }

            // Compute exact full-card exposure mask (folding live overlays) so post-compaction
            // `dedup_masks.bin` stays 100% aligned with `dedup.idx`!
            let full_len = full_hole_card_count(hand.game_type);
            let mut mask: u64 = 0;
            // A duplicate-only upload can reveal cards between planning and the first
            // step without changing any segment IDs. Keep these overlays too.
            let mut has_live_overlay = false;
            for r in &hand_players_scratch {
                let mut eff_len = r.hole_len;
                if self.dedup.has_overlays() {
                    if let Some(ov) = self.dedup.best_overlay(
                        hand.hand_uid,
                        r.seat_no,
                        eff_len,
                        &self.tombstoned_uploads,
                    ) {
                        eff_len = ov.hole_len;
                        has_live_overlay = true;
                    }
                }
                if eff_len >= full_len {
                    mask |= seat_exposed_bit(r.seat_no);
                }
            }

            let raw_text = if seg_has_raw {
                seg.read_raw_hand(local_idx as u32)?
            } else {
                String::new()
            };

            let tournament_hash = seg.tournament_hash(local_idx as u32);
            let room_hand_id_num = seg.room_hand_id_u64(local_idx as u32);
            let (cur_seg_id, _, writer) = batch.cur_writer.as_mut().unwrap();
            for r in &hand_players_scratch {
                if let Some((rid, nh)) = rooms_lookup.get_room_and_name_hash(r.player_id) {
                    writer.register_player_dict_hash(r.player_id, rid, nh);
                }
            }
            if let Some(ext) = seg.accounting_ext_for(hand.hand_uid)? {
                writer.push_accounting_ext(hand.hand_uid, ext);
            } else if let Some(ext) = seg_sql_ext.get(&hand.hand_uid) {
                writer.push_accounting_ext(hand.hand_uid, ext.clone());
            }
            // Fallible zero-alloc read: an unreadable event block must abort compaction, not drop events.
            let new_local_idx = seg.try_with_hand_events(&hand, |events| {
                writer.push_hand_with_meta(
                    hand,
                    events,
                    &hand_players_scratch,
                    &raw_text,
                    tournament_hash,
                    room_hand_id_num,
                )
            })?;
            let entry = DedupEntry {
                dedup_key: hand.dedup_key,
                hand_uid: hand.hand_uid,
                segment_id: *cur_seg_id,
                local_idx: new_local_idx,
            };
            batch.push_dedup_entry(&entry, mask)?;
            if let Some(ref mut set) = batch.live_hand_uids {
                if has_live_overlay
                    || plan.overlay_hand_uids.as_ref().is_some_and(|uids| uids.contains(&hand.hand_uid))
                {
                    set.insert(hand.hand_uid);
                }
            }
            batch.hands_kept += 1;
            batch.hands_done += 1;
            *start_local_idx += 1;

            if (batch.hands_done & 2047) == 0 {
                on_progress(CompactionProgress {
                    segments_done: batch.segments_done,
                    segments_total: plan.segments_before,
                    hands_done: batch.hands_done,
                    hands_total: plan.hands_total,
                    hands_kept: batch.hands_kept,
                    hands_purged: batch.hands_purged,
                });
            }
        }

        batch.segments_done += 1;
        on_progress(CompactionProgress {
            segments_done: batch.segments_done,
            segments_total: plan.segments_before,
            hands_done: batch.hands_done,
            hands_total: plan.hands_total,
            hands_kept: batch.hands_kept,
            hands_purged: batch.hands_purged,
        });
        Ok(CompactSegmentStep::SegmentDone)
    }

    /// Step 3 of non-blocking compaction: atomically rewrite dedup indices, update `manifest.json`,
    /// swap in compacted segments (releasing old Windows `mmap` handles), and return old segment
    /// directories to remove off-lock.
    pub fn commit_compaction(
        &mut self,
        plan: &CompactionPlan,
        mut batch: CompactionBatch,
    ) -> Result<(CompactionReport, Vec<PathBuf>)> {
        if let Err(e) = self.require_writable() {
            batch.cleanup_staged();
            return Err(e);
        }
        if !self.active_uploads.is_empty() {
            batch.cleanup_staged();
            return Err(StorageError::Busy(
                "cannot commit compaction while an import is in progress".into(),
            ));
        }
        let cur_seg_ids: Vec<u32> = self.segments.iter().map(|s| s.segment_id()).collect();
        if cur_seg_ids != plan.old_seg_ids || self.tombstoned_uploads != plan.expected_tombstones {
            batch.cleanup_staged();
            return Err(StorageError::Busy(
                "database changed while compaction was running — retry compaction".into(),
            ));
        }

        let staged_hands: u64 = batch.new_readers.iter().map(|s| s.header().n_hands).sum();
        if batch.db_root != self.root || plan.db_root != self.root
            || batch.writer_lock.as_ref().is_some_and(|lock| !self.owns_segment_output(lock))
            || batch.segments_done != plan.segments_before
            || batch.hands_done != plan.hands_total
            || batch.hands_kept.checked_add(batch.hands_purged) != Some(plan.hands_total)
            || batch.dedup_entries_written != batch.hands_kept
            || staged_hands != batch.hands_kept
            || batch.new_expected_accounting_ext_hashes.len() != batch.new_readers.len()
            || !batch.new_readers.iter().map(SegmentReader::segment_id).eq(batch.new_seg_ids.iter().copied())
        {
            batch.cleanup_staged();
            return Err(StorageError::Busy("incomplete or mismatched compaction batch".into()));
        }
        if let Err(e) = self.retry_pending_finishes() {
            batch.cleanup_staged();
            return Err(e);
        }
        let (dedup_tmp, masks_tmp, dedup_count, dedup_hash, masks_hash) = match batch.finish_dedup_writer() {
            Ok(v) => v,
            Err(e) => {
                batch.cleanup_staged();
                return Err(e);
            }
        };
        let staged_dedup = match self.dedup.prepare_compacted_stage_from_streamed(
            dedup_tmp,
            masks_tmp,
            dedup_count,
            dedup_hash,
            masks_hash,
            batch.live_hand_uids.as_ref(),
            &self.tombstoned_uploads,
        ) {
            Ok(v) => v,
            Err(e) => {
                batch.cleanup_staged();
                return Err(e);
            }
        };

        let old_dirs: Vec<PathBuf> = self.segments.iter().map(|s| s.dir().to_path_buf()).collect();

        let mut next_manifest = self.manifest.clone();
        next_manifest.active_segments = batch.new_seg_ids.clone();
        next_manifest.segment_bindings.clear();
        for (reader, &expected_acct) in batch
            .new_readers
            .iter()
            .zip(batch.new_expected_accounting_ext_hashes.iter())
        {
            match ManifestSegmentBinding::from_reader_with_expected_acct(reader, expected_acct) {
                Ok(binding) => {
                    next_manifest.segment_bindings.insert(reader.segment_id(), binding);
                }
                Err(e) => {
                    staged_dedup.cleanup_tmp();
                    batch.cleanup_staged();
                    return Err(e);
                }
            }
        }
        next_manifest.next_segment_id = plan.next_seg_id;
        next_manifest.manifest_generation =
            self.manifest.manifest_generation.saturating_add(1).max(1);
        next_manifest.dedup_committed_count = Some(dedup_count);
        next_manifest.overlay_committed_count = Some(staged_dedup.kept_overlay_count());
        next_manifest.ev_overlay_committed_count = Some(staged_dedup.kept_ev_overlay_count());
        next_manifest.compaction_dedup_pending = true;
        next_manifest.compaction_remove_masks = staged_dedup.remove_masks();
        next_manifest.compaction_pending_hashes =
            Some(staged_dedup.pending_hashes(next_manifest.manifest_generation));
        next_manifest.pending_upload_commit = None;
        next_manifest.updated_at = now_unix_secs();
        stamp_manifest_mutation(&self.root, &mut next_manifest);

        let manifest_tmp = self.root.join("manifest.json.tmp");
        let manifest_json = match serde_json::to_vec_pretty(&next_manifest) {
            Ok(j) => j,
            Err(e) => {
                staged_dedup.cleanup_tmp();
                batch.cleanup_staged();
                return Err(StorageError::Json(e));
            }
        };
        if let Err(e) = (|| -> Result<()> {
            let mut f = File::create(&manifest_tmp)?;
            f.write_all(&manifest_json)?;
            f.sync_all()?;
            Ok(())
        })() {
            let _ = fs::remove_file(&manifest_tmp);
            staged_dedup.cleanup_tmp();
            batch.cleanup_staged();
            return Err(e);
        }

        if let Err(e) = fs::rename(&manifest_tmp, self.root.join("manifest.json")) {
            let _ = fs::remove_file(&manifest_tmp);
            staged_dedup.cleanup_tmp();
            batch.cleanup_staged();
            return Err(e.into());
        }
        self.manifest = next_manifest;

        // `manifest.json` now references the compacted segments; swap live readers immediately and
        // release old Windows mmap handles before finalizing dedup indices or cleaning old dirs.
        let new_readers = std::mem::take(&mut batch.new_readers);
        let old_segments = std::mem::replace(&mut self.segments, new_readers);
        self.rebuild_segment_idx_map();
        drop(old_segments);
        self.dedup.unload_dedup_index();
        self.invalidate_disk_bytes_cache();
        self.invalidate_player_room_caches();

        let (overlays_kept, overlays_purged) = self
            .dedup
            .commit_compacted_stage(staged_dedup, self.manifest.manifest_generation)?;
        if !self.is_summary_dirty() && !self.manifest.ev_overlay_backfill_pending {
            self.meta
                .set_summary_generation(self.manifest.manifest_generation)?;
        }
        self.meta.set_ev_overlay_committed_for_gen(
            self.manifest.manifest_generation,
            self.dedup.on_disk_ev_overlay_count(),
        )?;
        if !plan.expected_tombstones.is_empty() {
            let purged_ids: Vec<u32> = plan.expected_tombstones.iter().copied().collect();
            self.meta.delete_hand_accounting_ext_for_uploads(&purged_ids)?;
        }
        let mut done_manifest = self.manifest.clone();
        done_manifest.compaction_dedup_pending = false;
        done_manifest.compaction_remove_masks = false;
        done_manifest.compaction_pending_hashes = None;
        done_manifest.updated_at = now_unix_secs();
        stamp_manifest_mutation(&self.root, &mut done_manifest);
        self.write_manifest_snapshot(&done_manifest)?;
        self.manifest = done_manifest;

        let report = CompactionReport {
            segments_before: plan.segments_before,
            segments_after: self.segments.len(),
            hands_kept: batch.hands_kept,
            hands_purged: batch.hands_purged,
            overlays_kept,
            overlays_purged,
        };
        Ok((report, old_dirs))
    }

    /// Finish promoting any staged compaction `.tmp` dedup/overlay files on an already-open
    /// database whose earlier `commit_compaction` was interrupted after publishing `manifest.json`.
    pub fn recover_pending_compaction(&mut self) -> Result<bool> {
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }
        if !self.manifest.compaction_dedup_pending {
            return Ok(false);
        }
        let dedup_path = self.root.join("dedup.idx");
        let overlay_path = self.root.join("card_overlay.log");
        dedup::promote_compacted_tmp_files(
            &dedup_path,
            &overlay_path,
            self.manifest.compaction_remove_masks,
            self.manifest.compaction_pending_hashes.as_ref(),
            self.manifest.manifest_generation,
        )?;
        let mut next_dedup = DedupStore::open_or_create_cancellable_with_limits(
            dedup_path.clone(),
            overlay_path,
            false,
            self.manifest.overlay_committed_count,
            self.manifest.ev_overlay_committed_count,
            None,
        )?;
        if let Some(committed_cnt) = self.manifest.dedup_committed_count {
            let on_disk_dedup = next_dedup.on_disk_entry_count();
            if on_disk_dedup < committed_cnt {
                return Err(StorageError::Corrupt {
                    path: dedup_path,
                    detail: format!(
                        "dedup.idx truncated: {on_disk_dedup} entries on disk < manifest dedup_committed_count {committed_cnt}"
                    ),
                });
            }
            next_dedup.truncate_to_committed(committed_cnt)?;
        }
        self.dedup = next_dedup;
        let ov_cnt = self.dedup.on_disk_overlay_count();
        let ev_cnt = self.dedup.on_disk_ev_overlay_count();
        if !self.tombstoned_uploads.is_empty() {
            let purged_ids: Vec<u32> = self.tombstoned_uploads.iter().copied().collect();
            self.meta.delete_hand_accounting_ext_for_uploads(&purged_ids)?;
        }
        self.meta
            .set_ev_overlay_committed_for_gen(self.manifest.manifest_generation, ev_cnt)?;
        if !self.is_summary_dirty() && !self.manifest.ev_overlay_backfill_pending {
            self.meta
                .set_summary_generation(self.manifest.manifest_generation)?;
        }
        let mut next_manifest = self.manifest.clone();
        next_manifest.overlay_committed_count = Some(ov_cnt);
        next_manifest.ev_overlay_committed_count = Some(ev_cnt);
        next_manifest.compaction_dedup_pending = false;
        next_manifest.compaction_remove_masks = false;
        next_manifest.compaction_pending_hashes = None;
        next_manifest.pending_upload_commit = None;
        next_manifest.updated_at = now_unix_secs();
        stamp_manifest_mutation(&self.root, &mut next_manifest);
        self.write_manifest_snapshot(&next_manifest)?;
        self.manifest = next_manifest;
        self.invalidate_disk_bytes_cache();
        self.invalidate_player_room_caches();
        Ok(true)
    }

    /// Merge all active segments into clean compacted v2 segment(s), physically purging tombstoned
    /// uploads and stale overlays, rewriting `dedup.idx`, aligned `dedup_masks.bin`, and
    /// `card_overlay.log`, and safely releasing old `mmap` handles before deleting old segment directories.
    pub fn compact_segments(&mut self) -> Result<CompactionReport> {
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }
        if !self.active_uploads.is_empty() {
            return Err(StorageError::Busy(
                "cannot compact segments while an import is in progress".into(),
            ));
        }
        if self.manifest.compaction_dedup_pending {
            self.recover_pending_compaction()?;
        }
        self.retry_pending_finishes()?;
        let _ = self.backfill_missing_ev_overlays_cancellable(true, None)?;
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut plan = self.begin_compaction_plan()?;
        let mut batch = CompactionBatch::new(&plan);
        let seg_ids = plan.old_seg_ids.clone();
        let mut noop = |_p: CompactionProgress| {};

        for seg_id in seg_ids {
            let mut local_idx = 0usize;
            loop {
                match self.compact_plan_segment(
                    &mut plan,
                    &mut batch,
                    seg_id,
                    &mut local_idx,
                    &cancel,
                    &mut noop,
                ) {
                    Ok(CompactSegmentStep::SegmentDone) => break,
                    Ok(CompactSegmentStep::NeedFlush(ready)) => {
                        if let Err(e) = batch.finish_ready_writer(ready) {
                            batch.cleanup_staged();
                            return Err(e);
                        }
                    }
                    Err(e) => {
                        batch.cleanup_staged();
                        return Err(e);
                    }
                }
            }
        }
        if let Some(final_writer) = batch.take_final_writer() {
            if let Err(e) = batch.finish_ready_writer(final_writer) {
                batch.cleanup_staged();
                return Err(e);
            }
        }

        let (report, old_dirs) = self.commit_compaction(&plan, batch)?;
        for dir in old_dirs {
            if dir.exists() {
                fs::remove_dir_all(&dir)?;
            }
        }
        let _ = self.meta.checkpoint_passive();
        Ok(report)
    }

    /// Scan all active segments lacking `tournament_hashes.bin` that store raw hand text,
    /// extract room-specific `tournament_id`s from raw headers, compute `compute_tournament_hash`,
    /// atomically write `tournament_hashes.bin` whenever at least one hand has a non-zero hash,
    /// and reset those segments' lazy `OnceLock` caches (zero writes to `hands.bin`/`events.zst`).
    pub fn backfill_tournament_hashes(&mut self) -> Result<TournamentBackfillReport> {
        self.require_writable()?;
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let candidates: Vec<usize> = self
            .segments
            .iter()
            .enumerate()
            .filter_map(|(idx, seg)| {
                let hdr = seg.header();
                if hdr.n_hands == 0 {
                    return None;
                }
                if has_tombstones
                    && hdr.upload_id != 0
                    && self.tombstoned_uploads.contains(&hdr.upload_id)
                {
                    return None;
                }
                if seg.has_tournament_hashes() || !seg.has_raw_text() {
                    return None;
                }
                Some(idx)
            })
            .collect();

        if candidates.is_empty() {
            return Ok(TournamentBackfillReport::default());
        }

        let scan_one = |seg_idx: usize| -> Result<(usize, bool, u64)> {
            let seg = &self.segments[seg_idx];
            let hdr = seg.header();
            if hdr.format_mask != 0 && (hdr.format_mask & TOURNEY_FORMAT_MASK) == 0 {
                return Ok((seg_idx, false, 0));
            }
            let hands = seg.hands();
            let mut hashes = vec![0u64; hands.len()];
            let mut tagged = 0u64;
            seg.scan_raw_texts_ephemeral(
                |local_idx| {
                    hands
                        .get(local_idx as usize)
                        .is_some_and(|h| GameFormat::from_u8(h.format).is_tournament())
                },
                |local_idx, raw_text| {
                    if let Some(h) = hands.get(local_idx as usize) {
                        let room = Room::from_u8(h.room_id);
                        if let Some(tid) = extract_tournament_id_from_raw(room, raw_text) {
                            let th = compute_tournament_hash(room, &tid);
                            if th != 0 {
                                hashes[local_idx as usize] = th;
                                tagged += 1;
                            }
                        }
                    }
                },
            )?;
            if tagged > 0 {
                let out_path = seg.dir().join("tournament_hashes.bin");
                atomic_write_file(&out_path, bytemuck::cast_slice(&hashes))?;
                Ok((seg_idx, true, tagged))
            } else {
                Ok((seg_idx, false, 0))
            }
        };

        let outcomes: Vec<(usize, bool, u64)> = if candidates.len() >= 4 {
            let n_threads = std::thread::available_parallelism()
                .map(|n| (n.get() / 3).clamp(2, 6))
                .unwrap_or(4);
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(n_threads)
                .build()
                .ok();
            let res: Result<Vec<(usize, bool, u64)>> = if let Some(pool) = pool {
                pool.install(|| candidates.par_iter().map(|&idx| scan_one(idx)).collect())
            } else {
                candidates.iter().map(|&idx| scan_one(idx)).collect()
            };
            res?
        } else {
            let mut out = Vec::with_capacity(candidates.len());
            for idx in candidates {
                out.push(scan_one(idx)?);
            }
            out
        };

        let mut report = TournamentBackfillReport::default();
        for (seg_idx, written, tagged) in outcomes {
            report.segments_scanned += 1;
            if written {
                self.segments[seg_idx].reset_tournament_hashes_cache();
                report.segments_written += 1;
                report.hands_tagged = report.hands_tagged.saturating_add(tagged);
            }
        }
        if report.segments_written > 0 {
            self.invalidate_disk_bytes_cache();
        }
        Ok(report)
    }

    /// Reclassify tournament `format`, `buyin_cents`, `bounty_pool_cents`, `buyin_currency`, and
    /// `flags` in place from compressed `raw_blocks.zst` without re-importing or touching `events.zst`.
    /// Safe on Windows: drops each modified `SegmentReader`'s `mmap` handles before renaming `hands.bin`
    /// and `header.bin` and re-opens the segment atomically.
    pub fn backfill_hand_headers<F>(&mut self, reclassify: F) -> Result<HeaderBackfillReport>
    where
        F: Fn(Room, &str, &HandRec) -> Option<(u8, i32, i32, u8, u32)> + Sync,
    {
        self.backfill_hand_headers_with_source(|room, _src, raw, existing| {
            reclassify(room, raw, existing)
        })
    }

    /// Phase 1 of two-phase header backfill: scans and decompresses `raw_blocks.zst` under a
    /// shared `&self` read lock so read endpoints stay responsive, returning deltas for Phase 2.
    pub fn scan_header_backfill_deltas<F>(&self, reclassify: F) -> Result<PreparedHeaderBackfill>
    where
        F: Fn(Room, Option<&str>, &str, &HandRec) -> Option<(u8, i32, i32, u8, u32)> + Sync,
    {
        self.require_writable()?;
        let expected_sig = self.db_snapshot_sig();
        let expected_segments_len = self.segments.len();
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let is_file_like_upload_path = |p: &str| -> bool {
            let trimmed = p.trim();
            if trimmed.is_empty() || std::path::Path::new(trimmed).is_dir() {
                return false;
            }
            let base = trimmed
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            [
                ".txt", ".xml", ".hh", ".log", ".zip", ".7z", ".rar", ".gz", ".tar",
            ]
            .iter()
            .any(|ext| base.ends_with(ext))
        };
        let upload_paths: std::collections::HashMap<u32, String> = self
            .meta
            .list_uploads()
            .unwrap_or_default()
            .into_iter()
            .filter(|u| is_file_like_upload_path(&u.source_path))
            .map(|u| (u.upload_id, u.source_path))
            .collect();
        let candidates: Vec<usize> = self
            .segments
            .iter()
            .enumerate()
            .filter_map(|(idx, seg)| {
                let hdr = seg.header();
                if !segment_needs_header_backfill_mask(hdr) {
                    return None;
                }
                if has_tombstones
                    && hdr.upload_id != 0
                    && self.tombstoned_uploads.contains(&hdr.upload_id)
                {
                    return None;
                }
                if !seg.has_raw_text() {
                    return None;
                }
                Some(idx)
            })
            .collect();

        if candidates.is_empty() {
            return Ok(PreparedHeaderBackfill {
                expected_sig,
                expected_segments_len,
                ..PreparedHeaderBackfill::default()
            });
        }

        let not_reclassifiable = AtomicU64::new(0);
        let scan_one = |seg_idx: usize| -> Result<(usize, u32, Vec<HeaderBackfillDelta>)> {
            let seg = &self.segments[seg_idx];
            let seg_id = seg.header().segment_id;
            let upload_id = seg.header().upload_id;
            let src_path = (upload_id != 0)
                .then(|| upload_paths.get(&upload_id).map(String::as_str))
                .flatten();
            let hands = seg.hands();
            let mut deltas: Vec<HeaderBackfillDelta> = Vec::new();
            seg.scan_raw_texts_ephemeral(
                |local_idx| {
                    hands.get(local_idx as usize).is_some_and(|h| {
                        GameFormat::from_u8(h.format).is_tournament()
                            || (h.room_id == Room::GGPoker as u8
                                && (h.buyin_cents > 0 || h.format == GameFormat::AllInOrFold as u8))
                    })
                },
                |local_idx, raw_text| {
                    if let Some(h) = hands.get(local_idx as usize) {
                        if let Some((fmt, bi, bp, cur, flg)) =
                            reclassify(Room::from_u8(h.room_id), src_path, raw_text, h)
                        {
                            deltas.push((local_idx, fmt, bi, bp, cur, flg));
                        } else if h.room_id == Room::IPoker as u8
                            && raw_text.trim_start().starts_with('<')
                            && find_ascii_ci(raw_text, b"<tournamentcode>").is_none()
                        {
                            not_reclassifiable.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                },
            )?;
            Ok((seg_idx, seg_id, deltas))
        };

        let mut pending: Vec<(usize, u32, Vec<HeaderBackfillDelta>)> = if candidates.len() >= 4 {
            let n_threads = std::thread::available_parallelism()
                .map(|n| (n.get() / 4).clamp(2, 4))
                .unwrap_or(4);
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(n_threads)
                .build()
                .ok();
            let res: Result<Vec<(usize, u32, Vec<HeaderBackfillDelta>)>> = if let Some(pool) = pool
            {
                pool.install(|| candidates.par_iter().map(|&idx| scan_one(idx)).collect())
            } else {
                candidates.iter().map(|&idx| scan_one(idx)).collect()
            };
            res?
        } else {
            let mut out = Vec::with_capacity(candidates.len());
            for idx in candidates {
                out.push(scan_one(idx)?);
            }
            out
        };

        // Promote sibling `Mtt` hands (without `HAS_PKO`) sharing `(room_id, tournament_hash)`
        // with any hand where `HAS_BOUNTY_ELIM` fired (e.g. WPT Daily Crown [Mystery] pre-bounty phase).
        let mut bounty_elim_tourneys: HashSet<(u8, u64)> = HashSet::new();
        for &(seg_idx, _, ref deltas) in &pending {
            let seg = &self.segments[seg_idx];
            if !seg.has_tournament_hashes() {
                continue;
            }
            let hands = seg.hands();
            for &(local_idx, fmt, _, _, _, flg) in deltas {
                if (flg & hand_flags::HAS_BOUNTY_ELIM) != 0
                    && fmt == GameFormat::MysteryBounty as u8
                {
                    if let Some(h) = hands.get(local_idx as usize) {
                        if has_tombstones && self.tombstoned_uploads.contains(&h.upload_id) {
                            continue;
                        }
                        let th = seg.tournament_hash(local_idx);
                        if th != 0 {
                            bounty_elim_tourneys.insert((h.room_id, th));
                        }
                    }
                }
            }
        }
        // Also seed from already-flagged MysteryBounty hands (e.g. imported directly or previous pass).
        for (seg_idx, seg) in self.segments.iter().enumerate() {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && self.tombstoned_uploads.contains(&hdr.upload_id) {
                continue;
            }
            if !seg.has_tournament_hashes()
                || (hdr.format_mask != 0
                    && (hdr.format_mask & (1u32 << (GameFormat::MysteryBounty as u32))) == 0)
            {
                continue;
            }
            let _ = seg_idx;
            for (li, h) in seg.hands().iter().enumerate() {
                if has_tombstones && self.tombstoned_uploads.contains(&h.upload_id) {
                    continue;
                }
                if h.format == GameFormat::MysteryBounty as u8
                    && (h.flags & hand_flags::HAS_BOUNTY_ELIM) != 0
                {
                    let th = seg.tournament_hash(li as u32);
                    if th != 0 {
                        bounty_elim_tourneys.insert((h.room_id, th));
                    }
                }
            }
        }
        if !bounty_elim_tourneys.is_empty() {
            let mut pos_by_seg: HashMap<usize, usize> =
                pending.iter().enumerate().map(|(i, &(s, _, _))| (s, i)).collect();
            for (seg_idx, seg) in self.segments.iter().enumerate() {
                let hdr = seg.header();
                if has_tombstones && hdr.upload_id != 0 && self.tombstoned_uploads.contains(&hdr.upload_id) {
                    continue;
                }
                if !seg.has_tournament_hashes()
                    || (!pos_by_seg.contains_key(&seg_idx)
                        && hdr.format_mask != 0
                        && (hdr.format_mask & (1u32 << (GameFormat::Mtt as u32))) == 0)
                {
                    continue;
                }
                let already_idx: HashMap<u32, usize> = pos_by_seg
                    .get(&seg_idx)
                    .map(|&pi| {
                        pending[pi]
                            .2
                            .iter()
                            .enumerate()
                            .map(|(di, d)| (d.0, di))
                            .collect()
                    })
                    .unwrap_or_default();
                let mut extra: Vec<HeaderBackfillDelta> = Vec::new();
                for (li, h) in seg.hands().iter().enumerate() {
                    if has_tombstones && self.tombstoned_uploads.contains(&h.upload_id) {
                        continue;
                    }
                    let li_u32 = li as u32;
                    let th = seg.tournament_hash(li_u32);
                    if th == 0 || !bounty_elim_tourneys.contains(&(h.room_id, th)) {
                        continue;
                    }
                    if let Some(&di) = already_idx.get(&li_u32) {
                        if let Some(&pi) = pos_by_seg.get(&seg_idx) {
                            let d = &mut pending[pi].2[di];
                            if d.1 == GameFormat::Mtt as u8 && (d.5 & hand_flags::HAS_PKO) == 0 {
                                d.1 = GameFormat::MysteryBounty as u8;
                                d.5 |= hand_flags::HAS_PKO;
                            }
                        }
                    } else if h.format == GameFormat::Mtt as u8
                        && (h.flags & hand_flags::HAS_PKO) == 0
                    {
                        extra.push((
                            li_u32,
                            GameFormat::MysteryBounty as u8,
                            h.buyin_cents,
                            h.bounty_pool_cents,
                            h.buyin_currency,
                            h.flags | hand_flags::HAS_PKO,
                        ));
                    }
                }
                if !extra.is_empty() {
                    if let Some(&pi) = pos_by_seg.get(&seg_idx) {
                        pending[pi].2.extend(extra);
                    } else {
                        let pi = pending.len();
                        pending.push((seg_idx, hdr.segment_id, extra));
                        pos_by_seg.insert(seg_idx, pi);
                    }
                }
            }
        }

        Ok(PreparedHeaderBackfill {
            expected_sig,
            expected_segments_len,
            segments_scanned: pending.len(),
            hands_not_reclassifiable: not_reclassifiable.load(Ordering::Relaxed),
            pending,
        })
    }

    /// Phase 2 of two-phase header backfill: verifies database snapshot integrity and atomically
    /// writes modified segment headers under `&mut self` (write lock).
    pub fn commit_header_backfill(
        &mut self,
        prepared: PreparedHeaderBackfill,
    ) -> Result<HeaderBackfillReport> {
        self.require_writable()?;
        if self.segments.len() != prepared.expected_segments_len
            || self.db_snapshot_sig() != prepared.expected_sig
        {
            return Err(StorageError::Busy(
                "database segments changed while preparing header backfill".to_string(),
            ));
        }
        for &(seg_idx, seg_id, _) in &prepared.pending {
            if self
                .segments
                .get(seg_idx)
                .is_none_or(|s| s.header().segment_id != seg_id)
            {
                return Err(StorageError::Busy(
                    "segment layout changed before committing header backfill".to_string(),
                ));
            }
        }

        let mut report = HeaderBackfillReport {
            segments_scanned: prepared.segments_scanned,
            hands_not_reclassifiable: prepared.hands_not_reclassifiable,
            ..HeaderBackfillReport::default()
        };
        for (seg_idx, _seg_id, deltas) in prepared.pending {
            if deltas.is_empty() {
                continue;
            }

            let mut new_hands: Vec<HandRec> = self.segments[seg_idx].hands().to_vec();
            let updated_len = deltas.len() as u64;
            for (local_idx, fmt, bi, bp, cur, flg) in deltas {
                if let Some(slot) = new_hands.get_mut(local_idx as usize) {
                    slot.format = fmt;
                    slot.buyin_cents = bi;
                    slot.bounty_pool_cents = bp;
                    slot.buyin_currency = cur;
                    slot.flags = flg;
                }
            }

            let mut new_hdr = *self.segments[seg_idx].header();
            let mut fmask = 0u32;
            for h in &new_hands {
                if h.format < 32 {
                    fmask |= 1u32 << (h.format as u32);
                }
            }
            new_hdr.format_mask = fmask;
            self.rewrite_segment_hands_and_header(seg_idx, &new_hands, new_hdr)?;
            report.segments_written += 1;
            report.hands_updated = report.hands_updated.saturating_add(updated_len);
        }

        if report.segments_written > 0
            || self.manifest.header_backfill_version < CURRENT_HEADER_BACKFILL_VERSION
        {
            if report.segments_written > 0 {
                self.manifest.header_migration_epoch =
                    self.manifest.header_migration_epoch.saturating_add(1);
            }
            self.manifest.header_backfill_version = CURRENT_HEADER_BACKFILL_VERSION;
            self.manifest.updated_at = now_unix_secs();
            stamp_manifest_mutation(&self.root, &mut self.manifest);
            self.save_manifest()?;
            if report.segments_written > 0 {
                self.invalidate_disk_bytes_cache();
                self.invalidate_player_room_caches();
            }
        }
        Ok(report)
    }

    pub fn needs_tournament_hashes_backfill(&self) -> bool {
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        self.segments.iter().any(|seg| {
            let hdr = seg.header();
            hdr.n_hands > 0
                && !(has_tombstones
                    && hdr.upload_id != 0
                    && self.tombstoned_uploads.contains(&hdr.upload_id))
                && !seg.has_tournament_hashes()
                && seg.has_raw_text()
        })
    }

    pub fn backfill_hand_headers_with_source<F>(
        &mut self,
        reclassify: F,
    ) -> Result<HeaderBackfillReport>
    where
        F: Fn(Room, Option<&str>, &str, &HandRec) -> Option<(u8, i32, i32, u8, u32)> + Sync,
    {
        if self.needs_tournament_hashes_backfill() {
            let _ = self.backfill_tournament_hashes()?;
        }
        let prepared = self.scan_header_backfill_deltas(reclassify)?;
        self.commit_header_backfill(prepared)
    }

    /// Enrich existing `.pddb` segment `HandRec` headers in place from stored `tournament_summaries`
    /// (`buyin_cents`, `buyin_currency`, `HAND_FLAG_BUYIN_KNOWN`, and `Mtt -> BlastSpin` promotion).
    /// Safe on Windows: drops each modified segment's mmap handles before atomic rename.
    pub fn apply_tournament_summaries_to_segments(
        &mut self,
        summaries: &[TournamentSummaryRecord],
    ) -> Result<usize> {
        self.require_writable()?;
        if summaries.is_empty() {
            return Ok(0);
        }
        let mut by_key: HashMap<(u8, u64), &TournamentSummaryRecord> =
            HashMap::with_capacity(summaries.len());
        let mut room_mask_target: u32 = 0;
        for s in summaries {
            if s.tournament_hash != 0 {
                by_key.insert((s.room_id, s.tournament_hash), s);
                if s.room_id < 32 {
                    room_mask_target |= 1u32 << (s.room_id as u32);
                }
            }
        }
        if by_key.is_empty() {
            return Ok(0);
        }

        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let mut total_hands_updated = 0usize;
        let mut any_seg_written = false;

        for seg_idx in 0..self.segments.len() {
            let (upload_id, n_hands, format_mask, room_mask, has_thashes) = {
                let seg = &self.segments[seg_idx];
                let hdr = seg.header();
                (
                    hdr.upload_id,
                    hdr.n_hands,
                    hdr.format_mask,
                    hdr.room_mask,
                    seg.has_tournament_hashes(),
                )
            };
            if n_hands == 0 || !has_thashes {
                continue;
            }
            if has_tombstones
                && upload_id != 0
                && self.tombstoned_uploads.contains(&upload_id)
            {
                continue;
            }
            if format_mask != 0 && (format_mask & TOURNEY_FORMAT_MASK) == 0 {
                continue;
            }
            if room_mask != 0 && (room_mask & room_mask_target) == 0 {
                continue;
            }

            let mut deltas: Vec<(u32, u8, i32, u8, u32)> = Vec::new();
            {
                let seg = &self.segments[seg_idx];
                let hands = seg.hands();
                for (li, h) in hands.iter().enumerate() {
                    let th = seg.tournament_hash(li as u32);
                    if th == 0 {
                        continue;
                    }
                    let Some(sum) = by_key.get(&(h.room_id, th)) else {
                        continue;
                    };
                    let mut new_fmt = h.format;
                    let mut new_flags = h.flags;
                    if h.format == GameFormat::Mtt as u8 {
                        if let Some(sf) = sum.format_code.map(GameFormat::from_u8) {
                            if matches!(
                                sf,
                                GameFormat::Pko
                                    | GameFormat::MysteryBounty
                                    | GameFormat::Satellite
                                    | GameFormat::Sng
                                    | GameFormat::BlastSpin
                                    | GameFormat::Flipout
                                    | GameFormat::RocketDash
                            ) || (sf == GameFormat::BattleRoyale
                                && h.room_id == Room::GGPoker as u8)
                            {
                                new_fmt = sf as u8;
                                if matches!(
                                    sf,
                                    GameFormat::Pko
                                        | GameFormat::MysteryBounty
                                        | GameFormat::BattleRoyale
                                ) {
                                    new_flags |= hand_flags::HAS_PKO;
                                }
                            }
                        }
                    }
                    let mut new_bi = h.buyin_cents;
                    let mut new_cur = h.buyin_currency;
                    if let Some(sbi) = sum.buyin_cents {
                        if sbi > 0
                            && (!h.buyin_is_known()
                                || h.buyin_cents != sbi as i32
                                || (sum.buyin_currency != 0 && h.buyin_currency != sum.buyin_currency))
                        {
                            new_bi = sbi as i32;
                            if sum.buyin_currency != 0 {
                                new_cur = sum.buyin_currency;
                            }
                            new_flags |= hand_flags::BUYIN_KNOWN;
                        }
                    }
                    if new_fmt != h.format
                        || new_bi != h.buyin_cents
                        || new_cur != h.buyin_currency
                        || new_flags != h.flags
                    {
                        deltas.push((li as u32, new_fmt, new_bi, new_cur, new_flags));
                    }
                }
            }

            if deltas.is_empty() {
                continue;
            }

            let mut new_hands: Vec<HandRec> = self.segments[seg_idx].hands().to_vec();
            let updated_len = deltas.len();
            for (li, fmt, bi, cur, flg) in deltas {
                if let Some(slot) = new_hands.get_mut(li as usize) {
                    slot.format = fmt;
                    slot.buyin_cents = bi;
                    slot.buyin_currency = cur;
                    slot.flags = flg;
                }
            }
            let mut new_hdr = *self.segments[seg_idx].header();
            let mut fmask = 0u32;
            for h in &new_hands {
                if h.format < 32 {
                    fmask |= 1u32 << (h.format as u32);
                }
            }
            new_hdr.format_mask = fmask;
            self.rewrite_segment_hands_and_header(seg_idx, &new_hands, new_hdr)?;
            any_seg_written = true;
            total_hands_updated += updated_len;
        }

        if any_seg_written {
            self.manifest.header_migration_epoch =
                self.manifest.header_migration_epoch.saturating_add(1);
            self.manifest.updated_at = now_unix_secs();
            stamp_manifest_mutation(&self.root, &mut self.manifest);
            self.save_manifest()?;
            self.invalidate_disk_bytes_cache();
            self.invalidate_player_room_caches();
        }
        Ok(total_hands_updated)
    }

    fn rewrite_segment_hands_and_header(
        &mut self,
        seg_idx: usize,
        new_hands: &[HandRec],
        new_hdr: SegmentHeader,
    ) -> Result<()> {
        let seg_id = new_hdr.segment_id;
        let seg_dir = self.segments[seg_idx].dir().to_path_buf();
        let prev_binding = self.segments[seg_idx].segment_binding();
        let prev_man_binding = self.manifest.segment_bindings.get(&seg_id).cloned();
        let room_hand_ids: Option<Vec<u64>> = self.segments[seg_idx]
            .checked_room_hand_ids_slice()?
            .map(|s| s.to_vec());

        let hands_tmp = seg_dir.join("hands.bin.tmp");
        let hdr_tmp = seg_dir.join("header.bin.tmp");
        let bind_tmp = seg_dir.join("segment_binding.bin.tmp");
        let mut write_binding = false;
        if prev_binding.is_some() || prev_man_binding.is_some() {
            let csr_semantic_hash = prev_binding
                .map(|b| b.csr_semantic_hash)
                .or_else(|| {
                    prev_man_binding
                        .as_ref()
                        .and_then(|mb| u64::from_str_radix(&mb.csr_semantic_hash, 16).ok())
                })
                .unwrap_or_else(|| {
                    segment::compute_csr_semantic_hash(self.segments[seg_idx].player_csr())
                });
            let (has_dict, dict_hash) = if let Some(b) = prev_binding {
                (
                    (b.flags & segment::SEGMENT_BINDING_FLAG_HAS_DICT) != 0,
                    b.dict_hash,
                )
            } else if let Some(ref mb) = prev_man_binding {
                if !mb.dict_hash.is_empty() {
                    if let Ok(dh) = u64::from_str_radix(&mb.dict_hash, 16) {
                        (true, dh)
                    } else {
                        (false, 0u64)
                    }
                } else {
                    (false, 0u64)
                }
            } else {
                (false, 0u64)
            };
            let (has_payload, ph_hash, ev_hash, pb_digest, raw_hash) = if let Some(b) = prev_binding {
                (
                    (b.flags & segment::SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES) != 0,
                    b.player_hands_logical_hash,
                    b.events_logical_hash,
                    b.player_blocks_digest,
                    b.raw_logical_hash,
                )
            } else if let Some(ref mb) = prev_man_binding {
                if !mb.player_hands_logical_hash.is_empty()
                    && !mb.events_logical_hash.is_empty()
                    && !mb.player_blocks_digest.is_empty()
                {
                    if let (Ok(ph), Ok(ev), Ok(pb)) = (
                        u64::from_str_radix(&mb.player_hands_logical_hash, 16),
                        u64::from_str_radix(&mb.events_logical_hash, 16),
                        u64::from_str_radix(&mb.player_blocks_digest, 16),
                    ) {
                        let rh = if mb.raw_logical_hash.is_empty() {
                            0
                        } else {
                            u64::from_str_radix(&mb.raw_logical_hash, 16).unwrap_or(0)
                        };
                        (true, ph, ev, pb, rh)
                    } else {
                        (false, 0, 0, 0, 0)
                    }
                } else {
                    (false, 0, 0, 0, 0)
                }
            } else {
                (false, 0, 0, 0, 0)
            };
            let (has_ev_zst, ev_zst_hash) = if let Some(b) = prev_binding {
                (
                    (b.flags & segment::SEGMENT_BINDING_FLAG_HAS_EVENTS_ZST_HASH) != 0,
                    b.events_zst_hash,
                )
            } else if let Some(ref mb) = prev_man_binding {
                if !mb.events_zst_hash.is_empty() {
                    if let Ok(ez) = u64::from_str_radix(&mb.events_zst_hash, 16) {
                        (true, ez)
                    } else {
                        (false, 0u64)
                    }
                } else {
                    (false, 0u64)
                }
            } else {
                (false, 0u64)
            };
            let flags = (if has_dict {
                segment::SEGMENT_BINDING_FLAG_HAS_DICT
            } else {
                0
            }) | (if has_payload {
                segment::SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES
            } else {
                0
            }) | (if has_ev_zst {
                segment::SEGMENT_BINDING_FLAG_HAS_EVENTS_ZST_HASH
            } else {
                0
            });
            let new_binding = segment::SegmentBinding {
                segment_id: seg_id,
                flags,
                header_hash: segment::compute_header_hash(&new_hdr),
                csr_semantic_hash,
                dict_hash,
                hands_hash: segment::compute_hands_full_hash(
                    new_hands,
                    room_hand_ids.as_deref(),
                ),
                player_hands_logical_hash: ph_hash,
                events_logical_hash: ev_hash,
                player_blocks_digest: pb_digest,
                raw_logical_hash: raw_hash,
                events_zst_hash: ev_zst_hash,
            };
            segment::write_segment_binding_file(&bind_tmp, &new_binding)?;
            write_binding = true;
        }
        {
            let mut f = File::create(&hands_tmp)?;
            f.write_all(bytemuck::cast_slice(new_hands))?;
            f.sync_all()?;
        }
        {
            let mut f = File::create(&hdr_tmp)?;
            f.write_all(bytemuck::cast_slice(std::slice::from_ref(&new_hdr)))?;
            f.sync_all()?;
        }

        // Drop mmap handles on Windows BEFORE overwriting hands.bin / header.bin.
        let removed = self.segments.remove(seg_idx);
        drop(removed);

        let mut rename_res = Self::rename_with_retry(&hands_tmp, &seg_dir.join("hands.bin"))
            .and_then(|()| Self::rename_with_retry(&hdr_tmp, &seg_dir.join("header.bin")));
        if write_binding {
            rename_res = rename_res.and_then(|()| {
                Self::rename_with_retry(&bind_tmp, &seg_dir.join("segment_binding.bin"))
            });
        }
        if let Err(err) = rename_res {
            if let Ok(orig) = SegmentReader::open(&seg_dir) {
                self.segments.insert(seg_idx, orig);
            } else {
                self.rebuild_segment_idx_map();
            }
            return Err(err.into());
        }
        let reopened = match SegmentReader::open(&seg_dir) {
            Ok(r) => r,
            Err(err) => {
                self.rebuild_segment_idx_map();
                return Err(err);
            }
        };
        if write_binding {
            let binding_res = if let Some(prev) = self.manifest.segment_bindings.get(&seg_id) {
                let expected_acct = if prev.accounting_ext_hash.is_empty() {
                    None
                } else {
                    Some(
                        u64::from_str_radix(&prev.accounting_ext_hash, 16).map_err(|_| {
                            StorageError::Corrupt {
                                path: self.root.join("manifest.json"),
                                detail: format!(
                                    "malformed accounting_ext_hash {:?} for segment {seg_id}",
                                    prev.accounting_ext_hash
                                ),
                            }
                        })?,
                    )
                };
                ManifestSegmentBinding::from_reader_with_expected_acct(&reopened, expected_acct)
            } else {
                ManifestSegmentBinding::from_reader(&reopened)
            };
            match binding_res {
                Ok(mb) => {
                    self.manifest.segment_bindings.insert(seg_id, mb);
                }
                Err(err) => {
                    self.rebuild_segment_idx_map();
                    return Err(err);
                }
            }
        }
        self.segments.insert(seg_idx, reopened);
        self.rebuild_segment_idx_map();
        Ok(())
    }

    /// Deep integrity check for recovered/restored `.pddb` databases (both bound and legacy
    /// segments): validates segment/CSR/room parity, full `PDBIND02` logical payload hashes
    /// (`player_hands`, `events`, `hands`, `PDCSR003`), and cross-checks stored raw hand texts +
    /// explicit seat-to-name bindings against `meta.sqlite::players`.
    pub fn verify_restore_integrity(&self) -> Result<RestoreVerifyReport> {
        let mut errors: Vec<String> = Vec::new();
        let mut raw_name_mismatches: Vec<String> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        let mut segments_checked = 0usize;
        let mut bound_segments = 0usize;
        let mut legacy_unbound_segments = 0usize;
        let mut raw_samples_checked = 0usize;
        let mut segments_without_raw = 0usize;

        if let Err(e) = self.warm_player_rooms_lookup() {
            errors.push(format!("warm_player_rooms_lookup failed: {e}"));
        }
        let pid_names: HashMap<u64, String> = match self.meta.load_all_players() {
            Ok(rows) => rows.into_iter().map(|p| (p.player_id, p.name)).collect(),
            Err(e) => {
                errors.push(format!("load_all_players failed: {e}"));
                HashMap::new()
            }
        };
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        let on_disk_dedup = self.dedup.on_disk_entry_count();
        if let Some(committed) = self.manifest.dedup_committed_count {
            if on_disk_dedup != committed {
                errors.push(format!(
                    "dedup.idx count mismatch: on_disk={on_disk_dedup}, manifest dedup_committed_count={committed}"
                ));
            }
        }
        let any_live_hands = self.segments.iter().any(|s| {
            let hdr = s.header();
            !(has_tombstones
                && hdr.upload_id != 0
                && self.tombstoned_uploads.contains(&hdr.upload_id))
                && s.hands()
                    .iter()
                    .any(|h| !has_tombstones || !self.tombstoned_uploads.contains(&h.upload_id))
        });
        if any_live_hands && on_disk_dedup == 0 {
            errors.push("dedup.idx has 0 entries despite live hands in active segments".into());
        }
        if let Some(ov_committed) = self.manifest.overlay_committed_count {
            let on_disk_ov = self.dedup.on_disk_overlay_count();
            if on_disk_ov != ov_committed {
                errors.push(format!(
                    "card_overlay.log count mismatch: on_disk={on_disk_ov}, manifest overlay_committed_count={ov_committed}"
                ));
            }
        }
        match self.meta.get_ev_overlay_committed_for_gen() {
            Ok(sqlite_ev_for_gen) => {
                if let Some(ev_ov_committed) =
                    effective_ev_overlay_committed_count(&self.manifest, sqlite_ev_for_gen)
                {
                    let on_disk_ev_ov = self.dedup.on_disk_ev_overlay_count();
                    if on_disk_ev_ov != ev_ov_committed {
                        errors.push(format!(
                            "ev_overlay.log count mismatch: on_disk={on_disk_ev_ov}, effective ev_overlay_committed_count={ev_ov_committed}"
                        ));
                    }
                }
            }
            Err(e) => {
                errors.push(format!("failed to read SQLite EV overlay committed count: {e}"));
            }
        }

        fn strip_seat_stack_suffix(raw_rest: &str) -> &str {
            let mut s = raw_rest.trim();
            if s.as_bytes().len() >= 15
                && s.as_bytes()[s.len() - 15..].eq_ignore_ascii_case(b" is sitting out")
            {
                s = s[..s.len() - 15].trim_end();
            }
            if s.ends_with(')') {
                if let Some(open) = s.rfind('(') {
                    let inside = s[open + 1..s.len() - 1].trim();
                    let lower_in = inside.to_ascii_lowercase();
                    let first_ch = inside.chars().next();
                    let looks_like_stack = lower_in.contains("in chips")
                        || lower_in.contains("bounty")
                        || first_ch.is_some_and(|c| {
                            c.is_ascii_digit() || matches!(c, '$' | '€' | '£' | '¥' | '₹' | '₽' | '₮')
                        });
                    if looks_like_stack {
                        return s[..open].trim();
                    }
                }
            }
            s
        }

        fn parse_xml_attr<'a>(line: &'a str, key: &str) -> Option<&'a str> {
            let mut pat = String::with_capacity(key.len() + 3);
            pat.push(' ');
            pat.push_str(key);
            pat.push_str("=\"");
            let idx = line.find(&pat)?;
            let rest = &line[idx + pat.len()..];
            let end = rest.find('"')?;
            Some(&rest[..end])
        }

        fn extract_raw_seat_name_map(raw: &str) -> HashMap<u8, String> {
            let mut map = HashMap::new();
            let mut saw_xml = false;
            for line in raw.lines() {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                if t.starts_with("*** SUMMARY") || t.starts_with("*** HOLE CARDS") || t.starts_with("** Dealing") {
                    break;
                }
                if t.starts_with("<player ") {
                    saw_xml = true;
                    if let (Some(seat_s), Some(name_s)) = (parse_xml_attr(t, "seat"), parse_xml_attr(t, "name")) {
                        if let Ok(seat_no) = seat_s.trim().parse::<u8>() {
                            let unescaped = name_s
                                .replace("&amp;", "&")
                                .replace("&lt;", "<")
                                .replace("&gt;", ">")
                                .replace("&quot;", "\"")
                                .replace("&apos;", "'");
                            map.entry(seat_no).or_insert(unescaped);
                        }
                    }
                    continue;
                }
                if saw_xml && t.starts_with("<round ") {
                    break;
                }
                if t.as_bytes().len() > 6 && t.as_bytes()[..5].eq_ignore_ascii_case(b"Seat ") {
                    if let Some(colon) = t.find(':') {
                        if let Ok(seat_no) = t[5..colon].trim().parse::<u8>() {
                            let pname = strip_seat_stack_suffix(&t[colon + 1..]);
                            if !pname.is_empty() {
                                map.entry(seat_no).or_insert_with(|| pname.to_string());
                            }
                        }
                    }
                }
            }
            map
        }

        for seg in &self.segments {
            let hdr = seg.header();
            let seg_id = hdr.segment_id;
            segments_checked += 1;
            let sb = seg.segment_binding();
            let mb = self.manifest.segment_bindings.get(&seg_id);
            let has_full_payload_binding = sb
                .is_some_and(|b| (b.flags & segment::SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES) != 0)
                || mb.is_some_and(|m| {
                    !m.player_hands_logical_hash.is_empty()
                        && !m.events_logical_hash.is_empty()
                        && !m.player_blocks_digest.is_empty()
                });
            if has_full_payload_binding {
                bound_segments += 1;
            } else {
                legacy_unbound_segments += 1;
            }
            if has_tombstones && hdr.upload_id != 0 && self.tombstoned_uploads.contains(&hdr.upload_id)
            {
                continue;
            }
            if let Err(e) = self.validate_segment_all_player_rooms_and_recs(seg) {
                errors.push(format!("segment {seg_id}: {e}"));
                continue;
            }
            if let Err(e) = seg.ensure_events_binding_valid() {
                errors.push(format!("segment {seg_id}: {e}"));
                continue;
            }
            if has_full_payload_binding {
                match seg.compute_actual_player_hands_logical_hash() {
                    Ok(actual_ph) => {
                        if let Some(b) = sb {
                            if (b.flags & segment::SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES) != 0
                                && actual_ph != b.player_hands_logical_hash
                            {
                                errors.push(format!(
                                    "segment {seg_id}: player_hands_logical_hash mismatch vs segment_binding.bin"
                                ));
                                continue;
                            }
                        }
                        if let Some(m) = mb {
                            if !m.player_hands_logical_hash.is_empty()
                                && format!("{actual_ph:016x}") != m.player_hands_logical_hash
                            {
                                errors.push(format!(
                                    "segment {seg_id}: player_hands_logical_hash mismatch vs manifest.json"
                                ));
                                continue;
                            }
                        }
                    }
                    Err(e) => {
                        errors.push(format!("segment {seg_id}: player_hands payload hash failed: {e}"));
                        continue;
                    }
                }
                match seg.compute_actual_events_logical_hash() {
                    Ok(actual_ev) => {
                        if let Some(b) = sb {
                            if (b.flags & segment::SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES) != 0
                                && actual_ev != b.events_logical_hash
                            {
                                errors.push(format!(
                                    "segment {seg_id}: events_logical_hash mismatch vs segment_binding.bin"
                                ));
                                continue;
                            }
                        }
                        if let Some(m) = mb {
                            if !m.events_logical_hash.is_empty()
                                && format!("{actual_ev:016x}") != m.events_logical_hash
                            {
                                errors.push(format!(
                                    "segment {seg_id}: events_logical_hash mismatch vs manifest.json"
                                ));
                                continue;
                            }
                        }
                    }
                    Err(e) => {
                        errors.push(format!("segment {seg_id}: events payload hash failed: {e}"));
                        continue;
                    }
                }
                match seg.compute_actual_raw_logical_hash() {
                    Ok(actual_raw) => {
                        if let Some(b) = sb {
                            if (b.flags & segment::SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES) != 0
                                && actual_raw != b.raw_logical_hash
                            {
                                errors.push(format!(
                                    "segment {seg_id}: raw_logical_hash mismatch vs segment_binding.bin"
                                ));
                                continue;
                            }
                        }
                        if let Some(m) = mb {
                            if !m.raw_logical_hash.is_empty()
                                && format!("{actual_raw:016x}") != m.raw_logical_hash
                            {
                                errors.push(format!(
                                    "segment {seg_id}: raw_logical_hash mismatch vs manifest.json"
                                ));
                                continue;
                            }
                        }
                    }
                    Err(e) => {
                        errors.push(format!("segment {seg_id}: raw payload hash failed: {e}"));
                        continue;
                    }
                }
            }
            if !seg.has_raw_text() {
                segments_without_raw += 1;
                continue;
            }
            let hands = seg.hands();
            if hands.is_empty() {
                continue;
            }
            let live_idxs: Vec<usize> = (0..hands.len())
                .filter(|&i| !has_tombstones || !self.tombstoned_uploads.contains(&hands[i].upload_id))
                .collect();
            if live_idxs.is_empty() {
                continue;
            }
            let mut sample_idxs: Vec<usize> = if live_idxs.len() <= 128 {
                live_idxs
            } else {
                let mut picked = Vec::with_capacity(64);
                let n_live = live_idxs.len();
                for k in 0..64usize {
                    let pos = (k * (n_live - 1)) / 63;
                    let idx = live_idxs[pos];
                    if !picked.contains(&idx) {
                        picked.push(idx);
                    }
                }
                let mid_idx = live_idxs[n_live / 2];
                if !picked.contains(&mid_idx) {
                    picked.push(mid_idx);
                }
                picked
            };
            sample_idxs.sort_unstable();
            sample_idxs.dedup();
            for h_idx in sample_idxs {
                let local_u32 = h_idx as u32;
                let hand = &hands[h_idx];
                let raw = match seg.read_raw_hand(local_u32) {
                    Ok(r) => r,
                    Err(e) => {
                        errors.push(format!(
                            "segment {seg_id} hand_uid {}: raw read failed: {e}",
                            hand.hand_uid
                        ));
                        continue;
                    }
                };
                if raw.trim().is_empty() {
                    continue;
                }
                let raw_lower = raw.to_lowercase();
                if !raw_lower.contains("seat ") && !raw_lower.contains("<player ") {
                    continue;
                }
                let seat_map = extract_raw_seat_name_map(&raw);
                let players = match seg.try_hand_players(local_u32) {
                    Ok(ps) => ps,
                    Err(e) => {
                        errors.push(format!(
                            "segment {seg_id} hand_uid {}: player read failed: {e}",
                            hand.hand_uid
                        ));
                        continue;
                    }
                };
                raw_samples_checked += 1;
                for p in players {
                    let Some(name) = pid_names.get(&p.player_id) else {
                        raw_name_mismatches.push(format!(
                            "segment {seg_id} hand_uid {}: unknown player_id {}",
                            hand.hand_uid, p.player_id
                        ));
                        continue;
                    };
                    let trimmed = name.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("Hero") {
                        continue;
                    }
                    if let Some(raw_seat_name) = seat_map.get(&p.seat_no) {
                        if !raw_seat_name.eq_ignore_ascii_case("Hero")
                            && !raw_seat_name.eq_ignore_ascii_case(trimmed)
                        {
                            raw_name_mismatches.push(format!(
                                "segment {seg_id} hand_uid {} seat {}: raw player '{}' != dictionary player '{}' (id={})",
                                hand.hand_uid, p.seat_no, raw_seat_name, trimmed, p.player_id
                            ));
                        }
                    } else if !raw_lower.contains(&trimmed.to_lowercase()) {
                        raw_name_mismatches.push(format!(
                            "segment {seg_id} hand_uid {}: dictionary player '{}' (id={}) absent from raw hand text",
                            hand.hand_uid, trimmed, p.player_id
                        ));
                    }
                }
            }
        }

        if legacy_unbound_segments > 0 {
            warnings.push(format!(
                "{legacy_unbound_segments} segment(s) use legacy format without full PDBIND02 payload bindings; verification relied on CSR structural checks and available raw-text samples"
            ));
        }
        if segments_without_raw > 0 {
            warnings.push(format!(
                "{segments_without_raw} segment(s) lack stored raw hand text (store_raw_text=false)"
            ));
        }

        let ok = errors.is_empty() && raw_name_mismatches.is_empty();
        Ok(RestoreVerifyReport {
            ok,
            segments_checked,
            bound_segments,
            legacy_unbound_segments,
            raw_samples_checked,
            raw_name_mismatches,
            errors,
            warnings,
        })
    }

    #[inline]
    fn index_segment(&mut self, idx: usize) {
        let seg = &self.segments[idx];
        self.segment_idx_by_id.insert(seg.segment_id(), idx);
        if let Some(ends) = &mut self.segment_uid_ends {
            match seg.hand_uid_range() {
                Some((first, last)) if first <= last && ends.last().is_none_or(|&prev| prev < first) => {
                    ends.push(last);
                }
                _ => self.segment_uid_ends = None,
            }
        }
    }

    fn rebuild_segment_idx_map(&mut self) {
        self.segment_idx_by_id.clear();
        self.segment_idx_by_id.reserve(self.segments.len());
        let ends = self.segment_uid_ends.get_or_insert_with(Vec::new);
        ends.clear();
        ends.reserve(self.segments.len());
        for idx in 0..self.segments.len() {
            self.index_segment(idx);
        }
    }

    /// Rename a segment file with short retries for transient Windows antivirus/indexer locks.
    fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
        let mut last_err: Option<std::io::Error> = None;
        for delay_ms in [0u64, 15, 30, 60] {
            if delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            match fs::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
    }

    /// Fast cached/estimated on-disk database byte size (O(1) for huge 100M+ hand DBs,
    /// avoiding 60,000+ `stat` syscalls before starting an import).
    pub fn fast_disk_bytes(&self) -> u64 {
        let cached = self.cached_disk_bytes.load(Ordering::Relaxed);
        if cached != DISK_BYTES_UNSET {
            return cached;
        }
        let computed = if self.segments.len() > 64 {
            self.estimate_disk_bytes_fast()
        } else {
            dir_disk_bytes(&self.root).unwrap_or(0)
        };
        self.cached_disk_bytes.store(computed, Ordering::Relaxed);
        computed
    }

    fn invalidate_disk_bytes_cache(&mut self) {
        self.cached_disk_bytes
            .store(DISK_BYTES_UNSET, Ordering::Relaxed);
        self.live_counts.take();
        self.invalidate_lazy_research_caches();
    }

    fn update_live_counts_on_segment_append(&mut self, hdr: &SegmentHeader) {
        self.cached_disk_bytes
            .store(DISK_BYTES_UNSET, Ordering::Relaxed);
        let has_tombstones = !self.tombstoned_uploads.is_empty();
        if let Some(counts) = self.live_counts.get_mut() {
            if hdr.upload_id != 0 && self.tombstoned_uploads.contains(&hdr.upload_id) {
                counts.tombstoned_hands += hdr.n_hands;
                return;
            }
            if has_tombstones && hdr.upload_id == 0 {
                self.live_counts.take();
                return;
            }
            counts.live_hands += hdr.n_hands;
            counts.live_events += hdr.n_events;
            counts.live_player_hands += hdr.n_player_hands;
            if hdr.n_hands > 0 {
                counts.min_ts = Some(
                    counts
                        .min_ts
                        .map_or(hdr.min_timestamp_utc, |m| m.min(hdr.min_timestamp_utc)),
                );
                counts.max_ts = Some(
                    counts
                        .max_ts
                        .map_or(hdr.max_timestamp_utc, |m| m.max(hdr.max_timestamp_utc)),
                );
            }
            if !counts.all_segments_live && hdr.upload_id != 0 {
                counts.guaranteed_live_segments.insert(hdr.segment_id);
            }
        }
    }

    fn estimate_disk_bytes_fast(&self) -> u64 {
        let mut sum = sum_top_level_file_bytes(&self.root);
        let q_dir = self.root.join("quarantine");
        if q_dir.is_dir() {
            sum = sum.saturating_add(sum_top_level_file_bytes(&q_dir));
        }
        let mut unmapped_raw_segs: Vec<&SegmentReader> = Vec::new();
        for seg in &self.segments {
            sum = sum.saturating_add(seg.core_disk_bytes_no_io());
            if seg.has_raw_text() && !seg.is_raw_blocks_mapped() {
                unmapped_raw_segs.push(seg);
            }
        }
        if !unmapped_raw_segs.is_empty() {
            if unmapped_raw_segs.len() <= 256 {
                for seg in unmapped_raw_segs {
                    if let Ok(meta) = fs::metadata(seg.dir().join("raw_blocks.zst")) {
                        sum = sum.saturating_add(meta.len());
                    }
                }
            } else {
                let total_unmapped_hands: u64 =
                    unmapped_raw_segs.iter().map(|s| s.header().n_hands).sum();
                let n = unmapped_raw_segs.len();
                let sample_n = n.min(32);
                let mut sample_bytes = 0u64;
                let mut sample_hands = 0u64;
                for i in 0..sample_n {
                    let seg = unmapped_raw_segs[(i * n) / sample_n];
                    if let Ok(meta) = fs::metadata(seg.dir().join("raw_blocks.zst")) {
                        sample_bytes = sample_bytes.saturating_add(meta.len());
                        sample_hands = sample_hands.saturating_add(seg.header().n_hands);
                    }
                }
                if sample_hands > 0 {
                    let est = ((sample_bytes as u128) * (total_unmapped_hands as u128)
                        / (sample_hands as u128)) as u64;
                    sum = sum.saturating_add(est);
                }
            }
        }
        sum
    }

    /// Compute honest live database metrics (excluding tombstoned uploads from live totals).
    pub fn stats_summary(&self) -> Result<DbStatsSummary> {
        let counts = self.live_counts_snapshot();

        let unique_players = self.meta.count_live_players(counts.live_hands > 0)?;
        let (uploads_count, tombstoned_uploads_count) = self.meta.count_uploads()?;
        let quarantined_hands = self.meta.count_quarantine()?;
        let card_overlays_live = self.dedup.live_overlay_count(&self.tombstoned_uploads);
        let cached = self.cached_disk_bytes.load(Ordering::Relaxed);
        let disk_bytes = if cached != DISK_BYTES_UNSET {
            cached
        } else {
            let computed = if self.segments.len() > 64 {
                self.estimate_disk_bytes_fast()
            } else {
                dir_disk_bytes(&self.root).unwrap_or(0)
            };
            self.cached_disk_bytes.store(computed, Ordering::Relaxed);
            computed
        };

        Ok(DbStatsSummary {
            path: self.root.display().to_string(),
            format_version: self.manifest.format_version,
            active_segments: self.segments.len(),
            total_hands: counts.live_hands,
            tombstoned_hands: counts.tombstoned_hands,
            total_events: counts.live_events,
            total_player_hands: counts.live_player_hands,
            unique_players,
            uploads_count,
            tombstoned_uploads_count,
            quarantined_hands,
            card_overlays_live,
            min_timestamp_utc: counts.min_ts,
            max_timestamp_utc: counts.max_ts,
            disk_bytes,
        })
    }

    // -------------------------------------------------------------------------
    // Players, Uploads & Quarantine queries
    // -------------------------------------------------------------------------

    pub fn list_players(
        &self,
        room_filter: Option<Room>,
        query: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<PlayerInfo>> {
        self.meta
            .list_players(room_filter.map(|r| r as u8), query, limit, offset)
    }

    pub fn list_all_players_filtered(
        &self,
        room_filter: Option<Room>,
        query: Option<&str>,
    ) -> Result<Vec<PlayerInfo>> {
        self.meta
            .list_all_players_filtered(room_filter.map(|r| r as u8), query)
    }

    pub fn count_players(&self) -> Result<u64> {
        self.meta.count_players()
    }

    pub fn list_all_player_ids(&self) -> Result<Vec<u64>> {
        self.meta.list_all_player_ids()
    }

    /// O(log P) lookup of the highest assigned `player_id` without scanning all rows.
    pub fn max_player_id_fast(&self) -> u64 {
        let mut max_id = self.meta.max_player_id().unwrap_or(0);
        if let Some(cache) = self.player_cache.as_ref() {
            for map in cache.values() {
                for &pid in map.values() {
                    max_id = max_id.max(pid);
                }
            }
        }
        max_id
    }

    pub fn resolve_player_id(&self, room: Room, name: &str) -> Result<Option<u64>> {
        if let Some(m) = self.player_cache.as_ref().and_then(|c| c.get(&(room as u8))) {
            if let Some(&pid) = m.get(name) {
                return Ok(Some(pid));
            }
            let trimmed = name.trim();
            if trimmed != name {
                if let Some(&pid) = m.get(trimmed) {
                    return Ok(Some(pid));
                }
            }
        }
        self.meta.resolve_player_id(room as u8, name)
    }

    pub fn resolve_players_by_exact_name(&self, name: &str) -> Result<Vec<(u64, u8, String)>> {
        self.meta.resolve_players_by_exact_name(name)
    }

    pub fn resolve_players_batch(
        &self,
        pairs: &[(u8, String)],
    ) -> Result<HashMap<(u8, String), u64>> {
        if pairs.is_empty() {
            return Ok(HashMap::new());
        }
        let mut out = HashMap::with_capacity(pairs.len());
        let mut misses = Vec::new();
        for (rid, raw_name) in pairs {
            let trimmed = raw_name.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            let cache_hit = self
                .player_cache
                .as_ref()
                .and_then(|c| c.get(rid))
                .and_then(|m| m.get(raw_name).or_else(|| m.get(trimmed)).copied());
            if let Some(pid) = cache_hit {
                out.insert((*rid, lower), pid);
            } else {
                misses.push((*rid, trimmed.to_string()));
            }
        }
        if !misses.is_empty() {
            out.extend(self.meta.resolve_players_batch(&misses)?);
        }
        Ok(out)
    }

    pub fn get_player(&self, player_id: u64) -> Result<Option<PlayerInfo>> {
        self.meta.get_player(player_id)
    }

    /// O(1) lookup of a single player's incremental summary stats from `meta.sqlite::player_summary`
    /// plus any deferred deltas from committed chunks still awaiting a flush.
    pub fn get_player_summary(&self, player_id: u64) -> Result<Option<PlayerSummaryRecord>> {
        let mut base = self.meta.get_player_summary(player_id)?;
        for handle in self.summary_uploads() {
            if let Some(d) = handle.pending_summary_deltas.get(&player_id) {
                if d.hands == 0 && d.net_bb_sum == 0.0 && d.ev_bb_sum == 0.0 {
                    continue;
                }
                let rec = base.get_or_insert(PlayerSummaryRecord {
                    player_id,
                    ..Default::default()
                });
                rec.hands = (rec.hands as i64 + d.hands).max(0) as u64;
                rec.vpip_opps = (rec.vpip_opps as i64 + d.vpip_opps).max(0) as u64;
                rec.vpip_count = (rec.vpip_count as i64 + d.vpip_count).max(0) as u64;
                rec.pfr_count = (rec.pfr_count as i64 + d.pfr_count).max(0) as u64;
                rec.three_bet_opps = (rec.three_bet_opps as i64 + d.three_bet_opps).max(0) as u64;
                rec.three_bet_count = (rec.three_bet_count as i64 + d.three_bet_count).max(0) as u64;
                rec.saw_flop_count = (rec.saw_flop_count as i64 + d.saw_flop_count).max(0) as u64;
                rec.wtsd_count = (rec.wtsd_count as i64 + d.wtsd_count).max(0) as u64;
                rec.wwsf_count = (rec.wwsf_count as i64 + d.wwsf_count).max(0) as u64;
                rec.won_sd_count = (rec.won_sd_count as i64 + d.won_sd_count).max(0) as u64;
                rec.net_bb_sum += d.net_bb_sum;
                rec.ev_bb_sum += d.ev_bb_sum;
            }
        }
        for handle in self.summary_uploads() {
            if let Some(by_hand) = handle.pending_ev_deltas.get(&player_id) {
                if let Some(rec) = base.as_mut().filter(|r| r.hands > 0) {
                    for ev_d in by_hand.values() {
                        rec.net_bb_sum += ev_d.net_bb_sum;
                        rec.ev_bb_sum += ev_d.ev_bb_sum;
                    }
                }
            }
        }
        Ok(base.filter(|r| r.hands > 0))
    }

    /// Batch lookup of cached summary stats across many `player_id`s, merging in-flight upload deltas.
    pub fn get_player_summaries_batch(
        &self,
        player_ids: &[u64],
    ) -> Result<HashMap<u64, PlayerSummaryRecord>> {
        let mut map = self.meta.get_player_summaries_batch(player_ids)?;
        if self
            .summary_uploads()
            .any(|h| !h.pending_summary_deltas.is_empty() || !h.pending_ev_deltas.is_empty())
        {
            let req_set: HashSet<u64> = player_ids.iter().copied().collect();
            for handle in self.summary_uploads() {
                let mut apply = |pid, d: &PlayerSummaryDelta| {
                    if d.hands == 0 && d.net_bb_sum == 0.0 && d.ev_bb_sum == 0.0 {
                        return;
                    }
                    let rec = map.entry(pid).or_insert(PlayerSummaryRecord {
                        player_id: pid,
                        ..Default::default()
                    });
                    rec.hands = (rec.hands as i64 + d.hands).max(0) as u64;
                    rec.vpip_opps = (rec.vpip_opps as i64 + d.vpip_opps).max(0) as u64;
                    rec.vpip_count = (rec.vpip_count as i64 + d.vpip_count).max(0) as u64;
                    rec.pfr_count = (rec.pfr_count as i64 + d.pfr_count).max(0) as u64;
                    rec.three_bet_opps = (rec.three_bet_opps as i64 + d.three_bet_opps).max(0) as u64;
                    rec.three_bet_count = (rec.three_bet_count as i64 + d.three_bet_count).max(0) as u64;
                    rec.saw_flop_count = (rec.saw_flop_count as i64 + d.saw_flop_count).max(0) as u64;
                    rec.wtsd_count = (rec.wtsd_count as i64 + d.wtsd_count).max(0) as u64;
                    rec.wwsf_count = (rec.wwsf_count as i64 + d.wwsf_count).max(0) as u64;
                    rec.won_sd_count = (rec.won_sd_count as i64 + d.won_sd_count).max(0) as u64;
                    rec.net_bb_sum += d.net_bb_sum;
                    rec.ev_bb_sum += d.ev_bb_sum;
                };
                // Intersect on the smaller side. A short selection during a large
                // import must not rescan every pending player for each batch.
                let pending = &handle.pending_summary_deltas;
                if req_set.len() < pending.len() {
                    for &pid in &req_set {
                        if let Some(d) = pending.get(&pid) {
                            apply(pid, d);
                        }
                    }
                } else {
                    for (&pid, d) in pending {
                        if req_set.contains(&pid) {
                            apply(pid, d);
                        }
                    }
                }
            }
            for handle in self.summary_uploads() {
                let pending_ev = &handle.pending_ev_deltas;
                if pending_ev.is_empty() {
                    continue;
                }
                if req_set.len() < pending_ev.len() {
                    for &pid in &req_set {
                        if let Some(by_hand) = pending_ev.get(&pid) {
                            if let Some(rec) = map.get_mut(&pid).filter(|r| r.hands > 0) {
                                for ev_d in by_hand.values() {
                                    rec.net_bb_sum += ev_d.net_bb_sum;
                                    rec.ev_bb_sum += ev_d.ev_bb_sum;
                                }
                            }
                        }
                    }
                } else {
                    for (&pid, by_hand) in pending_ev {
                        if req_set.contains(&pid) {
                            if let Some(rec) = map.get_mut(&pid).filter(|r| r.hands > 0) {
                                for ev_d in by_hand.values() {
                                    rec.net_bb_sum += ev_d.net_bb_sum;
                                    rec.ev_bb_sum += ev_d.ev_bb_sum;
                                }
                            }
                        }
                    }
                }
            }
            map.retain(|_, r| r.hands > 0);
        }
        Ok(map)
    }

    /// Read all rows from `meta.sqlite::player_summary` (no `JOIN`, no truncation), plus active deltas.
    pub fn list_all_player_summaries_raw(&self) -> Result<Vec<PlayerSummaryRecord>> {
        let mut rows = self.meta.list_all_player_summaries_raw()?;
        if self
            .summary_uploads()
            .any(|h| !h.pending_summary_deltas.is_empty() || !h.pending_ev_deltas.is_empty())
        {
            let mut by_pid: HashMap<u64, PlayerSummaryRecord> = rows
                .into_iter()
                .map(|r| (r.player_id, r))
                .collect();
            for handle in self.summary_uploads() {
                for (&pid, d) in &handle.pending_summary_deltas {
                    if d.hands == 0 && d.net_bb_sum == 0.0 && d.ev_bb_sum == 0.0 {
                        continue;
                    }
                    let rec = by_pid.entry(pid).or_insert(PlayerSummaryRecord {
                        player_id: pid,
                        ..Default::default()
                    });
                    rec.hands = (rec.hands as i64 + d.hands).max(0) as u64;
                    rec.vpip_opps = (rec.vpip_opps as i64 + d.vpip_opps).max(0) as u64;
                    rec.vpip_count = (rec.vpip_count as i64 + d.vpip_count).max(0) as u64;
                    rec.pfr_count = (rec.pfr_count as i64 + d.pfr_count).max(0) as u64;
                    rec.three_bet_opps = (rec.three_bet_opps as i64 + d.three_bet_opps).max(0) as u64;
                    rec.three_bet_count = (rec.three_bet_count as i64 + d.three_bet_count).max(0) as u64;
                    rec.saw_flop_count = (rec.saw_flop_count as i64 + d.saw_flop_count).max(0) as u64;
                    rec.wtsd_count = (rec.wtsd_count as i64 + d.wtsd_count).max(0) as u64;
                    rec.wwsf_count = (rec.wwsf_count as i64 + d.wwsf_count).max(0) as u64;
                    rec.won_sd_count = (rec.won_sd_count as i64 + d.won_sd_count).max(0) as u64;
                    rec.net_bb_sum += d.net_bb_sum;
                    rec.ev_bb_sum += d.ev_bb_sum;
                }
            }
            for handle in self.summary_uploads() {
                for (&pid, by_hand) in &handle.pending_ev_deltas {
                    if let Some(rec) = by_pid.get_mut(&pid).filter(|r| r.hands > 0) {
                        for ev_d in by_hand.values() {
                            rec.net_bb_sum += ev_d.net_bb_sum;
                            rec.ev_bb_sum += ev_d.ev_bb_sum;
                        }
                    }
                }
            }
            rows = by_pid.into_values().filter(|r| r.hands > 0).collect();
        }
        Ok(rows)
    }

    /// Return all `player_id`s in `player_summary` meeting `min_hands` (no `JOIN`, no truncation).
    pub fn list_player_ids_by_min_hands(&self, min_hands: u64) -> Result<Vec<u64>> {
        if !self.summary_uploads().any(|h| !h.pending_summary_deltas.is_empty()) {
            return self.meta.list_player_ids_by_min_hands(min_hands);
        }
        Ok(self
            .list_all_player_summaries_raw()?
            .into_iter()
            .filter(|r| r.hands >= min_hands)
            .map(|r| r.player_id)
            .collect())
    }

    /// Fast indexed query & sort over `meta.sqlite::player_summary` (< 5 ms on 100,000+ players).
    pub fn query_player_summaries(&self, query: &PlayerSummaryQuery<'_>) -> Result<PlayerSummaryPage> {
        self.meta.query_player_summaries(query)
    }

    /// Total number of players with cached rows in `meta.sqlite::player_summary`.
    pub fn count_player_summaries(&self) -> Result<u64> {
        self.meta.count_player_summaries()
    }

    /// Fail closed if any `meta.sqlite::player_summary` row references a missing `players` row.
    pub fn check_no_orphan_player_summaries(&self) -> Result<()> {
        self.meta.check_no_orphan_player_summaries()
    }

    pub fn list_uploads(&self) -> Result<Vec<UploadRecord>> {
        self.meta.list_uploads()
    }

    pub fn get_upload(&self, upload_id: u32) -> Result<Option<UploadRecord>> {
        self.meta.get_upload(upload_id)
    }

    pub fn count_quarantine(&self) -> Result<u64> {
        self.meta.count_quarantine()
    }

    pub fn list_quarantine(
        &self,
        upload_id: Option<u32>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<QuarantineRecord>> {
        self.meta.list_quarantine(upload_id, limit, offset)
    }

    // -------------------------------------------------------------------------
    // Aliases CRUD
    // -------------------------------------------------------------------------

    pub fn create_alias(&mut self, name: &str, members_json: &str) -> Result<AliasRecord> {
        self.require_writable()?;
        self.meta.create_alias(name, members_json)
    }

    pub fn get_alias(&self, alias_id: i64) -> Result<Option<AliasRecord>> {
        self.meta.get_alias(alias_id)
    }

    pub fn get_alias_by_name(&self, name: &str) -> Result<Option<AliasRecord>> {
        self.meta.get_alias_by_name(name)
    }

    pub fn list_aliases(&self) -> Result<Vec<AliasRecord>> {
        self.meta.list_aliases()
    }

    pub fn update_alias(&mut self, alias_id: i64, name: &str, members_json: &str) -> Result<bool> {
        self.require_writable()?;
        self.meta.update_alias(alias_id, name, members_json)
    }

    pub fn delete_alias(&mut self, alias_id: i64) -> Result<bool> {
        self.require_writable()?;
        self.meta.delete_alias(alias_id)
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
        self.require_writable()?;
        self.meta
            .create_cohort(name, mode, rule_json, membership_hash, members_json)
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
        self.require_writable()?;
        self.meta
            .create_cohort_in_folder(name, mode, rule_json, membership_hash, members_json, folder)
    }

    pub fn get_cohort(&self, cohort_id: i64) -> Result<Option<CohortRecord>> {
        self.meta.get_cohort(cohort_id)
    }

    pub fn get_cohort_by_name(&self, name: &str) -> Result<Option<CohortRecord>> {
        self.meta.get_cohort_by_name(name)
    }

    pub fn list_cohorts(&self) -> Result<Vec<CohortRecord>> {
        self.meta.list_cohorts()
    }

    pub fn list_cohort_summaries(&self) -> Result<Vec<CohortSummaryRecord>> {
        self.meta.list_cohort_summaries()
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
        self.require_writable()?;
        self.meta
            .update_cohort(cohort_id, name, mode, rule_json, membership_hash, members_json)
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
        self.require_writable()?;
        self.meta.update_cohort_in_folder(
            cohort_id,
            name,
            mode,
            rule_json,
            membership_hash,
            members_json,
            folder,
        )
    }

    pub fn delete_cohort(&mut self, cohort_id: i64) -> Result<bool> {
        self.require_writable()?;
        self.meta.delete_cohort(cohort_id)
    }

    pub fn delete_cohorts_batch(&mut self, cohort_ids: &[i64]) -> Result<usize> {
        self.require_writable()?;
        self.meta.delete_cohorts_batch(cohort_ids)
    }

    pub fn set_cohorts_folder_batch(&mut self, cohort_ids: &[i64], folder: &str) -> Result<usize> {
        self.require_writable()?;
        self.meta.set_cohorts_folder_batch(cohort_ids, folder)
    }

    pub fn list_cohort_folders(&self) -> Result<Vec<String>> {
        self.meta.list_cohort_folders()
    }

    pub fn create_cohort_folder(&self, folder: &str) -> Result<Vec<String>> {
        self.require_writable()?;
        self.meta.create_cohort_folder(folder)
    }

    pub fn rename_cohort_folder(&self, old_folder: &str, new_folder: &str) -> Result<Vec<String>> {
        self.require_writable()?;
        self.meta.rename_cohort_folder(old_folder, new_folder)
    }

    pub fn delete_cohort_folder(&self, folder: &str) -> Result<Vec<String>> {
        self.require_writable()?;
        self.meta.delete_cohort_folder(folder)
    }

    // -------------------------------------------------------------------------
    // Player Marks CRUD
    // -------------------------------------------------------------------------

    pub fn upsert_player_mark(
        &mut self,
        room: Room,
        player_name: &str,
        mark: &str,
        note: &str,
    ) -> Result<PlayerMarkRecord> {
        self.require_writable()?;
        self.meta
            .upsert_player_mark(room as u8, player_name, mark, note)
    }

    pub fn get_player_mark(
        &self,
        room: Room,
        player_name: &str,
    ) -> Result<Option<PlayerMarkRecord>> {
        self.meta.get_player_mark(room as u8, player_name)
    }

    pub fn list_player_marks(&self, room: Option<Room>) -> Result<Vec<PlayerMarkRecord>> {
        self.meta.list_player_marks(room.map(|r| r as u8))
    }

    pub fn player_mark_ci_fallback_allowed(&self, room_id: u8, name: &str) -> Result<bool> {
        self.meta.player_mark_ci_fallback_allowed(room_id, name)
    }

    pub fn get_player_marks_for_players(
        &self,
        pairs: &[(u8, String)],
    ) -> Result<Vec<PlayerMarkRecord>> {
        self.meta.get_player_marks_for_players(pairs)
    }

    pub fn delete_player_mark(&mut self, room: Room, player_name: &str) -> Result<bool> {
        self.require_writable()?;
        self.meta.delete_player_mark(room as u8, player_name)
    }

    // -------------------------------------------------------------------------
    // Hand Bookmarks (Starred Hands) & Folders CRUD
    // -------------------------------------------------------------------------

    pub fn list_hand_bookmark_folders(&self) -> Result<Vec<(HandBookmarkFolderRecord, usize)>> {
        self.meta.list_hand_bookmark_folders()
    }

    pub fn create_hand_bookmark_folder(
        &mut self,
        name: &str,
        color: &str,
    ) -> Result<HandBookmarkFolderRecord> {
        self.require_writable()?;
        self.meta.create_hand_bookmark_folder(name, color)
    }

    pub fn rename_hand_bookmark_folder(
        &mut self,
        folder_id: i64,
        name: &str,
        color: Option<&str>,
    ) -> Result<Option<HandBookmarkFolderRecord>> {
        self.require_writable()?;
        self.meta.rename_hand_bookmark_folder(folder_id, name, color)
    }

    pub fn delete_hand_bookmark_folder(&mut self, folder_id: i64) -> Result<bool> {
        self.require_writable()?;
        self.meta.delete_hand_bookmark_folder(folder_id)
    }

    pub fn move_hand_bookmarks_to_folder(
        &mut self,
        hand_uids: &[u64],
        folder_id: Option<i64>,
    ) -> Result<usize> {
        self.require_writable()?;
        self.meta.move_hand_bookmarks_to_folder(hand_uids, folder_id)
    }

    pub fn upsert_hand_bookmark(
        &mut self,
        hand_uid: u64,
        target_player_id: Option<u64>,
        note: Option<&str>,
        folder_id: Option<Option<i64>>,
    ) -> Result<HandBookmarkRecord> {
        self.require_writable()?;
        let dedup_key = self.hand_dedup_key_by_uid(hand_uid).unwrap_or(0);
        self.meta.upsert_hand_bookmark_with_dedup(
            hand_uid,
            dedup_key,
            target_player_id,
            note,
            folder_id,
        )
    }

    pub fn get_hand_bookmark(&self, hand_uid: u64) -> Result<Option<HandBookmarkRecord>> {
        self.meta.get_hand_bookmark(hand_uid)
    }

    pub fn list_hand_bookmarks(&self) -> Result<Vec<HandBookmarkRecord>> {
        self.meta.list_hand_bookmarks()
    }

    pub fn delete_hand_bookmark(&mut self, hand_uid: u64) -> Result<bool> {
        self.require_writable()?;
        self.meta.delete_hand_bookmark(hand_uid)
    }

    pub fn clear_hand_bookmarks(&mut self) -> Result<usize> {
        self.require_writable()?;
        self.meta.clear_hand_bookmarks()
    }

    // -------------------------------------------------------------------------
    // Tournament Summaries CRUD
    // -------------------------------------------------------------------------

    pub fn upsert_tournament_summaries(
        &mut self,
        rows: &[TournamentSummaryRecord],
    ) -> Result<usize> {
        self.require_writable()?;
        self.meta.upsert_tournament_summaries(rows)
    }

    pub fn list_tournament_summaries(&self) -> Result<Vec<TournamentSummaryRecord>> {
        self.meta.list_tournament_summaries()
    }

    pub fn get_tournament_summaries_map(
        &self,
    ) -> Result<HashMap<(u8, u64), TournamentSummaryRecord>> {
        self.meta.get_tournament_summaries_map()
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
        self.require_writable()?;
        self.meta
            .create_popup(name, source, layout_json, theme_json)
    }

    pub fn upsert_popup(
        &mut self,
        name: &str,
        source: &str,
        layout_json: &str,
        theme_json: &str,
    ) -> Result<PopupRecord> {
        self.require_writable()?;
        self.meta
            .upsert_popup(name, source, layout_json, theme_json)
    }

    pub fn get_popup(&self, popup_id: i64) -> Result<Option<PopupRecord>> {
        self.meta.get_popup(popup_id)
    }

    pub fn get_popup_by_name(&self, name: &str) -> Result<Option<PopupRecord>> {
        self.meta.get_popup_by_name(name)
    }

    pub fn list_popups(&self) -> Result<Vec<PopupRecord>> {
        self.meta.list_popups()
    }

    pub fn update_popup(
        &mut self,
        popup_id: i64,
        name: &str,
        source: &str,
        layout_json: &str,
        theme_json: &str,
    ) -> Result<bool> {
        self.require_writable()?;
        self.meta
            .update_popup(popup_id, name, source, layout_json, theme_json)
    }

    pub fn delete_popup(&mut self, popup_id: i64) -> Result<bool> {
        self.require_writable()?;
        self.meta.delete_popup(popup_id)
    }

    // -------------------------------------------------------------------------
    // Research Runs CRUD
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
        self.require_writable()?;
        self.meta.create_research_run(
            title,
            kind,
            script_path,
            script_hash,
            params_json,
            payload_json,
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
        self.require_writable()?;
        self.meta.create_research_run_in_folder(
            title,
            kind,
            script_path,
            script_hash,
            params_json,
            payload_json,
            folder,
        )
    }

    pub fn set_research_run_folder(&self, run_id: i64, folder: &str) -> Result<bool> {
        self.require_writable()?;
        self.meta.set_research_run_folder(run_id, folder)
    }

    pub fn list_research_run_folders(&self) -> Result<Vec<String>> {
        self.meta.list_research_run_folders()
    }

    pub fn create_research_run_folder(&self, folder: &str) -> Result<Vec<String>> {
        self.require_writable()?;
        self.meta.create_research_run_folder(folder)
    }

    pub fn rename_research_run_folder(
        &self,
        old_folder: &str,
        new_folder: &str,
    ) -> Result<Vec<String>> {
        self.require_writable()?;
        self.meta.rename_research_run_folder(old_folder, new_folder)
    }

    pub fn delete_research_run_folder(&self, folder: &str) -> Result<Vec<String>> {
        self.require_writable()?;
        self.meta.delete_research_run_folder(folder)
    }

    pub fn get_research_run(&self, run_id: i64) -> Result<Option<ResearchRunRecord>> {
        self.meta.get_research_run(run_id)
    }

    pub fn list_research_runs(
        &self,
        kind: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<ResearchRunRecord>> {
        self.meta.list_research_runs(kind, limit, offset)
    }

    pub fn list_research_run_summaries(
        &self,
        kind: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<ResearchRunRecord>> {
        self.meta.list_research_run_summaries(kind, limit, offset)
    }

    pub fn update_research_run(
        &self,
        run_id: i64,
        title: &str,
        params_json: &str,
        payload_json: &str,
    ) -> Result<bool> {
        self.require_writable()?;
        self.meta
            .update_research_run(run_id, title, params_json, payload_json)
    }

    pub fn delete_research_run(&self, run_id: i64) -> Result<bool> {
        self.require_writable()?;
        self.meta.delete_research_run(run_id)
    }

    // --- Bulochka.gg local cache & upload tracking ---

    pub fn get_db_setting(&self, key: &str) -> Result<Option<String>> {
        self.meta.get_db_setting(key)
    }

    pub fn set_db_setting(&self, key: &str, val: &str) -> Result<()> {
        self.require_writable()?;
        self.meta.set_db_setting(key, val)
    }

    pub fn upsert_bulochka_upload(&self, rec: &BulochkaUploadRecord) -> Result<()> {
        self.require_writable()?;
        self.meta.upsert_bulochka_upload(rec)
    }

    pub fn list_bulochka_uploads(&self, limit: usize) -> Result<Vec<BulochkaUploadRecord>> {
        self.meta.list_bulochka_uploads(limit)
    }

    pub fn get_bulochka_upload(&self, remote_upload_id: &str) -> Result<Option<BulochkaUploadRecord>> {
        self.meta.get_bulochka_upload(remote_upload_id)
    }

    pub fn record_bulochka_sent_hands(
        &self,
        hero_player_id: u64,
        remote_upload_id: &str,
        items: &[(u64, String)],
    ) -> Result<usize> {
        self.require_writable()?;
        self.meta
            .record_bulochka_sent_hands(hero_player_id, remote_upload_id, items)
    }

    pub fn record_bulochka_sent_hands_entries(
        &self,
        remote_upload_id: &str,
        entries: &[(u64, u64, String)],
    ) -> Result<usize> {
        self.require_writable()?;
        self.meta
            .record_bulochka_sent_hands_entries(remote_upload_id, entries)
    }

    pub fn delete_bulochka_sent_hands_for_upload(
        &self,
        remote_upload_id: &str,
    ) -> Result<usize> {
        self.require_writable()?;
        self.meta
            .delete_bulochka_sent_hands_for_upload(remote_upload_id)
    }

    pub fn get_bulochka_sent_hand_uids(&self, hero_player_id: u64) -> Result<HashSet<u64>> {
        self.meta.get_bulochka_sent_hand_uids(hero_player_id)
    }

    pub fn get_all_bulochka_sent_hand_uids(&self) -> Result<Vec<u64>> {
        self.meta.get_all_bulochka_sent_hand_uids()
    }

    pub fn lookup_bulochka_hand_uid_by_room_id(
        &self,
        hero_player_id: Option<u64>,
        room_hand_id: &str,
    ) -> Result<Option<u64>> {
        self.meta
            .lookup_bulochka_hand_uid_by_room_id(hero_player_id, room_hand_id)
    }

    pub fn lookup_bulochka_sent_hand_by_room_id(
        &self,
        hero_player_ids: Option<&[u64]>,
        room_hand_id: &str,
    ) -> Result<Option<(u64, u64)>> {
        self.meta
            .lookup_bulochka_sent_hand_by_room_id(hero_player_ids, room_hand_id)
    }

    pub fn upsert_bulochka_hand_eval(&self, rec: &BulochkaHandEvalRecord) -> Result<()> {
        self.upsert_bulochka_hand_eval_with_flags(rec, false)
    }

    pub fn upsert_bulochka_hand_eval_with_flags(
        &self,
        rec: &BulochkaHandEvalRecord,
        overwrite_flags: bool,
    ) -> Result<()> {
        self.require_writable()?;
        self.meta
            .upsert_bulochka_hand_eval_with_flags(rec, overwrite_flags)
    }

    pub fn get_bulochka_hand_eval(
        &self,
        hand_uid: u64,
        hero_player_id: Option<u64>,
    ) -> Result<Option<BulochkaHandEvalRecord>> {
        self.meta.get_bulochka_hand_eval(hand_uid, hero_player_id)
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
        self.meta.list_bulochka_hand_evals(
            hero_player_id,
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
        self.meta.list_bulochka_hand_evals_for_players(
            hero_player_ids,
            zone,
            topic,
            street,
            only_unreviewed,
            only_starred,
            limit,
            offset,
        )
    }

    pub fn mark_bulochka_hand_eval(
        &self,
        hand_uid: u64,
        hero_player_id: Option<u64>,
        reviewed: Option<bool>,
        starred: Option<bool>,
    ) -> Result<bool> {
        self.require_writable()?;
        self.meta
            .mark_bulochka_hand_eval(hand_uid, hero_player_id, reviewed, starred)
    }

    pub fn get_bulochka_badges_for_hands(
        &self,
        hand_uids: &[u64],
        hero_player_id: Option<u64>,
    ) -> Result<Vec<BulochkaBadgeRecord>> {
        self.meta
            .get_bulochka_badges_for_hands(hand_uids, hero_player_id)
    }

    pub fn get_bulochka_badges_for_hands_players(
        &self,
        hand_uids: &[u64],
        hero_player_ids: Option<&[u64]>,
    ) -> Result<Vec<BulochkaBadgeRecord>> {
        self.meta
            .get_bulochka_badges_for_hands_players(hand_uids, hero_player_ids)
    }

    pub fn get_bulochka_badges_with_meta_for_hands_players(
        &self,
        hand_uids: &[u64],
        hero_player_ids: Option<&[u64]>,
    ) -> Result<Vec<BulochkaLocalBadgeRow>> {
        self.meta
            .get_bulochka_badges_with_meta_for_hands_players(hand_uids, hero_player_ids)
    }

    pub fn prune_stale_cabinet_hand_evals(
        &self,
        months: &[String],
        hero_pids: &[u64],
        keep_pairs: &HashSet<(u64, u64)>,
        full_prune: bool,
    ) -> Result<usize> {
        self.require_writable()?;
        self.meta
            .prune_stale_cabinet_hand_evals(months, hero_pids, keep_pairs, full_prune)
    }

    pub fn upsert_bulochka_hand_ask(&self, rec: &BulochkaHandAskRecord) -> Result<()> {
        self.require_writable()?;
        self.meta.upsert_bulochka_hand_ask(rec)
    }

    pub fn list_bulochka_hand_asks(&self, hand_uid: u64) -> Result<Vec<BulochkaHandAskRecord>> {
        self.meta.list_bulochka_hand_asks(hand_uid)
    }

    pub fn get_bulochka_hand_ask(&self, ask_id: &str) -> Result<Option<BulochkaHandAskRecord>> {
        self.meta.get_bulochka_hand_ask(ask_id)
    }

    pub fn upsert_bulochka_study_set(&self, rec: &BulochkaStudySetRecord) -> Result<()> {
        self.require_writable()?;
        self.meta.upsert_bulochka_study_set(rec)
    }

    pub fn get_bulochka_study_set(&self, set_id: &str) -> Result<Option<BulochkaStudySetRecord>> {
        self.meta.get_bulochka_study_set(set_id)
    }

    pub fn list_bulochka_study_sets(&self, limit: usize) -> Result<Vec<BulochkaStudySetRecord>> {
        self.meta.list_bulochka_study_sets(limit)
    }

    pub fn delete_bulochka_study_set(&self, set_id: &str) -> Result<bool> {
        self.require_writable()?;
        self.meta.delete_bulochka_study_set(set_id)
    }

    pub fn replace_bulochka_study_set_hands(
        &self,
        set_id: &str,
        items: &[BulochkaStudySetHandRecord],
    ) -> Result<()> {
        self.require_writable()?;
        self.meta.replace_bulochka_study_set_hands(set_id, items)
    }

    pub fn update_bulochka_study_set_hand(
        &self,
        set_id: &str,
        hand_uid: u64,
        status: &str,
        error_text: &str,
    ) -> Result<()> {
        self.require_writable()?;
        self.meta
            .update_bulochka_study_set_hand(set_id, hand_uid, status, error_text)
    }

    pub fn list_bulochka_study_set_hands(
        &self,
        set_id: &str,
    ) -> Result<Vec<BulochkaStudySetHandRecord>> {
        self.meta.list_bulochka_study_set_hands(set_id)
    }

    pub fn get_bulochka_hand_evals_for_uids(
        &self,
        hand_uids: &[u64],
        hero_player_ids: Option<&[u64]>,
    ) -> Result<HashMap<u64, BulochkaHandEvalRecord>> {
        self.meta
            .get_bulochka_hand_evals_for_uids(hand_uids, hero_player_ids)
    }

    pub fn get_bulochka_hand_evals_all_for_uids(
        &self,
        hand_uids: &[u64],
        hero_player_ids: Option<&[u64]>,
    ) -> Result<HashMap<u64, Vec<BulochkaHandEvalRecord>>> {
        self.meta
            .get_bulochka_hand_evals_all_for_uids(hand_uids, hero_player_ids)
    }

    pub fn list_bulochka_single_eval_hands(
        &self,
        hero_player_ids: Option<&[u64]>,
        limit: usize,
    ) -> Result<Vec<BulochkaHandEvalRecord>> {
        self.meta
            .list_bulochka_single_eval_hands(hero_player_ids, limit)
    }

    pub fn sync_bulochka_study_sets_for_upload(
        &self,
        remote_upload_id: &str,
        status: &str,
        done_hands: u64,
        charged_hands: u64,
        error_text: &str,
    ) -> Result<()> {
        self.require_writable()?;
        self.meta.sync_bulochka_study_sets_for_upload(
            remote_upload_id,
            status,
            done_hands,
            charged_hands,
            error_text,
        )
    }

    pub fn list_all_bulochka_hand_asks(&self, limit: usize) -> Result<Vec<BulochkaHandAskRecord>> {
        self.meta.list_all_bulochka_hand_asks(limit)
    }
}

/// Iterator over all live hands for a single `player_id` across all active segments.
pub struct PlayerHandIter<'a> {
    db: &'a Database,
    player_id: u64,
    seg_idx: usize,
    current_slice: &'a [PlayerHandRec],
    pos_in_slice: usize,
}

impl<'a> Iterator for PlayerHandIter<'a> {
    type Item = PlayerHandItem<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            while self.pos_in_slice < self.current_slice.len() {
                let raw_rec = self.current_slice[self.pos_in_slice];
                self.pos_in_slice += 1;
                if self.db.tombstoned_uploads.contains(&raw_rec.upload_id) {
                    continue;
                }
                let mut rec = raw_rec;
                self.db
                    .dedup
                    .apply_overlay(&mut rec, &self.db.tombstoned_uploads);
                self.db
                    .dedup
                    .apply_ev_overlay(&mut rec, None, &self.db.tombstoned_uploads);
                let seg = &self.db.segments[self.seg_idx - 1];
                if let Some(hand) = seg.hand(rec.hand_local_idx) {
                    let events = seg.hand_events(hand);
                    return Some(PlayerHandItem {
                        player: rec,
                        hand,
                        events,
                        segment_id: seg.segment_id(),
                    });
                }
            }

            if self.seg_idx >= self.db.segments.len() {
                return None;
            }
            let seg = &self.db.segments[self.seg_idx];
            self.seg_idx += 1;
            let hdr = seg.header();
            if hdr.upload_id != 0 && self.db.tombstoned_uploads.contains(&hdr.upload_id) {
                continue;
            }
            self.current_slice = seg.player_hands_slice(self.player_id);
            self.pos_in_slice = 0;
        }
    }
}

#[inline]
fn accumulate_player_hand_summary(
    hand: &HandRec,
    masks: &segment::HandSummaryMasks,
    rec: &PlayerHandRec,
    sign: i64,
    deltas: &mut HashMap<u64, PlayerSummaryDelta>,
) {
    let bb = hand.bb_units.max(1) as f64;
    let sign_f = sign as f64;
    let seat = rec.seat_idx as usize;
    let bit = if seat < 16 { 1u16 << seat } else { 0 };
    let acted = (masks.acted_mask & bit) != 0;
    let vpip = (masks.vpip_mask & bit) != 0;
    let pfr = (masks.pfr_mask & bit) != 0;
    let pf = rec.preflop_flags;

    let d = deltas.entry(rec.player_id).or_default();
    d.hands += sign;
    if acted {
        d.vpip_opps += sign;
        if vpip {
            d.vpip_count += sign;
        }
        if pfr {
            d.pfr_count += sign;
        }
    }
    if (pf & pf_flags::THREE_BET_OPP) != 0 {
        d.three_bet_opps += sign;
    }
    if (pf & pf_flags::THREE_BET) != 0 {
        d.three_bet_count += sign;
    }
    if (pf & pf_flags::SAW_FLOP) != 0
        && !segment::is_seat_allin_preflop_summary(hand, pf, bit, masks)
    {
        d.saw_flop_count += sign;
        if (pf & pf_flags::WENT_TO_SD) != 0 {
            d.wtsd_count += sign;
            if (pf & pf_flags::WON_AT_SD) != 0 {
                d.won_sd_count += sign;
            }
        }
        if (pf & pf_flags::WWSF_WON) != 0 {
            d.wwsf_count += sign;
        }
    }
    d.net_bb_sum += sign_f * ((rec.net_units as f64) / bb);
    d.ev_bb_sum += sign_f * ((rec.ev_net_units as f64) / bb);
}

#[allow(dead_code)]
fn accumulate_hand_player_summaries(
    hand: &HandRec,
    events: &[EventV2Rec],
    players: &[PlayerHandRec],
    sign: i64,
    deltas: &mut HashMap<u64, PlayerSummaryDelta>,
) {
    // Strictly preflop-only VPIP/PFR/acted detection + unified all-in preflop WTSD/WWSF exclusion.
    let masks = segment::scan_hand_summary_masks(events);
    for rec in players {
        accumulate_player_hand_summary(hand, &masks, rec, sign, deltas);
    }
}

/// Seats that have only a hidden GG id in the copy we keep (its seats, names and `is_hero`) and
/// a real name in `other`, a copy of the same hand: `(seat_no, hidden id, name)`. `Hero` is not a
/// name, but any other name of the file owner is, even `777777`. Real owner nicks in `kept` are
/// never treated as hidden ids. A name that already sits elsewhere in the hand is a wrong "replace
/// Hero" nick, not a second seat.
fn names_of_hidden_seats(
    kept: &[(u8, impl AsRef<str>, bool)],
    other: &CanonicalHand,
) -> Vec<(u8, String, String)> {
    let mut found = Vec::new();
    for p in &other.players {
        let name = p.player_name.as_str();
        let owner = p.rec.preflop_flags & pf_flags::IS_HERO != 0;
        if name.is_empty()
            || name.eq_ignore_ascii_case("hero")
            || (is_gg_hidden_id(name) && !owner)
            || kept.iter().any(|(_, seated, _)| seated.as_ref() == name)
        {
            continue;
        }
        if let Some((seat_no, hidden, _)) = kept.iter().find(|(seat_no, seated, is_hero)| {
            let s = seated.as_ref();
            *seat_no == p.rec.seat_no
                && is_gg_hidden_id(s)
                && !(*is_hero && !s.eq_ignore_ascii_case("hero"))
        }) {
            found.push((*seat_no, hidden.as_ref().to_owned(), name.to_owned()));
        }
    }
    found
}

/// Replaces `word` where it stands alone: not inside a longer word, not a `#number`.
fn replace_word(text: &str, word: &str, with: &str) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    let mut copied = 0;
    for (at, _) in text.match_indices(word) {
        let end = at + word.len();
        let before = text[..at].chars().next_back();
        let after = text[end..].chars().next();
        if before.is_some_and(|c| c.is_alphanumeric() || c == '#')
            || after.is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        out.push_str(&text[copied..at]);
        out.push_str(with);
        copied = end;
    }
    out.push_str(&text[copied..]);
    out
}

fn find_ascii_ci(haystack: &str, needle_lower: &[u8]) -> Option<usize> {
    let hb = haystack.as_bytes();
    let nl = needle_lower.len();
    if nl == 0 || hb.len() < nl {
        return None;
    }
    hb.windows(nl)
        .position(|w| w.iter().zip(needle_lower).all(|(a, b)| a.to_ascii_lowercase() == *b))
}

/// Fast room-aware tournament ID extraction from raw hand history headers (first ~6 non-empty lines)
/// used by [`Database::backfill_tournament_hashes`] across PS, GGPoker, CoinPoker, WPN, Winamax,
/// 888poker, iPoker, Chico, ClubGG, WPT, and Suprema.
pub fn extract_tournament_id_from_raw(room: Room, raw_text: &str) -> Option<String> {
    let trimmed = raw_text.trim_start_matches('\u{feff}');

    // iPoker native XML (`<tournamentcode>...</tournamentcode>`)
    if room == Room::IPoker || trimmed.starts_with('<') {
        if let Some(open) = find_ascii_ci(trimmed, b"<tournamentcode>") {
            let after = &trimmed[open + "<tournamentcode>".len()..];
            if let Some(close) = find_ascii_ci(after, b"</tournamentcode>") {
                let code = after[..close].trim();
                if !code.is_empty() && code != "0" {
                    return Some(code.to_string());
                }
            }
        }
    }

    let mut header_lines: [&str; 6] = [""; 6];
    let mut n_lines = 0usize;
    for raw_line in trimmed.lines() {
        let l = raw_line.trim_end_matches('\r').trim();
        if l.is_empty() {
            continue;
        }
        header_lines[n_lines] = l;
        n_lines += 1;
        if n_lines >= header_lines.len() {
            break;
        }
    }
    let lines = &header_lines[..n_lines];
    if lines.is_empty() {
        return None;
    }

    // 1. Standard `"Tournament #..."` across PS, GGPoker, CoinPoker, WPN, 888, Chico, ClubGG, WPT, Suprema, H2N exports.
    // In a native Winamax hand it could only be a part of the title.
    let native_winamax = lines[0].starts_with("Winamax Poker");
    let numbered = if native_winamax { &lines[..0] } else { lines };
    for &line in numbered {
        if let Some(pos) = find_ascii_ci(line, b"tournament #") {
            let after = &line[pos + "tournament #".len()..];
            let end = after
                .find(|c: char| {
                    c == ',' || c == ':' || c == ';' || c == ')' || c == ']' || c.is_whitespace()
                })
                .unwrap_or(after.len());
            let tid = after[..end].trim_end_matches([',', ':', ';']);
            if !tid.is_empty() {
                return Some(tid.to_string());
            }
        }
    }

    // 2. Winamax native (`Table: 'NAME(512034707)#0001' 6-max ...`, fallback to HandId): the same
    // rule as the parser, so a backfilled hash equals the one computed at import.
    if room == Room::Winamax || native_winamax {
        // Split on the final quote: titles such as `L'APERO(512034707)#0001` contain apostrophes.
        let table_name = lines[1..]
            .iter()
            .find_map(|l| l.strip_prefix("Table: '").or_else(|| l.strip_prefix("Table '")))
            .and_then(|rest| rest.rsplit_once('\''))
            .map_or("", |(name, _)| name);
        let hand_id = lines[0]
            .split_once("HandId:")
            .and_then(|(_, after)| after.trim_start().strip_prefix('#'))
            .and_then(|id| {
                id.split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                    .next()
            })
            .unwrap_or("");
        if let Some(tid) = winamax_tournament_id(table_name, hand_id) {
            return Some(tid);
        }
    }

    // 3. Fallback `"Tourney #"` / `"Tournament ID:"` (ClubGG / misc)
    for &line in lines {
        for marker in [b"tourney #".as_slice(), b"tournament id:".as_slice()] {
            if let Some(pos) = find_ascii_ci(line, marker) {
                let after = line[pos + marker.len()..].trim_start();
                let end = after
                    .find(|c: char| {
                        c == ',' || c == ':' || c == ';' || c == ')' || c == ']' || c.is_whitespace()
                    })
                    .unwrap_or(after.len());
                let tid = after[..end].trim_end_matches([',', ':', ';']);
                if !tid.is_empty() {
                    return Some(tid.to_string());
                }
            }
        }
    }

    None
}

fn read_validated_manifest(root: &Path) -> Result<DbManifest> {
    let manifest_path = root.join("manifest.json");
    if !manifest_path.is_file() {
        return Err(StorageError::NotFound(format!(
            "database manifest not found at {}",
            manifest_path.display()
        )));
    }
    let text = fs::read_to_string(&manifest_path)?;
    let manifest: DbManifest = serde_json::from_str(&text)?;
    if manifest.format_version < MIN_SUPPORTED_DB_FORMAT_VERSION
        || manifest.format_version > DB_FORMAT_VERSION
    {
        return Err(StorageError::UnsupportedVersion {
            path: manifest_path,
            found: manifest.format_version,
            expected: DB_FORMAT_VERSION,
        });
    }
    Ok(manifest)
}

fn sum_top_level_file_bytes(dir: &Path) -> u64 {
    let mut sum = 0u64;
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            if let Ok(meta) = entry.metadata() {
                if !meta.is_dir() {
                    sum = sum.saturating_add(meta.len());
                }
            }
        }
    }
    sum
}

/// Fast non-recursive disk size estimator for databases with many segments (> 64):
/// exact for `<= 64` segments, otherwise sums top-level DB files, `quarantine`, and
/// scales up a uniform sample of 32 active segments (zero 5,000+ folder walk), weighted by `n_hands`
/// when header hand counts are available.
fn estimate_dir_disk_bytes_fast_weighted(
    root: &Path,
    active_segments: &[u32],
    seg_hands: Option<&[(u32, u64)]>,
) -> u64 {
    if active_segments.len() <= 64 {
        return dir_disk_bytes(root).unwrap_or(0);
    }
    let mut sum = sum_top_level_file_bytes(root);
    let q_dir = root.join("quarantine");
    if q_dir.is_dir() {
        sum = sum.saturating_add(dir_disk_bytes(&q_dir).unwrap_or(0));
    }
    let segments_dir = root.join("segments");
    let n = active_segments.len();
    let sample_n = n.min(32);
    let hands_map: Option<HashMap<u32, u64>> = seg_hands.map(|pairs| pairs.iter().copied().collect());
    let total_all_hands: u64 = seg_hands
        .map(|pairs| pairs.iter().map(|&(_, h)| h).sum())
        .unwrap_or(0);
    let mut sampled_bytes = 0u64;
    let mut sampled_hands = 0u64;
    let mut sampled_count = 0usize;
    for i in 0..sample_n {
        let idx = (i * n) / sample_n;
        let seg_id = active_segments[idx];
        let seg_dir = segments_dir.join(segment_dir_name(seg_id));
        if let Ok(b) = dir_disk_bytes(&seg_dir) {
            sampled_bytes = sampled_bytes.saturating_add(b);
            sampled_count += 1;
            if let Some(ref hm) = hands_map {
                sampled_hands = sampled_hands.saturating_add(hm.get(&seg_id).copied().unwrap_or(0));
            }
        }
    }
    if sampled_hands > 0 && total_all_hands > 0 {
        let est =
            ((sampled_bytes as u128) * (total_all_hands as u128) / (sampled_hands as u128)) as u64;
        sum = sum.saturating_add(est);
    } else if sampled_count > 0 {
        let est = ((sampled_bytes as u128) * (n as u128) / (sampled_count as u128)) as u64;
        sum = sum.saturating_add(est);
    }
    sum
}

/// Fast O(1) disk size estimator for an arbitrary `.pddb` path (reads `manifest.json` only,
/// never holds a DB lock or walks 5,000+ segment directories).
pub fn estimate_dir_disk_bytes_fast_for_path(db_dir: &Path) -> u64 {
    match read_validated_manifest(db_dir) {
        Ok(manifest) => {
            estimate_dir_disk_bytes_fast_weighted(db_dir, &manifest.active_segments, None)
        }
        Err(_) => dir_disk_bytes(db_dir).unwrap_or(0),
    }
}

fn dir_disk_bytes(dir: &Path) -> std::io::Result<u64> {
    let mut sum = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_dir() {
            sum += dir_disk_bytes(&entry.path())?;
        } else {
            sum += meta.len();
        }
    }
    Ok(sum)
}

#[cfg(test)]
mod tests {
    mod storage_consistency;

    use super::*;
    use pd_model::{
        canonicalize_and_verify, ActionKind, BoardSet, Card, Currency, GameFormat, GameType,
        HoleCards, RawEvent, RawParsedHand, RawSeat, Street,
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    pub(crate) struct TempDbDir(pub(crate) PathBuf);

    impl TempDbDir {
        pub(crate) fn new(label: &str) -> Self {
            let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let dir = std::env::temp_dir().join(format!("pddb_test_{label}_{pid}_{n}.pddb"));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }
        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDbDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn make_sample_hand(
        room: Room,
        hand_id: &str,
        ts: i64,
        p1_name: &str,
        p1_cards: &str,
        p2_name: &str,
        p2_cards: &str,
        p3_name: &str,
        p3_cards: &str,
        raw_text: String,
    ) -> CanonicalHand {
        let raw = RawParsedHand {
            room,
            room_hand_id: hand_id.to_string(),
            tournament_id: None,
            table_name: "TableAlpha".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: ts,
            sb_units: 5_000,
            bb_units: 10_000,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            tournament_level: 0,
            rake_units: 5_000,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(100_000),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: p1_name.into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens(p1_cards),
                    is_hero: !p1_cards.is_empty(),
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: p2_name.into(),
                    starting_stack: 500_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens(p2_cards),
                    is_hero: !p2_cards.is_empty(),
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: p3_name.into(),
                    starting_stack: 800_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens(p3_cards),
                    is_hero: !p3_cards.is_empty(),
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: 25_000,
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 1200,
                    synthesized: false,
                },
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 25_000),
                RawEvent {
                    actor_seat: 3,
                    street: Street::Flop,
                    action: ActionKind::Raise,
                    amount: 70_000,
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 2100,
                    synthesized: false,
                },
                RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::UncalledReturn, 45_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Collect, 100_000),
            ],
            boards: {
                let mut bs = BoardSet::EMPTY;
                bs.set_board(
                    0,
                    &[
                        Card::parse("7c").unwrap(),
                        Card::parse("6d").unwrap(),
                        Card::parse("2s").unwrap(),
                    ],
                );
                bs
            },
            raw_text,
        };
        canonicalize_and_verify(raw, 0, 0).expect("sample hand must verify")
    }

    #[test]
    fn ingest_reopen_mmap_and_player_csr_scan() {
        let tmp = TempDbDir::new("ingest_reopen");
        let mut db = Database::open_or_create(tmp.path()).unwrap();

        let hands = vec![
            make_sample_hand(
                Room::Poker888,
                "888-1001",
                1_700_000_010,
                "Alice",
                "Ah Kh",
                "Bob",
                "",
                "Charlie",
                "",
                "888poker Hand #888-1001\nSeat 1: Alice\n".into(),
            ),
            make_sample_hand(
                Room::Poker888,
                "888-1002",
                1_700_000_050,
                "Alice",
                "As Ad",
                "Dave",
                "",
                "Charlie",
                "",
                "888poker Hand #888-1002\nSeat 1: Alice\n".into(),
            ),
        ];

        let receipt = db
            .ingest_hands(
                "session1.txt",
                hands,
                vec![(
                    "888poker".into(),
                    "corrupt raw line".into(),
                    QuarantineReason::ParseError("missing blinds".into()),
                )],
            )
            .unwrap();

        assert_eq!(receipt.upload_id, 1);
        assert_eq!(receipt.segment_id, Some(1));
        assert_eq!(receipt.hands_parsed, 2);
        assert_eq!(receipt.hands_inserted, 2);
        assert_eq!(receipt.hands_deduped, 0);
        assert_eq!(receipt.cards_merged, 0);
        assert_eq!(receipt.hands_quarantined, 1);
        assert_eq!(receipt.first_hand_uid, Some(1));
        assert_eq!(receipt.last_hand_uid, Some(2));
        drop(db);

        // Reopen fresh from disk via mmap
        let db2 = Database::open_or_create(tmp.path()).unwrap();
        let summary = db2.stats_summary().unwrap();
        assert_eq!(summary.active_segments, 1);
        assert_eq!(summary.total_hands, 2);
        assert_eq!(summary.tombstoned_hands, 0);
        assert_eq!(summary.unique_players, 4);
        assert_eq!(summary.quarantined_hands, 1);
        assert_eq!(summary.min_timestamp_utc, Some(1_700_000_010));
        assert_eq!(summary.max_timestamp_utc, Some(1_700_000_050));

        // Verify required v2 segment files exist on disk
        let seg_dir = tmp.path().join("segments").join("seg_000001");
        for fname in [
            "header.bin",
            "hands.bin",
            "events.zst",
            "event_blocks.idx",
            "player_hands.zst",
            "player_blocks.idx",
            "player_csr.idx",
            "hand_players.idx",
            "raw_blocks.zst",
            "raw_index.bin",
        ] {
            assert!(seg_dir.join(fname).exists(), "missing {fname}");
        }
        assert_eq!(db2.segments()[0].version(), SEGMENT_VERSION);
        assert!(db2.segments()[0].has_raw_text());

        let alice_id = db2.resolve_player_id(Room::Poker888, "Alice").unwrap().unwrap();
        let bob_id = db2.resolve_player_id(Room::Poker888, "Bob").unwrap().unwrap();
        assert_eq!(db2.player_hand_count(alice_id), 2);
        assert_eq!(db2.player_hand_count(bob_id), 1);

        // Verify iter_player_hands and for_each_player_hand match
        let iter_uids: Vec<u64> = db2
            .iter_player_hands(alice_id)
            .map(|item| {
                assert_eq!(item.events.len(), 11);
                item.hand.hand_uid
            })
            .collect();
        assert_eq!(iter_uids, vec![1, 2]);

        let mut cb_uids = Vec::new();
        db2.for_each_player_hand(alice_id, |item| cb_uids.push(item.hand.hand_uid));
        assert_eq!(cb_uids, vec![1, 2]);

        // Verify bloom pruning skips non-existent player ID cleanly
        assert_eq!(db2.iter_player_hands(999_999).count(), 0);

        // Verify get_hand_by_uid returns complete data + raw text
        let h1 = db2.get_hand_by_uid(1).unwrap().unwrap();
        assert_eq!(h1.hand.hand_uid, 1);
        assert_eq!(h1.events.len(), 11);
        assert_eq!(h1.players.len(), 3);
        assert_eq!(h1.raw_text, "888poker Hand #888-1001\nSeat 1: Alice\n");

        // Verify quarantine log persisted
        let q = db2.list_quarantine(Some(1), 10, 0).unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].room_hint, "888poker");
        assert!(q[0].reason.contains("missing blinds"));
    }

    #[test]
    fn shared_table_duplicate_card_overlay_merge_and_rollback() {
        let tmp = TempDbDir::new("card_overlay");
        let mut db = Database::open_or_create(tmp.path()).unwrap();

        // Upload 1: Student A (Alice, seat 1) saw Ah Kh, did NOT see Charlie's cards (seat 3)
        let h_student_a = make_sample_hand(
            Room::CoinPoker,
            "CP-55555",
            1_700_100_000,
            "Alice",
            "Ah Kh",
            "Bob",
            "",
            "Charlie",
            "",
            "CoinPoker Hand #CP-55555 (Student A)\n".into(),
        );
        let r1 = db.ingest_hands("student_a.txt", vec![h_student_a], vec![]).unwrap();
        assert_eq!(r1.hands_inserted, 1);
        assert_eq!(r1.hands_deduped, 0);
        assert_eq!(r1.cards_merged, 0);

        // Upload 2: Student B (Charlie, seat 3) uploads the SAME hand with 9900-prefixed CoinPoker ID!
        // Charlie has Qd Qc, does NOT see Alice's cards.
        let h_student_b = make_sample_hand(
            Room::CoinPoker,
            "9900CP-55555",
            1_700_100_000,
            "Alice",
            "",
            "Bob",
            "",
            "Charlie",
            "Qd Qc",
            "CoinPoker Hand #9900CP-55555 (Student B)\n".into(),
        );
        let r2 = db.ingest_hands("student_b.txt", vec![h_student_b], vec![]).unwrap();
        assert_eq!(r2.upload_id, 2);
        assert_eq!(r2.segment_id, None); // Pure dedup + card overlay!
        assert_eq!(r2.hands_inserted, 0);
        assert_eq!(r2.hands_deduped, 1);
        assert_eq!(r2.cards_merged, 1);

        // Re-importing Student B's exact file is idempotent (cards_merged = 0)
        let h_student_b_dup = make_sample_hand(
            Room::CoinPoker,
            "CP-55555",
            1_700_100_000,
            "Alice",
            "",
            "Bob",
            "",
            "Charlie",
            "Qd Qc",
            "dup".into(),
        );
        let r3 = db.ingest_hands("student_b_again.txt", vec![h_student_b_dup], vec![]).unwrap();
        assert_eq!(r3.hands_deduped, 1);
        assert_eq!(r3.cards_merged, 0);

        drop(db);

        // Reopen DB from disk and verify BOTH Alice's and Charlie's hole cards are served!
        let mut db2 = Database::open_or_create(tmp.path()).unwrap();
        let alice_id = db2.resolve_player_id(Room::CoinPoker, "Alice").unwrap().unwrap();
        let charlie_id = db2.resolve_player_id(Room::CoinPoker, "Charlie").unwrap().unwrap();

        let ah = Card::parse("Ah").unwrap().0;
        let kh = Card::parse("Kh").unwrap().0;
        let qd = Card::parse("Qd").unwrap().0;
        let qc = Card::parse("Qc").unwrap().0;

        // Check via iter_player_hands
        let alice_rec = db2.iter_player_hands(alice_id).next().unwrap().player;
        assert_eq!(alice_rec.hole_len, 2);
        assert_eq!(&alice_rec.hole_cards[..2], &[ah, kh]);

        let charlie_rec = db2.iter_player_hands(charlie_id).next().unwrap().player;
        assert_eq!(charlie_rec.hole_len, 2);
        assert_eq!(&charlie_rec.hole_cards[..2], &[qd, qc]);
        assert_ne!(charlie_rec.preflop_flags & pf_flags::HAS_HOLE_CARDS, 0);

        // Check via get_hand_by_uid
        let stored = db2.get_hand_by_uid(1).unwrap().unwrap();
        assert_ne!(stored.hand.flags & hand_flags::HAS_EXPOSED_CARDS, 0);
        assert_eq!(&stored.players[0].hole_cards[..2], &[ah, kh]);
        assert_eq!(&stored.players[2].hole_cards[..2], &[qd, qc]);

        // Rolling back Student B's upload (upload_id = 2) hides ONLY Charlie's overlaid cards!
        assert!(db2.rollback_upload(2).unwrap());
        let charlie_after_rb = db2.iter_player_hands(charlie_id).next().unwrap().player;
        assert_eq!(charlie_after_rb.hole_len, 0);
        let alice_after_rb = db2.iter_player_hands(alice_id).next().unwrap().player;
        assert_eq!(alice_after_rb.hole_len, 2);
        assert_eq!(&alice_after_rb.hole_cards[..2], &[ah, kh]);
    }

    #[test]
    fn rollback_upload_compact_segments_and_reimport() {
        let tmp = TempDbDir::new("rollback_compact");
        let mut db = Database::open_or_create(tmp.path()).unwrap();

        // Upload 1 -> seg_000001
        let r1 = db
            .ingest_hands(
                "u1.txt",
                vec![
                    make_sample_hand(
                        Room::PokerStars,
                        "PS-1",
                        1_700_001_000,
                        "Hero",
                        "Ah As",
                        "V1",
                        "",
                        "V2",
                        "",
                        "PS Hand #1".into(),
                    ),
                    make_sample_hand(
                        Room::PokerStars,
                        "PS-2",
                        1_700_002_000,
                        "Hero",
                        "Kd Ks",
                        "V1",
                        "",
                        "V2",
                        "",
                        "PS Hand #2".into(),
                    ),
                ],
                vec![],
            )
            .unwrap();
        assert_eq!(r1.upload_id, 1);

        // Upload 2 -> seg_000002 (will be rolled back!)
        let r2 = db
            .ingest_hands(
                "u2.txt",
                vec![make_sample_hand(
                    Room::PokerStars,
                    "PS-3",
                    1_700_003_000,
                    "Hero",
                    "Qh Qs",
                    "V1",
                    "",
                    "V2",
                    "",
                    "PS Hand #3".into(),
                )],
                vec![],
            )
            .unwrap();
        assert_eq!(r2.upload_id, 2);

        // Upload 3 -> seg_000003 (survives + adds overlay on PS-1!)
        let r3 = db
            .ingest_hands(
                "u3.txt",
                vec![
                    make_sample_hand(
                        Room::PokerStars,
                        "PS-1",
                        1_700_001_000,
                        "Hero",
                        "",
                        "V1",
                        "Jc Js",
                        "V2",
                        "",
                        "PS Hand #1 dup".into(),
                    ),
                    make_sample_hand(
                        Room::PokerStars,
                        "PS-4",
                        1_700_004_000,
                        "Hero",
                        "Th Ts",
                        "V1",
                        "",
                        "V2",
                        "",
                        "PS Hand #4".into(),
                    ),
                ],
                vec![],
            )
            .unwrap();
        assert_eq!(r3.upload_id, 3);
        assert_eq!(r3.hands_inserted, 1);
        assert_eq!(r3.hands_deduped, 1);
        assert_eq!(r3.cards_merged, 1);

        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        assert_eq!(db.player_hand_count(hero_id), 4);
        assert_eq!(db.stats_summary().unwrap().active_segments, 3);

        // Instant rollback of upload 2 (hand_uid = 3)
        assert!(db.rollback_upload(2).unwrap());
        assert!(!db.rollback_upload(2).unwrap()); // Already tombstoned
        assert_eq!(db.player_hand_count(hero_id), 3);
        assert!(db.get_hand_by_uid(3).unwrap().is_none());
        let sum_pre = db.stats_summary().unwrap();
        assert_eq!(sum_pre.total_hands, 3);
        assert_eq!(sum_pre.tombstoned_hands, 1);

        // Compact all 3 segments -> 1 clean segment, physically purging PS-3 and deleting old seg dirs on Windows
        let comp = db.compact_segments().unwrap();
        assert_eq!(comp.segments_before, 3);
        assert_eq!(comp.segments_after, 1);
        assert_eq!(comp.hands_kept, 3);
        assert_eq!(comp.hands_purged, 1);
        assert_eq!(comp.overlays_kept, 1);
        assert_eq!(comp.overlays_purged, 0);

        // The compacted segment spans 1..=4, with UID 3 permanently removed.
        assert_eq!(db.hand_timestamp_utc_by_uid(2), Some(1_700_002_000));
        assert_eq!(db.hand_timestamp_utc_by_uid(3), None);
        assert_eq!(db.hand_timestamp_utc_by_uid(4), Some(1_700_004_000));

        assert!(!tmp.path().join("segments").join("seg_000001").exists());
        assert!(!tmp.path().join("segments").join("seg_000002").exists());
        assert!(!tmp.path().join("segments").join("seg_000003").exists());
        assert!(tmp.path().join("segments").join("seg_000004").exists());

        // Verify re-importing PS-3 after rollback + compaction inserts cleanly as a live hand!
        let r4 = db
            .ingest_hands(
                "u4_reimport.txt",
                vec![make_sample_hand(
                    Room::PokerStars,
                    "PS-3",
                    1_700_003_000,
                    "Hero",
                    "Qh Qs",
                    "V1",
                    "",
                    "V2",
                    "",
                    "PS Hand #3 reimported".into(),
                )],
                vec![],
            )
            .unwrap();
        assert_eq!(r4.hands_inserted, 1);
        assert_eq!(r4.hands_deduped, 0);

        drop(db);

        // Reopen and verify everything survived compaction + reimport intact
        let db2 = Database::open_or_create(tmp.path()).unwrap();
        assert_eq!(db2.stats_summary().unwrap().total_hands, 4);
        assert_eq!(db2.stats_summary().unwrap().tombstoned_hands, 0);
        let h1 = db2.get_hand_by_uid(1).unwrap().unwrap();
        assert_eq!(h1.raw_text, "PS Hand #1");
        assert_eq!(h1.players[1].hole_len, 2); // V1's overlay survived compaction!
        let h_reimp = db2.get_hand_by_uid(r4.first_hand_uid.unwrap()).unwrap().unwrap();
        assert_eq!(h_reimp.raw_text, "PS Hand #3 reimported");
    }

    #[test]
    fn raw_hand_retrieval_latency_under_1ms() {
        let tmp = TempDbDir::new("raw_latency");
        let n_hands = 3_500usize; // spans 4 zstd blocks of 1,024 hands

        let mut hands = Vec::with_capacity(n_hands);
        for i in 0..n_hands {
            // Realistic ~1.2 KB poker hand history text
            let raw = format!(
                "***** 888poker Hand History for Game {id} *****\n\
                 $0.50/$1.00 Blinds No Limit Holdem - *** 27 11 2026 12:00:00\n\
                 Table London 6 Max (Real Money)\n\
                 Seat 1 is the button\n\
                 Total number of players : 6\n\
                 Seat 1: PlayerA_{g} ( $100.00 )\n\
                 Seat 2: PlayerB_{g} ( $50.00 )\n\
                 Seat 3: PlayerC_{g} ( $80.00 )\n\
                 PlayerB_{g} posts small blind [$0.50]\n\
                 PlayerC_{g} posts big blind [$1.00]\n\
                 ** Dealing down cards **\n\
                 Dealt to PlayerA_{g} [ Ah, Kh ]\n\
                 PlayerA_{g} raises [$2.50]\n\
                 PlayerB_{g} folds\n\
                 PlayerC_{g} calls [$1.50]\n\
                 ** Dealing flop ** [ 7c, 6d, 2s ]\n\
                 PlayerC_{g} checks\n\
                 PlayerA_{g} bets [$2.50]\n\
                 PlayerC_{g} raises [$7.00]\n\
                 PlayerA_{g} folds\n\
                 Uncalled bet ($4.50) returned to PlayerC_{g}\n\
                 PlayerC_{g} collected [ $10.00 ]\n\
                 UniqueHandMarker={id}_hash_{h}\n",
                id = 100_000 + i,
                g = i % 50,
                h = (i * 2654435761) % 999983
            );
            hands.push(make_sample_hand(
                Room::Poker888,
                &format!("888-{}", 100_000 + i),
                1_700_000_000 + i as i64,
                &format!("PlayerA_{}", i % 50),
                "Ah Kh",
                &format!("PlayerB_{}", i % 50),
                "",
                &format!("PlayerC_{}", i % 50),
                "",
                raw,
            ));
        }

        {
            let mut db = Database::open_or_create(tmp.path()).unwrap();
            let receipt = db.ingest_hands("bench_3500.txt", hands, vec![]).unwrap();
            assert_eq!(receipt.hands_inserted, n_hands as u64);
        }

        // Reopen fresh via mmap
        let db = Database::open_read_only(tmp.path()).unwrap();
        // Probe 64 hands spread across all 4 zstd blocks (uncached cold decompression!)
        let probe_uids: Vec<u64> = (0..64).map(|k| 1 + ((k * 53) % n_hands) as u64).collect();
        // Warm up zstd thread-local decompressor once
        let _ = db.get_raw_hand_by_uid_uncached(1).unwrap().unwrap();

        let mut cold_us: Vec<f64> = Vec::with_capacity(probe_uids.len());
        for &uid in &probe_uids {
            let t0 = Instant::now();
            let text = db.get_raw_hand_by_uid_uncached(uid).unwrap().unwrap();
            let elapsed_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
            let expected_id = 100_000 + (uid as usize - 1);
            assert!(text.contains(&format!("UniqueHandMarker={expected_id}_hash_")));
            cold_us.push(elapsed_us);
        }

        let mean_cold_us = cold_us.iter().sum::<f64>() / cold_us.len() as f64;
        let min_cold_us = cold_us.iter().copied().fold(f64::INFINITY, f64::min);
        let max_cold_us = cold_us.iter().copied().fold(0.0f64, f64::max);

        eprintln!(
            "raw_hand_uncached latency: n={}, mean={:.1} us ({:.3} ms), min..max={:.1}..{:.1} us",
            cold_us.len(),
            mean_cold_us,
            mean_cold_us / 1000.0,
            min_cold_us,
            max_cold_us
        );
        assert!(
            mean_cold_us < 1_000.0,
            "cold raw hand lookup mean {:.1} us exceeded 1000 us (< 1 ms target)",
            mean_cold_us
        );

        // Cached lookup via read_raw_hand
        let mut cached_us: Vec<f64> = Vec::with_capacity(probe_uids.len());
        for &uid in &probe_uids {
            let _ = db.get_raw_hand_by_uid(uid).unwrap().unwrap();
        }
        for &uid in &probe_uids {
            let t0 = Instant::now();
            let text = db.get_raw_hand_by_uid(uid).unwrap().unwrap();
            cached_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
            assert!(!text.is_empty());
        }
        let mean_cached_us = cached_us.iter().sum::<f64>() / cached_us.len() as f64;
        assert!(mean_cached_us < 500.0);
    }

    #[test]
    fn sqlite_wal_metadata_and_full_crud() {
        let tmp = TempDbDir::new("sqlite_crud");
        let mut db = Database::open_or_create(tmp.path()).unwrap();

        // Aliases CRUD
        let alias = db
            .create_alias(
                "HeroAll",
                r#"[{"player_id":1,"from_ts":1700000000,"to_ts":null}]"#,
            )
            .unwrap();
        assert_eq!(db.get_alias(alias.alias_id).unwrap().unwrap().name, "HeroAll");
        assert!(db
            .update_alias(alias.alias_id, "HeroMain", r#"[{"player_id":1},{"player_id":2}]"#)
            .unwrap());
        assert_eq!(
            db.get_alias_by_name("HeroMain").unwrap().unwrap().alias_id,
            alias.alias_id
        );
        assert_eq!(db.list_aliases().unwrap().len(), 1);
        assert!(db.delete_alias(alias.alias_id).unwrap());
        assert!(db.list_aliases().unwrap().is_empty());

        // Cohorts CRUD
        let cohort = db
            .create_cohort(
                "RegPool_NL100",
                "dynamic",
                r#"{"min_hands":5000,"vpip_range":[18,32]}"#,
                "sha256:abc123",
                "[1,2,3]",
            )
            .unwrap();
        assert_eq!(
            db.get_cohort_by_name("RegPool_NL100").unwrap().unwrap().mode,
            "dynamic"
        );
        assert!(db
            .update_cohort(
                cohort.cohort_id,
                "RegPool_NL100",
                "dynamic",
                r#"{"min_hands":10000}"#,
                "sha256:def456",
                "[1,2,3,4]"
            )
            .unwrap());
        assert_eq!(
            db.get_cohort(cohort.cohort_id)
                .unwrap()
                .unwrap()
                .membership_hash,
            "sha256:def456"
        );
        assert_eq!(db.list_cohorts().unwrap().len(), 1);
        assert!(db.delete_cohort(cohort.cohort_id).unwrap());

        // Player Marks CRUD
        let m1 = db
            .upsert_player_mark(Room::Poker888, "Shark99", "green_reg", "3bets BTN wide")
            .unwrap();
        assert_eq!(m1.mark, "green_reg");
        let m2 = db
            .upsert_player_mark(Room::Poker888, "Shark99", "red_suspect", "check timing")
            .unwrap();
        assert_eq!(m2.mark, "red_suspect");
        assert_eq!(
            db.get_player_mark(Room::Poker888, "Shark99")
                .unwrap()
                .unwrap()
                .note,
            "check timing"
        );
        assert_eq!(db.list_player_marks(Some(Room::Poker888)).unwrap().len(), 1);
        assert!(db.delete_player_mark(Room::Poker888, "Shark99").unwrap());

        // Popups CRUD
        let popup = db
            .create_popup(
                "SamplePopup",
                "h2n3",
                r#"{"rows":24,"cols":12,"cells":[]}"#,
                r##"{"bg":"#111315","accent":"#e8b873"}"##,
            )
            .unwrap();
        assert_eq!(
            db.get_popup_by_name("SamplePopup").unwrap().unwrap().source,
            "h2n3"
        );
        let upserted = db
            .upsert_popup(
                "SamplePopup",
                "h2n3",
                r#"{"rows":24,"cols":12,"cells":[{"id":"vpip"}]}"#,
                r##"{"bg":"#111315"}"##,
            )
            .unwrap();
        assert_eq!(upserted.popup_id, popup.popup_id);
        assert!(db
            .update_popup(popup.popup_id, "SamplePopup_v2", "popupstudio", "{}", "{}")
            .unwrap());
        assert_eq!(db.list_popups().unwrap().len(), 1);
        assert!(db.delete_popup(popup.popup_id).unwrap());

        // Research Runs CRUD
        let run = db
            .create_research_run(
                "Flop CBet Sizing Study",
                "distribution",
                "scripts/cbet_sizing.py",
                "blake3:012345",
                r#"{"stake":"NL100","street":"flop"}"#,
                r#"{"n":12400,"mean_pct":54.2,"min":20.0,"max":150.0}"#,
            )
            .unwrap();
        assert_eq!(
            db.get_research_run(run.run_id).unwrap().unwrap().title,
            "Flop CBet Sizing Study"
        );
        assert!(db
            .update_research_run(run.run_id, "Flop CBet Study v2", "{}", r#"{"n":13000}"#)
            .unwrap());
        assert_eq!(
            db.list_research_runs(Some("distribution"), 10, 0)
                .unwrap()
                .len(),
            1
        );
        assert!(db.delete_research_run(run.run_id).unwrap());
        assert!(db.list_research_runs(None, 10, 0).unwrap().is_empty());

        drop(db);

        // Read-only mode rejects mutating calls cleanly
        let mut ro = Database::open_read_only(tmp.path()).unwrap();
        assert!(ro.is_read_only());
        assert_eq!(ro.sqlite_journal_mode().unwrap().to_lowercase(), "wal");
        assert!(ro.sqlite_foreign_keys_enabled().unwrap());
        assert!(matches!(
            ro.create_alias("Fail", "[]"),
            Err(StorageError::ReadOnly)
        ));
        assert!(matches!(ro.rollback_upload(1), Err(StorageError::ReadOnly)));
        assert!(matches!(
            ro.compact_segments(),
            Err(StorageError::ReadOnly)
        ));
    }

    #[test]
    fn rollback_after_compaction_and_in_batch_card_merge() {
        let tmp = TempDbDir::new("rollback_after_compact");
        let mut db = Database::open_or_create(tmp.path()).unwrap();
        assert_eq!(db.sqlite_journal_mode().unwrap().to_lowercase(), "wal");
        assert!(db.sqlite_foreign_keys_enabled().unwrap());

        // Upload 1: contains TWO copies of the SAME hand in ONE batch (Student A + Student B)
        let r1 = db
            .ingest_hands(
                "batch_shared.txt",
                vec![
                    make_sample_hand(
                        Room::GGPoker,
                        "GG-777",
                        1_700_200_001,
                        "HeroA",
                        "Ac Kc",
                        "HeroB",
                        "",
                        "Villain",
                        "",
                        "GG Hand #777 A".into(),
                    ),
                    make_sample_hand(
                        Room::GGPoker,
                        "GG-777",
                        1_700_200_001,
                        "HeroA",
                        "",
                        "HeroB",
                        "Jd Jh",
                        "Villain",
                        "",
                        "GG Hand #777 B".into(),
                    ),
                ],
                vec![],
            )
            .unwrap();
        assert_eq!(r1.hands_inserted, 1);
        assert_eq!(r1.hands_deduped, 1);
        assert_eq!(r1.cards_merged, 1);

        // Upload 2: separate hand
        let r2 = db
            .ingest_hands(
                "batch2.txt",
                vec![make_sample_hand(
                    Room::GGPoker,
                    "GG-888",
                    1_700_200_002,
                    "HeroA",
                    "Qc Qd",
                    "HeroB",
                    "",
                    "Villain",
                    "",
                    "GG Hand #888".into(),
                )],
                vec![],
            )
            .unwrap();
        assert_eq!(r2.hands_inserted, 1);

        // Compact uploads 1 + 2 into a single multi-upload segment (header.upload_id == 0)
        let sig_before = db.db_snapshot_sig();
        let comp = db.compact_segments().unwrap();
        assert_eq!(comp.segments_before, 2);
        assert_eq!(comp.segments_after, 1);
        assert_eq!(comp.hands_kept, 2);

        // Both merged cards from in-batch dedup must be intact
        let h777 = db
            .get_hand_by_dedup_key(compute_hand_dedup_key(Room::GGPoker, "GG-777"))
            .unwrap()
            .unwrap();
        assert_eq!(h777.players[0].hole_len, 2);
        assert_eq!(h777.players[1].hole_len, 2);

        // Now rollback Upload 2 AFTER compaction! Must hide ONLY GG-888 immediately!
        assert!(db.rollback_upload(2).unwrap());
        let sig_after = db.db_snapshot_sig();
        assert_ne!(sig_before, sig_after);

        let hero_a = db.resolve_player_id(Room::GGPoker, "HeroA").unwrap().unwrap();
        assert_eq!(db.player_name(hero_a), Some((Room::GGPoker, "HeroA")));
        assert_eq!(db.player_hand_count(hero_a), 1);
        let live_uids: Vec<u64> = db
            .iter_player_hands(hero_a)
            .map(|item| item.hand.hand_uid)
            .collect();
        assert_eq!(live_uids, vec![1]);
        assert!(db.get_hand_by_uid(2).unwrap().is_none());
        let sum = db.stats_summary().unwrap();
        assert_eq!(sum.total_hands, 1);
        assert_eq!(sum.tombstoned_hands, 1);

        // Verify order-independent membership hash
        assert_eq!(
            Database::compute_membership_hash(&[3, 1, 2, 1]),
            Database::compute_membership_hash(&[2, 3, 1])
        );
    }

    #[test]
    fn bulk_ingest_and_compaction_10k_hands() {
        let tmp = TempDbDir::new("bulk_10k");
        let mut db = Database::open_or_create(tmp.path()).unwrap();

        let make_batch = |start: usize, count: usize| -> Vec<CanonicalHand> {
            (start..start + count)
                .map(|i| {
                    make_sample_hand(
                        Room::Poker888,
                        &format!("BULK-{i}"),
                        1_700_500_000 + i as i64,
                        &format!("Reg_{}", i % 40),
                        "Ah Kh",
                        &format!("Fish_{}", i % 100),
                        "",
                        &format!("Nit_{}", i % 60),
                        "",
                        format!("888 Hand #BULK-{i}\nSeat 1: Reg_{}\n", i % 40),
                    )
                })
                .collect()
        };

        let b1 = make_batch(0, 5_000);
        let b2 = make_batch(5_000, 5_000);

        let t0 = Instant::now();
        let r1 = db.ingest_hands("bulk_1.txt", b1, vec![]).unwrap();
        let r2 = db.ingest_hands("bulk_2.txt", b2, vec![]).unwrap();
        let ingest_s = t0.elapsed().as_secs_f64();
        assert_eq!(r1.hands_inserted, 5_000);
        assert_eq!(r2.hands_inserted, 5_000);
        eprintln!(
            "10,000 hands ingested across 2 segments in {:.3} s ({:.0} hands/s)",
            ingest_s,
            10_000.0 / ingest_s.max(1e-6)
        );

        let reg0 = db.resolve_player_id(Room::Poker888, "Reg_0").unwrap().unwrap();
        assert_eq!(db.player_hand_count(reg0), 250);

        let comp = db.compact_segments().unwrap();
        assert_eq!(comp.segments_before, 2);
        assert_eq!(comp.segments_after, 1);
        assert_eq!(comp.hands_kept, 10_000);
        assert_eq!(comp.hands_purged, 0);

        // Spot-check raw text retrieval after compaction
        let sample = db.get_hand_by_uid(7_777).unwrap().unwrap();
        assert!(sample.raw_text.contains("BULK-7776"));
        let direct_raw = db
            .raw_text_by_location(sample.segment_id, sample.local_idx)
            .unwrap();
        assert_eq!(direct_raw, sample.raw_text);
    }

    #[test]
    fn v2_compression_bytes_per_hand_and_no_raw_mode() {
        let n_hands = 10_000usize;
        let make_6max_batch = || -> Vec<CanonicalHand> {
            (0..n_hands)
                .map(|i| {
                    let raw = format!(
                        "***** 888poker Hand History for Game {id} *****\n\
                         $0.50/$1.00 Blinds No Limit Holdem - *** 27 11 2026 12:00:00\n\
                         Table London 6 Max (Real Money)\n\
                         Seat 1 is the button\n\
                         Seat 1: Reg_{r1} ($100.00)\nSeat 2: Reg_{r2} ($100.00)\nSeat 3: Fish_{f1} ($80.00)\n\
                         Seat 4: Nit_{n1} ($100.00)\nSeat 5: Lag_{l1} ($120.00)\nSeat 6: Tag_{t1} ($95.00)\n\
                         Reg_{r2} posts small blind [$0.50]\nFish_{f1} posts big blind [$1.00]\n\
                         Dealt to Reg_{r1} [ Ah, Kh ]\n\
                         Nit_{n1} folds\nLag_{l1} folds\nTag_{t1} folds\n\
                         Reg_{r1} raises [$2.50]\nReg_{r2} folds\nFish_{f1} calls [$1.50]\n\
                         ** Dealing flop ** [ 7c, 6d, 2s ]\n\
                         Fish_{f1} checks\nReg_{r1} bets [$2.50]\nFish_{f1} raises [$7.00]\nReg_{r1} folds\n\
                         Fish_{f1} collected [$10.00]\n",
                        id = 500_000 + i,
                        r1 = i % 30,
                        r2 = (i + 1) % 30,
                        f1 = i % 80,
                        n1 = i % 50,
                        l1 = i % 40,
                        t1 = i % 45,
                    );
                    let raw_hand = RawParsedHand {
                        room: Room::Poker888,
                        room_hand_id: format!("888-6MAX-{i}"),
                        tournament_id: None,
                        table_name: "London 6 Max".into(),
                        game_type: GameType::Nlh,
                        format: GameFormat::Cash,
                        currency: Currency::Usd,
                        table_max: 6,
                        button_seat: 1,
                        timestamp_utc: 1_701_000_000 + (i as i64) * 3,
                        sb_units: 5_000,
                        bb_units: 10_000,
                        ante_units: 0,
                        straddle_units: 0,
                        buyin_cents: 0,
                        bounty_pool_cents: 0,
                        tournament_level: 0,
                        rake_units: 5_000,
                        splash_fee_units: 0,
                        splash_dropped_units: 0,
                        jackpot_units: 0,
                        cashout_fee_units: 0,
                        total_pot_reported: Some(100_000),
                        is_rit: false,
                        is_two_boards: false,
                        is_bomb_pot: false,
                        buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
                        seats: vec![
                            RawSeat {
                                seat_no: 1,
                                player_name: format!("Reg_{}", i % 30),
                                starting_stack: 1_000_000 + ((i % 7) as i64) * 10_000,
                                bounty: 0,
                                hole_cards: HoleCards::parse_tokens("Ah Kh"),
                                is_hero: true,
                                is_sitting_out: false,
                                showed_hand: false,
                                mucked_hand: false,
                            },
                            RawSeat {
                                seat_no: 2,
                                player_name: format!("Reg_{}", (i + 1) % 30),
                                starting_stack: 1_000_000,
                                bounty: 0,
                                hole_cards: HoleCards::EMPTY,
                                is_hero: false,
                                is_sitting_out: false,
                                showed_hand: false,
                                mucked_hand: false,
                            },
                            RawSeat {
                                seat_no: 3,
                                player_name: format!("Fish_{}", i % 80),
                                starting_stack: 800_000 + ((i % 5) as i64) * 20_000,
                                bounty: 0,
                                hole_cards: HoleCards::EMPTY,
                                is_hero: false,
                                is_sitting_out: false,
                                showed_hand: false,
                                mucked_hand: false,
                            },
                            RawSeat {
                                seat_no: 4,
                                player_name: format!("Nit_{}", i % 50),
                                starting_stack: 1_000_000,
                                bounty: 0,
                                hole_cards: HoleCards::EMPTY,
                                is_hero: false,
                                is_sitting_out: false,
                                showed_hand: false,
                                mucked_hand: false,
                            },
                            RawSeat {
                                seat_no: 5,
                                player_name: format!("Lag_{}", i % 40),
                                starting_stack: 1_200_000,
                                bounty: 0,
                                hole_cards: HoleCards::EMPTY,
                                is_hero: false,
                                is_sitting_out: false,
                                showed_hand: false,
                                mucked_hand: false,
                            },
                            RawSeat {
                                seat_no: 6,
                                player_name: format!("Tag_{}", i % 45),
                                starting_stack: 950_000,
                                bounty: 0,
                                hole_cards: HoleCards::EMPTY,
                                is_hero: false,
                                is_sitting_out: false,
                                showed_hand: false,
                                mucked_hand: false,
                            },
                        ],
                        events: vec![
                            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                            RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                            RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                            RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                            RawEvent {
                                actor_seat: 1,
                                street: Street::Preflop,
                                action: ActionKind::Raise,
                                amount: 25_000,
                                is_raise_to: true,
                                is_allin_marked: false,
                                board_idx: 0,
                                time_ms: 900 + ((i % 13) as u32) * 100,
                                synthesized: false,
                            },
                            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                            RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                            RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                            RawEvent::simple(1, Street::Flop, ActionKind::Bet, 25_000),
                            RawEvent {
                                actor_seat: 3,
                                street: Street::Flop,
                                action: ActionKind::Raise,
                                amount: 70_000,
                                is_raise_to: true,
                                is_allin_marked: false,
                                board_idx: 0,
                                time_ms: 1500,
                                synthesized: false,
                            },
                            RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                            RawEvent::simple(3, Street::Flop, ActionKind::UncalledReturn, 45_000),
                            RawEvent::simple(3, Street::Flop, ActionKind::Collect, 100_000),
                        ],
                        boards: {
                            let mut bs = BoardSet::EMPTY;
                            bs.set_board(
                                0,
                                &[
                                    Card::parse("7c").unwrap(),
                                    Card::parse("6d").unwrap(),
                                    Card::parse("2s").unwrap(),
                                ],
                            );
                            bs
                        },
                        raw_text: raw,
                    };
                    canonicalize_and_verify(raw_hand, 0, 0).unwrap()
                })
                .collect()
        };

        // 1. Without raw text (`store_raw_text = false`)
        let tmp_noraw = TempDbDir::new("v2_noraw_10k");
        {
            let mut db = Database::open_or_create(tmp_noraw.path()).unwrap();
            let r = db
                .ingest_hands_with_options(
                    "noraw_10k.txt",
                    make_6max_batch(),
                    vec![],
                    IngestOptions {
                        store_raw_text: false,
                    },
                )
                .unwrap();
            assert_eq!(r.hands_inserted, n_hands as u64);
        }
        let seg1_noraw = tmp_noraw.path().join("segments").join("seg_000001");
        assert!(!seg1_noraw.join("raw_blocks.zst").exists());
        assert!(!seg1_noraw.join("raw_index.bin").exists());

        let db_noraw = Database::open_read_only(tmp_noraw.path()).unwrap();
        let sum_noraw = db_noraw.stats_summary().unwrap();
        let bph_noraw = (sum_noraw.disk_bytes as f64) / (n_hands as f64);
        let seg_noraw_bytes = dir_disk_bytes(&seg1_noraw).unwrap();
        let seg_bph_noraw = (seg_noraw_bytes as f64) / (n_hands as f64);
        eprintln!(
            "[v2 10k 6-max NO-RAW] total_db={:.1} B/hand (segment={:.1} B/hand, total={:.2} MB)",
            bph_noraw,
            seg_bph_noraw,
            sum_noraw.disk_bytes as f64 / (1024.0 * 1024.0)
        );
        assert!(
            bph_noraw < 650.0,
            "v2 no-raw bytes/hand {bph_noraw:.1} exceeded 650 B/hand budget"
        );

        // Verify clean raw-text behavior when store_raw_text = false
        assert!(!db_noraw.segments()[0].has_raw_text());
        assert_eq!(db_noraw.segments()[0].read_raw_hand(0).unwrap(), "");
        assert_eq!(db_noraw.segments()[0].read_raw_hand_opt(0).unwrap(), None);
        assert_eq!(db_noraw.get_raw_hand_by_uid(1).unwrap(), None);
        assert!(!db_noraw.hand_has_raw_text(1));
        let h1 = db_noraw.get_hand_by_uid(1).unwrap().unwrap();
        assert!(h1.raw_text.is_empty());
        assert_eq!(h1.events.len(), 14);
        assert_eq!(h1.players.len(), 6);
        drop(db_noraw);

        // Verify compaction preserves no-raw-text mode
        {
            let mut db_rw = Database::open_or_create(tmp_noraw.path()).unwrap();
            let comp = db_rw.compact_segments().unwrap();
            assert_eq!(comp.hands_kept, n_hands as u64);
            assert!(!db_rw.segments()[0].has_raw_text());
        }

        // 2. With raw text (`store_raw_text = true`)
        let tmp_raw = TempDbDir::new("v2_raw_10k");
        {
            let mut db = Database::open_or_create(tmp_raw.path()).unwrap();
            let r = db
                .ingest_hands_with_options(
                    "raw_10k.txt",
                    make_6max_batch(),
                    vec![],
                    IngestOptions {
                        store_raw_text: true,
                    },
                )
                .unwrap();
            assert_eq!(r.hands_inserted, n_hands as u64);
        }
        let db_raw = Database::open_read_only(tmp_raw.path()).unwrap();
        let sum_raw = db_raw.stats_summary().unwrap();
        let bph_raw = (sum_raw.disk_bytes as f64) / (n_hands as f64);
        eprintln!(
            "[v2 10k 6-max WITH-RAW] total_db={:.1} B/hand (total={:.2} MB)",
            bph_raw,
            sum_raw.disk_bytes as f64 / (1024.0 * 1024.0)
        );
        assert!(
            bph_raw < 850.0,
            "v2 with-raw bytes/hand {bph_raw:.1} exceeded 850 B/hand budget"
        );
        assert!(db_raw.hand_has_raw_text(5_000));
        assert!(db_raw
            .get_raw_hand_by_uid(5_000)
            .unwrap()
            .unwrap()
            .contains("Game 504999"));
    }

    #[test]
    fn v1_backwards_compatibility_legacy_db() {
        let Ok(env_path) = std::env::var("PD_TEST_LEGACY_V1_DB") else {
            return;
        };
        let legacy_path = PathBuf::from(env_path);
        if !legacy_path.join("manifest.json").exists() {
            eprintln!(
                "skipping legacy v1 compat check: {} not found",
                legacy_path.display()
            );
            return;
        }
        let db = Database::open_read_only(&legacy_path).unwrap();
        assert_eq!(db.manifest().format_version, 1);
        let sum = db.stats_summary().unwrap();
        assert!(sum.total_hands > 8_000, "expected >8000 hands in legacy v1 db");
        assert!(
            db.segments().iter().all(|s| matches!(
                s.version(),
                SEGMENT_VERSION_V1 | SEGMENT_VERSION_V2 | SEGMENT_VERSION_V3
            )),
            "expected valid v1/v2/v3 segments in legacy v1 db"
        );

        // Verify v1 reads: get_hand_by_uid, for_each_player_hand, player_hands_slice, raw text
        let first_uid = db.segments()[0].hands()[0].hand_uid;
        let stored = db.get_hand_by_uid(first_uid).unwrap().unwrap();
        assert!(!stored.events.is_empty());
        assert!(!stored.players.is_empty());
        assert!(!stored.raw_text.is_empty());

        let first_pid = stored.players[0].player_id;
        let cnt = db.player_hand_count(first_pid);
        assert!(cnt > 0);
        let mut seen = 0u64;
        db.for_each_player_hand(first_pid, |item| {
            assert!(!item.events.is_empty());
            seen += 1;
        });
        assert_eq!(seen, cnt);

        // Also re-ingest all real hands from legacy v1 db into a fresh v2 DB (no-raw & with-raw)
        // to measure REAL multi-room bytes/hand!
        let tmp_v2 = TempDbDir::new("legacy_repack_v2");
        let seg_dir_noraw = tmp_v2.path().join("seg_noraw");
        let seg_dir_raw = tmp_v2.path().join("seg_raw");
        let mut w_noraw = SegmentWriter::with_options(&seg_dir_noraw, 1, 1, false);
        let mut w_raw = SegmentWriter::with_options(&seg_dir_raw, 2, 1, true);
        let mut real_count = 0u64;
        for seg in db.segments() {
            for (idx, &hand) in seg.hands().iter().enumerate() {
                let evs = seg.hand_events(&hand);
                let pls = seg.hand_players(idx as u32);
                let raw = seg.read_raw_hand(idx as u32).unwrap();
                w_noraw.push_hand(hand, evs, &pls, &raw);
                w_raw.push_hand(hand, evs, &pls, &raw);
                real_count += 1;
            }
        }
        w_noraw.finish().unwrap();
        w_raw.finish().unwrap();

        let bph_real_noraw = dir_disk_bytes(&seg_dir_noraw).unwrap() as f64 / real_count as f64;
        let bph_real_raw = dir_disk_bytes(&seg_dir_raw).unwrap() as f64 / real_count as f64;
        eprintln!(
            "[REAL legacy v1 ({real_count} hands) repacked to v2] no-raw={bph_real_noraw:.1} B/hand | with-raw={bph_real_raw:.1} B/hand"
        );
        assert!(
            bph_real_noraw < 650.0,
            "real legacy v2 no-raw {bph_real_noraw:.1} B/hand exceeded 650 B/hand"
        );
        assert!(
            bph_real_raw < 850.0,
            "real legacy v2 with-raw {bph_real_raw:.1} B/hand exceeded 850 B/hand"
        );

        // Verify bit-for-bit event & player_hand roundtrip on real v2/v3 segment!
        let r_noraw = SegmentReader::open(&seg_dir_noraw).unwrap();
        assert_eq!(r_noraw.version(), SEGMENT_VERSION);
        assert_eq!(r_noraw.hands().len() as u64, real_count);
        let h0 = r_noraw.hand(0).unwrap();
        let ev0_slice = r_noraw.hand_events(h0);
        let ev0_read = r_noraw.read_hand_events(h0).unwrap();
        assert_eq!(ev0_slice.len(), ev0_read.len());
        assert_eq!(
            bytemuck::cast_slice::<EventV2Rec, u8>(ev0_slice),
            bytemuck::cast_slice::<EventV2Rec, u8>(&ev0_read)
        );
    }

    #[test]
    fn streaming_chunked_upload_and_incremental_player_summary() {
        let tmp = TempDbDir::new("streaming_upload");
        let mut db = Database::open_or_create(tmp.path()).unwrap();

        let upload_id = db
            .begin_streaming_upload(
                "huge_archive.zip",
                IngestOptions {
                    store_raw_text: false,
                },
            )
            .unwrap();
        assert_eq!(upload_id, 1);

        // Chunk 1: 300 hands (spans > 1 event block of 256 hands!)
        let chunk1: Vec<CanonicalHand> = (0..300)
            .map(|i| {
                make_sample_hand(
                    Room::Poker888,
                    &format!("STREAM-{i}"),
                    1_702_000_000 + i as i64,
                    "Hero",
                    "Ah Kh",
                    "Bob",
                    "",
                    "Charlie",
                    "",
                    format!("raw {i}"),
                )
            })
            .collect();
        let c1 = db
            .append_upload_chunk(
                upload_id,
                chunk1,
                vec![(
                    "888poker".into(),
                    "bad chunk1".into(),
                    QuarantineReason::InvalidBigBlind,
                )],
            )
            .unwrap();
        assert_eq!(c1.chunk_index, 1);
        assert_eq!(c1.segment_id, Some(1));
        assert_eq!(c1.hands_inserted, 300);
        assert_eq!(c1.hands_quarantined, 1);

        // Chunk 2: 1 duplicate of STREAM-0 with Charlie's cards + 200 fresh hands
        let mut chunk2 = vec![make_sample_hand(
            Room::Poker888,
            "STREAM-0",
            1_702_000_000,
            "Hero",
            "",
            "Bob",
            "",
            "Charlie",
            "Qs Qd",
            "dup".into(),
        )];
        for i in 300..500 {
            chunk2.push(make_sample_hand(
                Room::Poker888,
                &format!("STREAM-{i}"),
                1_702_000_000 + i as i64,
                "Hero",
                "As Ad",
                "Bob",
                "",
                "Charlie",
                "",
                format!("raw {i}"),
            ));
        }
        let c2 = db.append_upload_chunk(upload_id, chunk2, vec![]).unwrap();
        assert_eq!(c2.chunk_index, 2);
        assert_eq!(c2.segment_id, Some(2));
        assert_eq!(c2.hands_inserted, 200);
        assert_eq!(c2.hands_deduped, 1);
        assert_eq!(c2.cards_merged, 1);

        let receipt = db.finish_streaming_upload(upload_id).unwrap();
        assert_eq!(receipt.upload_id, 1);
        assert_eq!(receipt.hands_parsed, 501);
        assert_eq!(receipt.hands_inserted, 500);
        assert_eq!(receipt.hands_deduped, 1);
        assert_eq!(receipt.cards_merged, 1);
        assert_eq!(receipt.hands_quarantined, 1);
        assert_eq!(db.segments().len(), 2);

        // Verify incremental `player_summary` matches exact hand stats
        let hero_id = db.resolve_player_id(Room::Poker888, "Hero").unwrap().unwrap();
        let charlie_id = db
            .resolve_player_id(Room::Poker888, "Charlie")
            .unwrap()
            .unwrap();
        let hero_sum = db.get_player_summary(hero_id).unwrap().unwrap();
        assert_eq!(hero_sum.hands, 500);
        assert_eq!(hero_sum.vpip_opps, 500);
        assert_eq!(hero_sum.vpip_count, 500);
        assert_eq!(hero_sum.pfr_count, 500);
        assert_eq!(hero_sum.saw_flop_count, 500);
        assert!((hero_sum.net_bb_sum - (-5.0 * 500.0)).abs() < 1e-6);

        let charlie_sum = db.get_player_summary(charlie_id).unwrap().unwrap();
        assert_eq!(charlie_sum.hands, 500);
        assert_eq!(charlie_sum.wwsf_count, 500);
        assert!((charlie_sum.net_bb_sum - (5.0 * 500.0)).abs() < 1e-6);

        // Add a second upload via streaming + cancel WITH rollback -> verify summary stays exact
        let u2 = db
            .begin_streaming_upload("cancelled.txt", IngestOptions::default())
            .unwrap();
        let extra = vec![make_sample_hand(
            Room::Poker888,
            "STREAM-EXTRA",
            1_702_999_999,
            "Hero",
            "Kc Kd",
            "NewFish",
            "",
            "Charlie",
            "",
            "extra".into(),
        )];
        db.append_upload_chunk(u2, extra, vec![]).unwrap();
        assert_eq!(db.get_player_summary(hero_id).unwrap().unwrap().hands, 501);
        let new_fish = db
            .resolve_player_id(Room::Poker888, "NewFish")
            .unwrap()
            .unwrap();
        assert_eq!(db.get_player_summary(new_fish).unwrap().unwrap().hands, 1);

        for selection in [vec![hero_id, hero_id], vec![hero_id, new_fish, u64::MAX]] {
            let batch = db.get_player_summaries_batch(&selection).unwrap();
            for pid in selection {
                assert_eq!(batch.get(&pid).copied(), db.get_player_summary(pid).unwrap());
            }
            assert!(!batch.contains_key(&charlie_id));
        }

        let _ = db.cancel_streaming_upload(u2, true).unwrap();
        assert_eq!(db.get_player_summary(hero_id).unwrap().unwrap().hands, 500);
        assert!(db.get_player_summary(new_fish).unwrap().is_none());

        // Rollback upload 1 -> all summaries drop to 0 rows!
        assert!(db.rollback_upload(1).unwrap());
        assert_eq!(db.count_player_summaries().unwrap(), 0);
        assert!(db.get_player_summary(hero_id).unwrap().is_none());
    }

    #[test]
    fn player_summary_100k_players_query_under_5ms() {
        let tmp = TempDbDir::new("summary_100k");
        let mut db = Database::open_or_create(tmp.path()).unwrap();

        let n_players = 100_000usize;
        let missing: Vec<(u8, String)> = (0..n_players)
            .map(|i| (Room::Poker888 as u8, format!("P888_{i:06}")))
            .collect();
        let resolved = db.meta.ensure_players_batch(&missing).unwrap();
        let rows: Vec<(u64, PlayerSummaryDelta)> = resolved
            .iter()
            .enumerate()
            .map(|(i, &(_, _, pid))| {
                let hands = ((i * 37) % 50_000 + 1) as i64;
                let vpip_opps = hands;
                let vpip_count = hands / 4;
                let pfr_count = hands / 5;
                let net_bb = ((i as i64 % 2001) - 1000) as f64 * 1.5;
                (
                    pid,
                    PlayerSummaryDelta {
                        hands,
                        vpip_opps,
                        vpip_count,
                        pfr_count,
                        three_bet_opps: hands / 3,
                        three_bet_count: hands / 30,
                        saw_flop_count: hands / 4,
                        wtsd_count: hands / 12,
                        wwsf_count: hands / 8,
                        won_sd_count: hands / 24,
                        net_bb_sum: net_bb,
                        ev_bb_sum: net_bb * 0.95,
                    },
                )
            })
            .collect();
        db.meta.replace_all_player_summaries(&rows).unwrap();
        assert_eq!(db.count_player_summaries().unwrap(), n_players as u64);

        // Warm up SQLite page cache once
        let _ = db
            .query_player_summaries(&PlayerSummaryQuery::default())
            .unwrap();

        let sorts = ["hands", "net_bb", "ev_bb"];
        for sort in sorts {
            let mut times_ms = Vec::with_capacity(5);
            for _ in 0..5 {
                let t0 = Instant::now();
                let page = db
                    .query_player_summaries(&PlayerSummaryQuery {
                        room_id: None,
                        name_contains: None,
                        min_hands: None,
                        sort_by: sort,
                        limit: 50,
                        offset: 0,
                    })
                    .unwrap();
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(page.total, n_players as u64);
                assert_eq!(page.rows.len(), 50);
                times_ms.push(ms);
            }
            let mean_ms = times_ms.iter().sum::<f64>() / times_ms.len() as f64;
            let min_ms = times_ms.iter().copied().fold(f64::INFINITY, f64::min);
            let max_ms = times_ms.iter().copied().fold(0.0f64, f64::max);
            eprintln!(
                "[player_summary 100k sort={sort}] n=5, mean={mean_ms:.3} ms, min..max={min_ms:.3}..{max_ms:.3} ms"
            );
            assert!(
                mean_ms < 5.0,
                "100k player_summary sort={sort} exceeded 5ms target: mean={mean_ms:.3}ms"
            );
        }
    }

    #[test]
    fn global_config_store_zstd_popups_and_zero_autoseed() {
        let tmp = TempDbDir::new("global_cfg");
        let cfg_path = tmp.path().join("config.sqlite");
        let mut store = GlobalConfigStore::open_or_create(&cfg_path).unwrap();

        assert_eq!(store.sqlite_journal_mode().unwrap().to_lowercase(), "wal");
        // Zero popups auto-seeded by default!
        assert_eq!(store.count_popups().unwrap(), 0);
        assert!(store.list_popups().unwrap().is_empty());
        assert!(store.list_popup_summaries().unwrap().is_empty());

        // Construct a realistic ~1.8 MB H2N3-like popup JSON payload and verify zstd compression!
        let mut big_json = String::with_capacity(2_000_000);
        big_json.push_str(r#"{"name":"SamplePopup","pages":["#);
        for p in 0..70 {
            if p > 0 {
                big_json.push(',');
            }
            big_json.push_str(&format!(r#"{{"id":"page_{p}","title":"Sheet {p}","cells":["#));
            for c in 0..180 {
                if c > 0 {
                    big_json.push(',');
                }
                big_json.push_str(&format!(
                    r##"{{"row":{},"col":{},"stat_id":"h2n:{}","style":{{"bg":"#1a1d20","fg":"#efebe4","align":"center"}}}}"##,
                    c / 12,
                    c % 12,
                    (p * 180 + c) % 4500
                ));
            }
            big_json.push_str("]}");
        }
        big_json.push_str("]}");
        let raw_len = big_json.len();

        let rec = store
            .upsert_popup("SamplePopup", "h2n3", &big_json, r##"{"bg":"#111315"}"##)
            .unwrap();
        assert_eq!(rec.layout_json, big_json);

        let summaries = store.list_popup_summaries().unwrap();
        assert_eq!(summaries.len(), 1);
        let comp_len = summaries[0].layout_comp_len as usize;
        let ratio = (raw_len as f64) / (comp_len.max(1) as f64);
        eprintln!(
            "[GlobalConfigStore zstd popup] raw={} B -> compressed={} B ({:.1}x ratio, sqlite={} B)",
            raw_len,
            comp_len,
            ratio,
            store.disk_bytes()
        );
        assert!(
            ratio >= 8.0,
            "expected >= 8x zstd popup compression ratio, got {ratio:.2}x ({raw_len} -> {comp_len})"
        );

        let fetched = store.get_popup(rec.popup_id).unwrap().unwrap();
        assert_eq!(fetched.layout_json, big_json);

        // Custom stats CRUD
        let cs = store
            .upsert_custom_stat(
                "CUSTOM_XR_FLOP",
                "Flop Check-Raise",
                "postflop",
                r#"{"street":"flop","action":"raise"}"#,
            )
            .unwrap();
        assert_eq!(cs.stat_id, "CUSTOM_XR_FLOP");
        assert_eq!(store.list_custom_stats(Some("postflop")).unwrap().len(), 1);
        assert!(store.delete_custom_stat("CUSTOM_XR_FLOP").unwrap());

        // Settings helpers
        store
            .set_h2n_config_dir(r"C:\Program Files\Hand2Note\Config")
            .unwrap();
        assert_eq!(
            store.get_h2n_config_dir().unwrap().as_deref(),
            Some(r"C:\Program Files\Hand2Note\Config")
        );
        let recents = store.push_recent_db(r"D:\db\main.pddb", 10).unwrap();
        assert_eq!(recents, vec![r"D:\db\main.pddb"]);
        let recents2 = store.push_recent_db(r"E:\db\mtt.pddb", 10).unwrap();
        assert_eq!(recents2, vec![r"E:\db\mtt.pddb", r"D:\db\main.pddb"]);
        assert_eq!(
            store.get_last_db_path().unwrap().as_deref(),
            Some(r"E:\db\mtt.pddb")
        );

        // Script presets CRUD
        let preset = store
            .upsert_script_preset(
                "River Overbet Study",
                "distribution",
                "scripts/river_overbet.py",
                r#"{"min_pct":125}"#,
                "River overbet EV by board texture",
            )
            .unwrap();
        assert_eq!(
            store
                .get_script_preset(preset.preset_id)
                .unwrap()
                .unwrap()
                .name,
            "River Overbet Study"
        );
        assert_eq!(store.list_script_presets(None).unwrap().len(), 1);
        assert!(store.delete_script_preset(preset.preset_id).unwrap());
    }

    #[test]
    fn dedup_masks_legacy_backfill_fast_skip_one_card_overlay_and_compaction() {
        let tmp = TempDbDir::new("dedup_masks_v507");
        let mut db = Database::open_or_create(tmp.path()).unwrap();

        // Hand 1: Alice shows ONLY 1 card ("Ah") at showdown; Bob has no exposed cards.
        let h1 = make_sample_hand(
            Room::CoinPoker,
            "CP-MASK-1",
            1_700_200_000,
            "Alice",
            "Ah",
            "Bob",
            "",
            "Charlie",
            "",
            "CoinPoker Hand #CP-MASK-1\n".into(),
        );
        let h2 = make_sample_hand(
            Room::CoinPoker,
            "CP-MASK-2",
            1_700_200_100,
            "Alice",
            "As Ks",
            "Bob",
            "Qd Qc",
            "Charlie",
            "",
            "CoinPoker Hand #CP-MASK-2\n".into(),
        );
        let dk1 = compute_hand_dedup_key(Room::CoinPoker, &h1.room_hand_id);
        let dk2 = compute_hand_dedup_key(Room::CoinPoker, &h2.room_hand_id);
        let r1 = db.ingest_hands("base.txt", vec![h1, h2], vec![]).unwrap();
        assert_eq!(r1.hands_inserted, 2);
        drop(db);

        // Simulate a legacy pre-v5.0.7 DB by deleting `dedup_masks.bin`!
        let masks_path = tmp.path().join("dedup_masks.bin");
        let _ = std::fs::remove_file(&masks_path);
        assert!(!masks_path.exists());

        let mut db = Database::open_or_create(tmp.path()).unwrap();
        let handle = db.prepare_dedup_prefilter().unwrap();
        assert!(masks_path.exists(), "legacy DB must auto-backfill dedup_masks.bin");

        // Hand 2 already has Alice(seat 1) + Bob(seat 2) full 2-card hands -> fast-skip identical!
        let bit1 = 1u64 << 1;
        let bit2 = 1u64 << 2;
        let bit3 = 1u64 << 3;
        assert!(handle.can_fast_skip_duplicate(dk2, bit1 | bit2));
        assert!(handle.can_fast_skip_duplicate(dk2, 0));
        // If Charlie (seat 3) now has full cards, cannot fast-skip!
        assert!(!handle.can_fast_skip_duplicate(dk2, bit3));
        // Hand 1 had only 1 card for Alice (NOT full 2-card hand) -> incoming 2-card Alice MUST NOT fast-skip!
        assert!(!handle.can_fast_skip_duplicate(dk1, bit1));
        // Hand 1 with 0 incoming cards CAN fast-skip!
        assert!(handle.can_fast_skip_duplicate(dk1, 0));
        drop(handle);

        // Overlay 2-card Hero hand for Alice on Hand 1 -> MUST merge cards and bump db_snapshot_sig!
        let sig_before = db.db_snapshot_sig();
        let h1_hero = make_sample_hand(
            Room::CoinPoker,
            "CP-MASK-1",
            1_700_200_000,
            "Alice",
            "Ah Kh",
            "Bob",
            "",
            "Charlie",
            "",
            "CoinPoker Hand #CP-MASK-1 hero\n".into(),
        );
        let r2 = db.ingest_hands("hero_overlay.txt", vec![h1_hero.clone()], vec![]).unwrap();
        assert_eq!(r2.hands_deduped, 1);
        assert_eq!(r2.cards_merged, 1);
        let sig_after_overlay = db.db_snapshot_sig();
        assert_ne!(sig_before, sig_after_overlay, "overlay merge must bump snapshot sig");

        // Now rolling back the overlay upload invalidates masks & bumps snapshot sig so re-import can re-merge!
        assert!(db.rollback_upload(r2.upload_id).unwrap());
        let sig_after_rb = db.db_snapshot_sig();
        assert_ne!(sig_after_overlay, sig_after_rb, "overlay rollback must bump snapshot sig");

        let handle_rb = db.prepare_dedup_prefilter().unwrap();
        assert!(!handle_rb.can_fast_skip_duplicate(dk1, bit1), "rolled-back overlay seat must not fast-skip");
        drop(handle_rb);

        // Re-merge overlay and compact segments -> masks must remain aligned after compaction!
        let r3 = db.ingest_hands("hero_overlay_2.txt", vec![h1_hero], vec![]).unwrap();
        assert_eq!(r3.cards_merged, 1);
        let _rep = db.compact_segments().unwrap();

        let handle_post = db.prepare_dedup_prefilter().unwrap();
        assert!(handle_post.can_fast_skip_duplicate(dk1, bit1), "compacted DB must keep merged mask aligned");
        assert!(handle_post.can_fast_skip_duplicate(dk2, bit1 | bit2));
        assert!(!handle_post.can_fast_skip_duplicate(dk2, bit3));
    }

    #[test]
    fn active_upload_lockout_quarantine_dedup_and_zero_hand_cancel() {
        let tmp = TempDbDir::new("lockout_quarantine_v507");
        let mut db = Database::open_or_create(tmp.path()).unwrap();

        // 1) Ingest one real hand + one quarantined hand
        let h1 = make_sample_hand(
            Room::PokerStars,
            "PS-LOCK-1",
            1_700_300_000,
            "Hero",
            "Ac Ad",
            "Villain",
            "Kc Kd",
            "Third",
            "",
            "PokerStars Hand #PS-LOCK-1\n".into(),
        );
        let q1 = (
            "pokerstars".to_string(),
            "PokerStars Hand #BROKEN-1\nSeat 1: Hero".to_string(),
            QuarantineReason::ParseError("bad header".into()),
        );
        let r1 = db.ingest_hands("pack1.txt", vec![h1.clone()], vec![q1.clone()]).unwrap();
        assert_eq!(r1.hands_inserted, 1);
        assert_eq!(r1.hands_quarantined, 1);
        assert_eq!(db.meta.count_quarantine().unwrap(), 1);

        // Re-importing the exact same broken hand must deduplicate quarantine fingerprint (stays 1, not 2!)
        let r2 = db.ingest_hands("pack1_again.txt", vec![h1], vec![q1]).unwrap();
        assert_eq!(r2.hands_deduped, 1);
        assert_eq!(r2.hands_quarantined, 0);
        assert_eq!(db.meta.count_quarantine().unwrap(), 1);

        // 2) Active upload lockout: begin_streaming_upload blocks rollback_upload & compact_segments with Busy!
        let active_uid = db
            .begin_streaming_upload("in_flight.txt", IngestOptions::default())
            .unwrap();
        assert!(matches!(db.rollback_upload(r1.upload_id), Err(StorageError::Busy(_))));
        assert!(matches!(db.compact_segments(), Err(StorageError::Busy(_))));

        // Cancelling a 0-hand upload deletes the empty upload record cleanly
        db.cancel_streaming_upload(active_uid, false).unwrap();
        let uploads = db.list_uploads().unwrap();
        assert!(!uploads.iter().any(|u| u.upload_id == active_uid));

        // Once active upload finishes, rollback works normally and hides its quarantine rows from live count!
        assert!(db.rollback_upload(r1.upload_id).unwrap());
        assert_eq!(db.meta.count_quarantine().unwrap(), 0);
        assert!(db.list_quarantine(None, 50, 0).unwrap().is_empty());
    }

    #[test]
    fn multi_player_ephemeral_and_reusable_block_readers_match_baseline() {
        let tmp = TempDbDir::new("multi_player_reusable_v5025");
        let mut db = Database::open_or_create(tmp.path()).unwrap();

        // Ingest 320 hands across 2 segments so we exercise multiple 256-hand event blocks & multiple segments
        let mut batch1 = Vec::new();
        let mut batch2 = Vec::new();
        for i in 0..320u32 {
            let p1 = format!("Reg_{}", i % 12);
            let p2 = format!("Fish_{}", (i + 3) % 12);
            let p3 = format!("Nit_{}", (i + 7) % 12);
            let h = make_sample_hand(
                Room::PokerStars,
                &format!("PS-MP-{i}"),
                1_700_500_000 + (i as i64) * 10,
                &p1,
                "Ah Kh",
                &p2,
                "Qd Qc",
                &p3,
                "",
                format!("PokerStars Hand #PS-MP-{i}\n"),
            );
            if i < 270 {
                batch1.push(h);
            } else {
                batch2.push(h);
            }
        }
        db.ingest_hands("seg1.txt", batch1, vec![]).unwrap();
        db.ingest_hands("seg2.txt", batch2, vec![]).unwrap();
        assert_eq!(db.segments().len(), 2);

        // Collect a multi-player alias across half of the pool
        let mut members: Vec<(u64, Option<i64>, Option<i64>)> = Vec::new();
        for k in 0..6 {
            if let Some(pid) = db.resolve_player_id(Room::PokerStars, &format!("Reg_{k}")).unwrap() {
                members.push((pid, None, None));
            }
            if let Some(pid) = db.resolve_player_id(Room::PokerStars, &format!("Fish_{k}")).unwrap() {
                members.push((pid, None, None));
            }
        }
        assert!(members.len() >= 8);

        let mut reuse_players_buf: Vec<PlayerHandRec> = Vec::new();
        let mut reuse_blk_buf: Vec<PlayerHandRec> = Vec::new();
        let mut reuse_ev_buf: Vec<EventV2Rec> = Vec::new();

        for seg in db.segments() {
            // 1. `read_multi_player_hands_ephemeral` (serial & parallel) == sum of `read_player_hands_ephemeral`
            let mut expected = Vec::new();
            for &(pid, _, _) in &members {
                expected.extend(seg.read_player_hands_ephemeral(pid).unwrap());
            }
            expected.sort_unstable_by_key(|r| (r.hand_local_idx, r.player_id, r.seat_idx));

            for par in [false, true] {
                let mut got = seg
                    .read_multi_player_hands_ephemeral(&members, 0, par, |_, _, _| true)
                    .unwrap();
                got.sort_unstable_by_key(|r| (r.hand_local_idx, r.player_id, r.seat_idx));
                assert_eq!(got.len(), expected.len(), "parallel={par}");
                for (a, b) in got.iter().zip(expected.iter()) {
                    assert_eq!(a.hand_uid, b.hand_uid);
                    assert_eq!(a.player_id, b.player_id);
                    assert_eq!(a.seat_idx, b.seat_idx);
                    assert_eq!(a.preflop_flags, b.preflop_flags);
                }
            }

            // 2. `read_all_player_hands_into` & `for_each_player_block_into` == `read_all_player_hands_ephemeral`
            let all_ref = seg.read_all_player_hands_ephemeral().unwrap();
            let got_len = seg.read_all_player_hands_into(&mut reuse_players_buf).unwrap();
            assert_eq!(got_len, all_ref.len());
            for (a, b) in reuse_players_buf[..got_len].iter().zip(all_ref.iter()) {
                assert_eq!(a.hand_uid, b.hand_uid);
                assert_eq!(a.player_id, b.player_id);
                assert_eq!(a.seat_idx, b.seat_idx);
            }

            let mut streamed = Vec::new();
            seg.for_each_player_block_into(&mut reuse_blk_buf, |blk| {
                streamed.extend_from_slice(blk);
            })
            .unwrap();
            assert_eq!(streamed.len(), all_ref.len());

            // 3. `read_event_block_into` == `read_event_block_ephemeral` across every block
            for b in 0..seg.event_block_count() {
                let ep = seg.read_event_block_ephemeral(b).unwrap().unwrap();
                let ri = seg.read_event_block_into(b, &mut reuse_ev_buf).unwrap().unwrap();
                assert_eq!((ri.0, ri.1, ri.2, ri.3), (ep.0, ep.1, ep.2, ep.3.len()));
                for (a, b_ev) in reuse_ev_buf[..ri.3].iter().zip(ep.3.iter()) {
                    assert_eq!(a.actor_seat, b_ev.actor_seat);
                    assert_eq!(a.action, b_ev.action);
                    assert_eq!(a.amount, b_ev.amount);
                }
            }
        }
    }

    #[test]
    fn v5027_tournament_hashes_backfill_cancel_and_player_dedup_lookup() {
        let tmp = TempDbDir::new("v5027_storage");
        let mut db = Database::open_or_create(tmp.path()).unwrap();

        // 1. Cash segment must NOT write `tournament_hashes.bin`
        let cash_hand = make_sample_hand(
            Room::PokerStars,
            "PS-CASH-1",
            1_700_600_000,
            "Alice",
            "Ah Kh",
            "Bob",
            "",
            "Charlie",
            "",
            "PokerStars Hand #PS-CASH-1: Hold'em No Limit ($0.50/$1.00 USD)\n".into(),
        );
        db.ingest_hands("cash.txt", vec![cash_hand], vec![]).unwrap();
        assert!(!db.segments()[0].has_tournament_hashes());
        assert_eq!(db.segments()[0].tournament_hash(0), 0);

        // 2. Tournament hand writes `tournament_hashes.bin` and preserves it across compaction
        let mut mtt1 = make_sample_hand(
            Room::PokerStars,
            "PS-MTT-1",
            1_700_600_100,
            "Alice",
            "As Ad",
            "Bob",
            "",
            "Charlie",
            "",
            "PokerStars Hand #PS-MTT-1: Tournament #987654321, $10+$1 USD Hold'em No Limit\n".into(),
        );
        mtt1.hand_rec.format = GameFormat::Mtt as u8;
        mtt1.tournament_id = Some("987654321".to_string());
        let expected_h1 = compute_tournament_hash(Room::PokerStars, "987654321");
        assert_ne!(expected_h1, 0);

        db.ingest_hands("mtt1.txt", vec![mtt1], vec![]).unwrap();
        assert!(db.segments()[1].has_tournament_hashes());
        assert_eq!(db.segments()[1].tournament_hash(0), expected_h1);

        // 3. Simulate legacy MTT segment without `tournament_hashes.bin` and backfill from raw headers
        let mut wina_mtt = make_sample_hand(
            Room::Winamax,
            "2198537146421215233-1-1654321000",
            1_700_600_200,
            "Alice",
            "Ks Kd",
            "Bob",
            "",
            "Charlie",
            "",
            "Winamax Poker - Tournament \"AFTER WORK\" buyIn: 18€ + 2€ level: 1 - HandId: #2198537146421215233-1-1654321000\nTable: 'AFTER WORK(512034707)#0001 (6-max)' 6-max (real money) Seat #1 is the button\n".into(),
        );
        wina_mtt.hand_rec.format = GameFormat::Mtt as u8;
        wina_mtt.tournament_id = None; // simulate pre-v5.0.27 ingest
        let r_wina = db.ingest_hands("wina.txt", vec![wina_mtt], vec![]).unwrap();
        assert!(!db.segments()[2].has_tournament_hashes());

        let bf = db.backfill_tournament_hashes().unwrap();
        assert_eq!(bf.segments_written, 1);
        assert_eq!(bf.hands_tagged, 1);
        assert!(db.segments()[2].has_tournament_hashes());
        assert_eq!(
            db.segments()[2].tournament_hash(0),
            compute_tournament_hash(Room::Winamax, "512034707")
        );

        // 3b. In-place Windows mmap-safe header backfill (`backfill_hand_headers`)
        let mut legacy_gg = make_sample_hand(
            Room::GGPoker,
            "TM777666",
            1_700_000_500,
            "Alice",
            "As Kd",
            "Bob",
            "",
            "Charlie",
            "",
            "Poker Hand #TM777666: Tournament #777, MEGA to $525 Bounty Hunters Hold'em No Limit - Level1(50/100)\nTable '777 1' 6-max Seat #1 is the button\n".into(),
        );
        legacy_gg.hand_rec.format = GameFormat::Pko as u8;
        legacy_gg.hand_rec.buyin_cents = 52500;
        legacy_gg.hand_rec.buyin_currency = Currency::Usd as u8;
        legacy_gg.hand_rec.flags |= hand_flags::HAS_PKO | hand_flags::BUYIN_KNOWN;
        db.ingest_hands("gg_sat_legacy.txt", vec![legacy_gg], vec![]).unwrap();
        let sig_before = db.db_snapshot_sig();
        let hbf = db
            .backfill_hand_headers(|room, raw, existing| {
                if room == Room::GGPoker && raw.contains("MEGA to $525") {
                    Some((
                        GameFormat::Satellite as u8,
                        0,
                        0,
                        Currency::Chips as u8,
                        existing.flags & !(hand_flags::HAS_PKO | hand_flags::BUYIN_KNOWN),
                    ))
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(hbf.segments_written, 1);
        assert_eq!(hbf.hands_updated, 1);
        assert_ne!(db.db_snapshot_sig(), sig_before);
        let seg3 = &db.segments()[3];
        assert_eq!(seg3.hands()[0].format, GameFormat::Satellite as u8);
        assert_eq!(seg3.hands()[0].buyin_cents, 0);
        assert_eq!(seg3.hands()[0].flags & hand_flags::HAS_PKO, 0);
        assert_eq!(seg3.hands()[0].flags & hand_flags::BUYIN_KNOWN, 0);
        assert_eq!(seg3.header().format_mask, 1u32 << (GameFormat::Satellite as u32));
        // Second call is idempotent (0 writes)
        let hbf2 = db.backfill_hand_headers(|_, _, _| None).unwrap();
        assert_eq!(hbf2.segments_written, 0);

        // 4. Compaction preserves tournament hashes
        db.compact_segments().unwrap();
        assert_eq!(db.segments().len(), 1);
        assert!(db.segments()[0].has_tournament_hashes());
        assert_eq!(db.segments()[0].tournament_hash(0), 0);
        assert_eq!(db.segments()[0].tournament_hash(1), expected_h1);
        assert_eq!(
            db.segments()[0].tournament_hash(2),
            compute_tournament_hash(Room::Winamax, "512034707")
        );

        // 5. Fast CSR player dedup lookup respects tombstones
        let alice_wina = db.resolve_player_id(Room::Winamax, "Alice").unwrap().unwrap();
        let wina_key = compute_hand_dedup_key(Room::Winamax, "2198537146421215233-1-1654321000");
        let mut keys = HashSet::new();
        keys.insert(wina_key);
        let found = db.lookup_hand_uids_by_dedup_keys_for_players(&[alice_wina], &keys);
        assert_eq!(found.len(), 1);
        db.rollback_upload(r_wina.upload_id).unwrap();
        let after_rb = db.lookup_hand_uids_by_dedup_keys_for_players(&[alice_wina], &keys);
        assert!(after_rb.is_empty());

        // 6. Cooperative cancel in `open_or_create_with_progress`
        drop(db);
        let progress = Arc::new(DbOpenProgress::default());
        progress.cancel.store(true, Ordering::Relaxed);
        let res = Database::open_or_create_with_progress(tmp.path(), Some(progress));
        assert!(matches!(res, Err(StorageError::Cancelled)));
    }

    #[test]
    fn player_summary_excludes_preflop_allin_from_wtsd_wwsf_and_matches_segment_rebuild() {
        let tmp = TempDbDir::new("summary_allin_pf");
        let mut db = Database::open_or_create(tmp.path()).unwrap();

        // 1) Preflop all-in with full 5-card board (zero postflop decisions):
        // saw_flop = true, went_to_sd = true, won_any_pot = true,
        // MUST NOT inflate `saw_flop_count` / `wtsd_count` / `won_sd_count` / `wwsf_count`!
        let mut ai_pf = make_sample_hand(
            Room::PokerStars,
            "AIPF-1",
            1_703_000_000,
            "Hero",
            "As Ad",
            "Bob",
            "Ks Kd",
            "Charlie",
            "",
            "ai pf".into(),
        );
        ai_pf.hand_rec.board_lens[0] = 5;
        ai_pf.events = vec![EventV2Rec {
            actor_seat: 0,
            street: 0,
            action: ActionKind::AllIn as u8,
            action_num_on_street: 1,
            active_players_with_chips: 2,
            players_in_pot: 2,
            aggressor_seat: 0,
            board_idx: 0,
            flags: pd_model::ev_flags::STRICT_ALLIN | pd_model::ev_flags::IS_AGGRESSIVE,
            time_ms: 0,
            amount: 100_000,
            total_street_bet: 100_000,
            effective_amount: 100_000,
            pot_before: 15_000,
            street_initial_pot: 15_000,
            prev_bet_increment: 10_000,
            own_stack_before: 100_000,
            eff_stack_at_decision: 100_000,
            eff_stack_vpiped: 100_000,
            actor_invested_before: 0,
        }];
        for p in &mut ai_pf.players {
            p.rec.preflop_flags |=
                pf_flags::VPIP | pf_flags::SAW_FLOP | pf_flags::WENT_TO_SD | pf_flags::WON_AT_SD | pf_flags::WWSF_WON;
        }

        // 2) Normal postflop hand reaching showdown (contains Flop/River decisions -> MUST count!)
        let mut postflop = make_sample_hand(
            Room::PokerStars,
            "POST-2",
            1_703_000_100,
            "Hero",
            "Ah Kh",
            "Bob",
            "",
            "Charlie",
            "",
            "postflop".into(),
        );
        postflop.hand_rec.board_lens[0] = 5;
        postflop.players[0].rec.preflop_flags |=
            pf_flags::WENT_TO_SD | pf_flags::WON_AT_SD | pf_flags::WWSF_WON;
        db.ingest_hands("summary.txt", vec![ai_pf, postflop], vec![]).unwrap();

        let pid_hero = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let h_row = db.get_player_summary(pid_hero).unwrap().unwrap();
        assert_eq!(h_row.hands, 2);
        assert_eq!(h_row.saw_flop_count, 1, "only the non-allin-pf postflop hand counts toward saw_flop_count");
        assert_eq!(h_row.wtsd_count, 1);
        assert_eq!(h_row.wwsf_count, 1);

        // Rebuild via `SegmentReader::compute_player_summary_deltas` and confirm 100% parity!
        db.rebuild_player_summary().unwrap();
        let h_row2 = db.get_player_summary(pid_hero).unwrap().unwrap();
        assert_eq!(h_row2.saw_flop_count, h_row.saw_flop_count);
        assert_eq!(h_row2.wtsd_count, h_row.wtsd_count);
        assert_eq!(h_row2.wwsf_count, h_row.wwsf_count);
    }

    #[test]
    fn bulochka_study_sets_crud_upload_sync_and_eval_cache_preservation() {
        let dir = TempDbDir::new("pd_storage_study_sets");
        let db = Database::open_or_create(&dir.0).unwrap();

        let eval_row = BulochkaHandEvalRecord {
            hand_uid: 101,
            hero_player_id: 7,
            source: "evaluate".to_string(),
            worst_zone: "ok".to_string(),
            primary_topic: "3BP".to_string(),
            primary_street: "river".to_string(),
            hero_dec_index: 2,
            min_hero_prob: 0.72,
            reviewed: false,
            starred: false,
            payload_json: "{\"hand_id\":\"H101\",\"source\":\"evaluate\",\"decisions\":[]}".to_string(),
            updated_at: 1_700_000_000,
        };
        db.upsert_bulochka_hand_eval(&eval_row).unwrap();

        let set = BulochkaStudySetRecord {
            set_id: "study_1".to_string(),
            name: "Leet · ContBet RIVER".to_string(),
            mode: "study_all".to_string(),
            subject_label: "Leet (WPN)".to_string(),
            hero_player_id: 7,
            alias_id: None,
            focus_street: "river".to_string(),
            stat_id: "cbet_river".to_string(),
            remote_upload_id: String::new(),
            status: "running".to_string(),
            total_hands: 2,
            done_hands: 1,
            cached_hands: 1,
            failed_hands: 0,
            charged_hands: 0,
            error_text: String::new(),
            created_at: 1_700_000_010,
            updated_at: 1_700_000_010,
        };
        db.upsert_bulochka_study_set(&set).unwrap();
        db.replace_bulochka_study_set_hands(
            "study_1",
            &[
                BulochkaStudySetHandRecord {
                    set_id: "study_1".to_string(),
                    ord: 0,
                    hand_uid: 101,
                    hero_player_id: 7,
                    status: "cached".to_string(),
                    error_text: String::new(),
                },
                BulochkaStudySetHandRecord {
                    set_id: "study_1".to_string(),
                    ord: 1,
                    hand_uid: 102,
                    hero_player_id: 7,
                    status: "pending".to_string(),
                    error_text: String::new(),
                },
            ],
        )
        .unwrap();
        db.update_bulochka_study_set_hand("study_1", 102, "done", "").unwrap();

        let listed = db.list_bulochka_study_sets(20).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "Leet · ContBet RIVER");
        let hands = db.list_bulochka_study_set_hands("study_1").unwrap();
        assert_eq!(hands.len(), 2);
        assert_eq!(hands[1].status, "done");

        let eval_map = db.get_bulochka_hand_evals_for_uids(&[101, 102], Some(&[7])).unwrap();
        assert_eq!(eval_map.len(), 1);
        assert_eq!(eval_map[&101].worst_zone, "ok");
        assert_eq!(db.list_bulochka_single_eval_hands(Some(&[7]), 10).unwrap().len(), 1);

        // Mistakes-mode set synced from upload status
        let m_set = BulochkaStudySetRecord {
            set_id: "study_m".to_string(),
            mode: "mistakes".to_string(),
            remote_upload_id: "up_99".to_string(),
            status: "processing".to_string(),
            total_hands: 3,
            done_hands: 0,
            ..set
        };
        db.upsert_bulochka_study_set(&m_set).unwrap();
        db.replace_bulochka_study_set_hands(
            "study_m",
            &[BulochkaStudySetHandRecord {
                set_id: "study_m".to_string(),
                ord: 0,
                hand_uid: 201,
                hero_player_id: 7,
                status: "pending".to_string(),
                error_text: String::new(),
            }],
        )
        .unwrap();
        db.sync_bulochka_study_sets_for_upload("up_99", "done", 3, 3, "").unwrap();
        let synced = db.get_bulochka_study_set("study_m").unwrap().unwrap();
        assert_eq!(synced.status, "done");
        assert_eq!(synced.done_hands, 3);
        assert_eq!(synced.charged_hands, 3);
        assert_eq!(db.list_bulochka_study_set_hands("study_m").unwrap()[0].status, "done");

        // Deleting a study set must preserve cached `bulochka_hand_evals`!
        assert!(db.delete_bulochka_study_set("study_1").unwrap());
        assert!(db.get_bulochka_study_set("study_1").unwrap().is_none());
        assert!(db.get_bulochka_hand_eval(101, Some(7)).unwrap().is_some());
    }

    #[test]
    fn dedup_flat_overlay_matches_counts_checksum_and_cancellation() {
        let dir = TempDbDir::new("pd_storage_flat_overlay");
        let mut db = Database::open_or_create(&dir.0).unwrap();

        let h1 = make_sample_hand(
            Room::PokerStars,
            "OV-1",
            1_700_100_001,
            "Alice",
            "Ah Kh",
            "Bob",
            "",
            "Charlie",
            "",
            "ov-1".into(),
        );
        let h2 = make_sample_hand(
            Room::PokerStars,
            "OV-2",
            1_700_100_002,
            "Alice",
            "Qd Qc",
            "Bob",
            "",
            "Charlie",
            "",
            "ov-2".into(),
        );
        db.ingest_hands("base.txt", vec![h1, h2], vec![]).unwrap();
        let _ = db.prepare_dedup_prefilter().unwrap();
        assert!(!db.dedup.masks_need_backfill());

        // Upload 2 exposes Bob's hole cards on OV-1 via card_overlay.log
        let mut h1_bob = make_sample_hand(
            Room::PokerStars,
            "OV-1",
            1_700_100_001,
            "Alice",
            "",
            "Bob",
            "As Ks",
            "Charlie",
            "",
            "ov-1-bob".into(),
        );
        h1_bob.hand_rec.dedup_key = 0;
        let r2 = db.ingest_hands("up2_bob.txt", vec![h1_bob], vec![]).unwrap();

        // Upload 3 exposes Bob's hole cards on OV-2 via card_overlay.log
        let h2_bob = make_sample_hand(
            Room::PokerStars,
            "OV-2",
            1_700_100_002,
            "Alice",
            "",
            "Bob",
            "Jh Js",
            "Charlie",
            "",
            "ov-2-bob".into(),
        );
        let r3 = db.ingest_hands("up3_bob.txt", vec![h2_bob], vec![]).unwrap();
        assert_eq!(r2.cards_merged, 1);
        assert_eq!(r3.cards_merged, 1);

        // Expected checksum helper matching original per-record formula
        let expected_hash = |hand_uid: u64, upload_id: u32, seat_no: u8, hole_len: u8| -> u64 {
            let mut h = hand_uid.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            h ^= (upload_id as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            h ^= ((seat_no as u64) << 8) | (hole_len as u64);
            h
        };
        drop(db);

        // Pre-cancelled DedupStore open/load/backfill must stop immediately
        let cancelled = AtomicBool::new(true);
        let cancel_res = DedupStore::open_or_create_cancellable(
            dir.path().join("dedup.idx"),
            dir.path().join("card_overlay.log"),
            true,
            Some(&cancelled),
        );
        assert!(matches!(cancel_res, Err(StorageError::Cancelled)));

        let mut db2 = Database::open_or_create(&dir.0).unwrap();
        assert_eq!(db2.dedup.live_overlay_count(&HashSet::new()), 2);
        let exp_all = expected_hash(1, r2.upload_id, 2, 2)
            .wrapping_add(expected_hash(2, r3.upload_id, 2, 2))
            ^ 2u64.wrapping_mul(0x94D0_49BB_1331_11EB);
        assert_eq!(db2.dedup.live_overlay_checksum(&HashSet::new()), exp_all);

        let cancel_load = AtomicBool::new(true);
        assert!(matches!(
            db2.dedup.ensure_dedup_loaded_cancellable(Some(&cancel_load)),
            Err(StorageError::Cancelled)
        ));
        assert!(!db2.dedup.is_dedup_loaded());

        // Rollback upload 2: targeted invalidation keeps dedup_masks.bin alive while resetting ONLY OV-1 mask!
        assert!(db2.rollback_upload(r2.upload_id).unwrap());
        assert!(
            !db2.dedup.masks_need_backfill(),
            "targeted overlay mask invalidation must preserve dedup_masks.bin"
        );
        assert_eq!(db2.dedup.live_overlay_count(&db2.tombstoned_uploads), 1);
        let exp_after =
            expected_hash(2, r3.upload_id, 2, 2) ^ 1u64.wrapping_mul(0x94D0_49BB_1331_11EB);
        assert_eq!(
            db2.dedup.live_overlay_checksum(&db2.tombstoned_uploads),
            exp_after
        );

        let reader = db2.prepare_dedup_prefilter().unwrap();
        let dk1 = compute_hand_dedup_key(Room::PokerStars, "OV-1");
        let dk2 = compute_hand_dedup_key(Room::PokerStars, "OV-2");
        assert!(
            !reader.can_fast_skip_duplicate(dk1, seat_exposed_bit(1)),
            "OV-1 was reset to UNKNOWN_EXPOSED_MASK on overlay rollback"
        );
        assert!(
            reader.can_fast_skip_duplicate(dk2, seat_exposed_bit(1)),
            "OV-2 was unaffected and must keep fast duplicate skip"
        );
    }

    #[test]
    fn segment_positional_io_v2_and_v3_cancellable_block_iter() {
        let dir = TempDbDir::new("pd_storage_pos_v2_v3");
        let seg_v3 = dir.path().join("seg_000001");
        let mut w3 = SegmentWriter::with_options(&seg_v3, 1, 1, true);
        let mut sample_hands = Vec::with_capacity(70);
        for i in 0..70u64 {
            let mut ch = make_sample_hand(
                Room::PokerStars,
                &format!("SEG3-{i}"),
                1_700_200_000 + i as i64,
                "Alice",
                "Ah Kh",
                "Bob",
                "Qd Qc",
                "Charlie",
                "",
                format!("raw-hand-{i}"),
            );
            ch.hand_rec.hand_uid = i + 1;
            ch.hand_rec.upload_id = 1;
            for (idx, p) in ch.players.iter_mut().enumerate() {
                p.rec.player_id = (idx as u64) + 1;
            }
            let prec: Vec<PlayerHandRec> = ch.players.iter().map(|p| p.rec).collect();
            w3.push_hand(ch.hand_rec, &ch.events, &prec, &ch.raw_text);
            sample_hands.push(ch);
        }
        let hdr3 = w3.finish().unwrap();
        assert_eq!(hdr3.version, SEGMENT_VERSION_V3);

        let r3 = SegmentReader::open(&seg_v3).unwrap();
        assert_eq!(r3.version(), SEGMENT_VERSION_V3);
        assert!(r3.is_v2());
        assert_eq!(r3.event_block_count(), 2); // 64 + 6 hands on v3
        assert_eq!(r3.event_block_hand_range(0), Some((0, 64)));
        assert_eq!(r3.event_block_hand_range(1), Some((64, 70)));
        assert_eq!(r3.event_block_hand_range(2), None);

        let mut ev_buf = Vec::new();
        let (_, _, _, ev0_len) = r3.read_event_block_into(0, &mut ev_buf).unwrap().unwrap();
        assert!(ev0_len > 0);
        assert_eq!(r3.read_raw_hand(69).unwrap(), "raw-hand-69");

        let mut ph_buf = Vec::new();
        let all_len = r3.read_all_player_hands_into_cancellable(None, &mut ph_buf).unwrap();
        assert_eq!(all_len, 210);
        let mut block_total = 0usize;
        r3.for_each_player_block_serial_cancellable(None, |blk| block_total += blk.len())
            .unwrap();
        assert_eq!(block_total, 210);

        let multi = r3
            .read_multi_player_hands_ephemeral_cancellable(&[(1, None, None)], 0, false, None, |_, _, _| true)
            .unwrap();
        assert_eq!(multi.len(), 70);

        // Synthesize a legacy v2-header segment referencing a single 256-hand event block
        let seg_v2 = dir.path().join("seg_000002");
        fs::create_dir_all(&seg_v2).unwrap();
        for fname in [
            "hands.bin",
            "player_hands.zst",
            "player_blocks.idx",
            "player_csr.idx",
            "hand_players.idx",
            "raw_blocks.zst",
            "raw_index.bin",
        ] {
            fs::copy(seg_v3.join(fname), seg_v2.join(fname)).unwrap();
        }
        // Build 1-block v2 events.zst + event_blocks.idx covering all 65 first hands (fits inside 256-hand v2 block)
        let all_events: Vec<EventV2Rec> = r3.events().to_vec();
        let comp = segment::compress_block(bytemuck::cast_slice(&all_events), ZSTD_COLUMN_LEVEL).unwrap();
        fs::write(seg_v2.join("events.zst"), &comp).unwrap();
        let blk_v2 = EventBlockEntry {
            first_event_offset: 0,
            event_count: all_events.len() as u32,
            compressed_len: comp.len() as u32,
            block_offset: 0,
        };
        fs::write(seg_v2.join("event_blocks.idx"), bytemuck::bytes_of(&blk_v2)).unwrap();
        let mut hdr2 = hdr3;
        hdr2.version = SEGMENT_VERSION_V2;
        hdr2.segment_id = 2;
        fs::write(seg_v2.join("header.bin"), bytemuck::bytes_of(&hdr2)).unwrap();

        let r2 = SegmentReader::open(&seg_v2).unwrap();
        assert_eq!(r2.version(), SEGMENT_VERSION_V2);
        assert_eq!(r2.event_block_count(), 1);
        assert_eq!(r2.event_block_hand_range(0), Some((0, 70)));
        assert_eq!(r2.read_hand_events(r2.hand(69).unwrap()).unwrap().len(), r3.read_hand_events(r3.hand(69).unwrap()).unwrap().len());

        // Cancellable iterators must honor pre-set AtomicBool
        let cancelled = AtomicBool::new(true);
        assert!(matches!(
            r3.read_all_player_hands_into_cancellable(Some(&cancelled), &mut ph_buf),
            Err(StorageError::Cancelled)
        ));
        assert!(matches!(
            r3.for_each_player_block_serial_cancellable(Some(&cancelled), |_| {}),
            Err(StorageError::Cancelled)
        ));
        assert!(matches!(
            r3.read_multi_player_hands_ephemeral_cancellable(
                &[(1, None, None)],
                0,
                false,
                Some(&cancelled),
                |_, _, _| true
            ),
            Err(StorageError::Cancelled)
        ));
    }

    #[test]
    fn cached_live_counts_and_sequential_rollback_summary() {
        let dir = TempDbDir::new("pd_storage_cached_counts");
        let mut db = Database::open_or_create(&dir.0).unwrap();

        let h1 = make_sample_hand(Room::PokerStars, "CL-1", 1_700_300_001, "Hero", "Ah Kh", "V1", "", "V2", "", "1".into());
        let h2 = make_sample_hand(Room::PokerStars, "CL-2", 1_700_300_002, "Hero", "Qd Qc", "V1", "", "V2", "", "2".into());
        let h3 = make_sample_hand(Room::PokerStars, "CL-3", 1_700_300_003, "Hero", "Jh Js", "V1", "", "V2", "", "3".into());
        db.ingest_hands("u1.txt", vec![h1, h2, h3], vec![]).unwrap();

        let h4 = make_sample_hand(Room::PokerStars, "CL-4", 1_700_300_004, "Hero", "Ac Ad", "V1", "", "V2", "", "4".into());
        let h5 = make_sample_hand(Room::PokerStars, "CL-5", 1_700_300_005, "Hero", "Kc Kd", "V1", "", "V2", "", "5".into());
        let r2 = db.ingest_hands("u2.txt", vec![h4, h5], vec![]).unwrap();

        assert_eq!(db.fast_live_hand_count(), 5);
        let s1 = db.stats_summary().unwrap();
        assert_eq!(s1.total_hands, 5);
        assert_eq!(s1.tombstoned_hands, 0);

        let hero_pid = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        assert!(db.rollback_upload(r2.upload_id).unwrap());

        assert_eq!(db.fast_live_hand_count(), 3);
        let s2 = db.stats_summary().unwrap();
        assert_eq!(s2.total_hands, 3);
        assert_eq!(s2.tombstoned_hands, 2);

        let after_rb = db.get_player_summary(hero_pid).unwrap().unwrap();
        assert_eq!(after_rb.hands, 3);
        db.rebuild_player_summary_cancellable(None).unwrap();
        let after_rebuild = db.get_player_summary(hero_pid).unwrap().unwrap();
        assert_eq!(after_rb.hands, after_rebuild.hands);
        assert_eq!(after_rb.vpip_opps, after_rebuild.vpip_opps);
        assert_eq!(after_rb.vpip_count, after_rebuild.vpip_count);
        assert_eq!(after_rb.pfr_count, after_rebuild.pfr_count);
        assert!((after_rb.net_bb_sum - after_rebuild.net_bb_sum).abs() < 1e-6);

        let rep = db.compact_segments().unwrap();
        assert_eq!(rep.hands_kept, 3);
        assert_eq!(rep.hands_purged, 2);
        assert!(!dir.path().join("manifest.json.tmp").exists());
        drop(db);

        let ro = Database::open_read_only(&dir.0).unwrap();
        assert_eq!(ro.fast_live_hand_count(), 3);
        assert_eq!(ro.player_name(hero_pid), Some((Room::PokerStars, "Hero")));
    }

    #[test]
    fn meta_and_config_transactional_folder_ops_and_raw_compressed_popup() {
        let dir = TempDbDir::new("pd_storage_tx_cfg");
        let db = Database::open_or_create(&dir.0).unwrap();
        // Verify idx_players_name_nocase exists in meta.sqlite
        let conn = rusqlite::Connection::open_with_flags(
            dir.path().join("meta.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let idx_cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_players_name_nocase'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx_cnt, 1);
        drop(conn);
        let ro_players = db.list_players(None, Some("none"), 10, 0).unwrap();
        assert!(ro_players.is_empty());

        let run = db
            .create_research_run_in_folder(
                "RiverProbe",
                "script",
                "river.py",
                "h1",
                "{}",
                "{}",
                "Alpha/Deep",
            )
            .unwrap();
        assert_eq!(run.folder, "Alpha/Deep");
        let folders = db.rename_research_run_folder("Alpha", "Beta").unwrap();
        assert!(folders.iter().any(|f| f == "Beta/Deep"));
        let folders2 = db.delete_research_run_folder("Beta/Deep").unwrap();
        assert!(!folders2.iter().any(|f| f == "Beta/Deep"));

        let cfg_path = dir.path().join("global_cfg.sqlite");
        let mut cfg = GlobalConfigStore::open_or_create(&cfg_path).unwrap();
        let layout = "{\"popupName\":\"RawTest\",\"groups\":[{\"id\":\"g1\"}]}";
        let created = cfg
            .create_popup("RawTest", "custom", layout, "{\"bg\":\"#111315\"}")
            .unwrap();
        let raw_row = cfg
            .get_popup_raw_compressed(created.popup_id)
            .unwrap()
            .unwrap();
        assert_eq!(raw_row.layout_uncomp_len, layout.len());
        let decoded = segment::decompress_block(&raw_row.layout_json_zst, raw_row.layout_uncomp_len).unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), layout);

        let _ = cfg
            .upsert_script_preset_in_folder("P1", "py", "p1.py", "{}", "desc", "Grp/Sub")
            .unwrap();
        let p_folders = cfg.rename_preset_folder("Grp", "Team").unwrap();
        assert!(p_folders.iter().any(|f| f == "Team/Sub"));
        let p_folders2 = cfg.delete_preset_folder("Team/Sub").unwrap();
        assert!(!p_folders2.iter().any(|f| f == "Team/Sub"));
    }

    #[test]
    fn extract_hands_from_inactive_db_reads_multi_segment_and_overlays() {
        let dir = TempDbDir::new("inactive_extract");
        let db_path = dir.path().join("inactive.pddb");

        let mut db = Database::open_or_create(&db_path).unwrap();
        let h1 = make_sample_hand(
            Room::PokerStars,
            "88001",
            1_700_000_200,
            "HeroA",
            "As Kd",
            "Bob",
            "Th Td",
            "Carl",
            "",
            "PokerStars Hand #88001\nSeat 1: HeroA\n".into(),
        );
        let h2 = make_sample_hand(
            Room::PokerStars,
            "88002",
            1_700_000_201,
            "HeroA",
            "Qs Qd",
            "Bob",
            "",
            "Carl",
            "",
            "PokerStars Hand #88002\nSeat 1: HeroA\n".into(),
        );
        let h3 = make_sample_hand(
            Room::PokerStars,
            "88003",
            1_700_000_202,
            "HeroA",
            "",
            "Bob",
            "Ac Jc",
            "Carl",
            "",
            "PokerStars Hand #88003\nSeat 1: HeroA\n".into(),
        );

        db.ingest_hands("upload1.txt", vec![h1], vec![]).unwrap();
        db.ingest_hands("upload2.txt", vec![h2, h3], vec![])
            .unwrap();
        // Overlay reveals HeroA hole cards on h3 in a subsequent batch
        let h3_overlay = make_sample_hand(
            Room::PokerStars,
            "88003",
            1_700_000_202,
            "HeroA",
            "9h 9s",
            "Bob",
            "Ac Jc",
            "Carl",
            "",
            "PokerStars Hand #88003\nSeat 1: HeroA\n".into(),
        );
        let _ = db
            .ingest_hands("upload3_overlay.txt", vec![h3_overlay], vec![])
            .unwrap();

        let uids: Vec<u64> = vec![1, 3];
        let live1 = db.get_hand_by_uid(1).unwrap().unwrap();
        let live3 = db.get_hand_by_uid(3).unwrap().unwrap();
        drop(db);

        let extracted = Database::extract_hands_from_inactive_db(&db_path, &uids).unwrap();
        assert_eq!(extracted.len(), 2);
        assert_eq!(extracted[&1].hand.dedup_key, live1.hand.dedup_key);
        assert_eq!(extracted[&1].raw_text, live1.raw_text);
        assert_eq!(extracted[&3].hand.dedup_key, live3.hand.dedup_key);
        let hero_p3 = extracted[&3].players.iter().find(|p| p.seat_no == 1).unwrap();
        let live_p3 = live3.players.iter().find(|p| p.seat_no == 1).unwrap();
        assert_eq!(hero_p3.hole_len, live_p3.hole_len);
        assert_eq!(hero_p3.hole_cards, live_p3.hole_cards);

        // Reverse order forces UID 2 and 3 down the fallback path. Include misses and repeats.
        let mut manifest = read_validated_manifest(&db_path).unwrap();
        manifest.active_segments.reverse();
        fs::write(db_path.join("manifest.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
        let rows = Database::extract_hands_from_inactive_db(&db_path, &[3, 0, 1, 2, 2, u64::MAX]).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[&1].raw_text, live1.raw_text);
        assert_eq!(rows[&2].hand.timestamp_utc, 1_700_000_201);
        assert_eq!(rows[&3].raw_text, live3.raw_text);
    }

    #[test]
    fn compaction_crash_recovery_promotes_staged_dedup_tmp_files() {
        let dir = TempDbDir::new("pd_storage_compact_crash");
        let mut db = Database::open_or_create(dir.path()).unwrap();

        let h1 = make_sample_hand(
            Room::PokerStars,
            "CR-1",
            1_700_400_001,
            "Hero",
            "",
            "Bob",
            "",
            "Carl",
            "",
            "cr1".into(),
        );
        let h2 = make_sample_hand(
            Room::PokerStars,
            "CR-2",
            1_700_400_002,
            "Hero",
            "Qd Qc",
            "Bob",
            "",
            "Carl",
            "",
            "cr2".into(),
        );
        db.ingest_hands("u1.txt", vec![h1, h2], vec![]).unwrap();

        let h3 = make_sample_hand(
            Room::PokerStars,
            "CR-3",
            1_700_400_003,
            "Hero",
            "Jh Js",
            "Bob",
            "",
            "Carl",
            "",
            "cr3".into(),
        );
        let r2 = db.ingest_hands("u2.txt", vec![h3], vec![]).unwrap();

        // Add card overlay onto CR-1 so `card_overlay.log.tmp` is also exercised during recovery
        let h1_ov = make_sample_hand(
            Room::PokerStars,
            "CR-1",
            1_700_400_001,
            "Hero",
            "Ah Kh",
            "Bob",
            "",
            "Carl",
            "",
            "cr1_ov".into(),
        );
        let r3 = db.ingest_hands("u3_overlay.txt", vec![h1_ov], vec![]).unwrap();
        assert_eq!(r3.cards_merged, 1);

        assert!(db.rollback_upload(r2.upload_id).unwrap());

        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut plan = db.begin_compaction_plan().unwrap();
        let mut batch = CompactionBatch::new(&plan);
        let mut noop = |_p: CompactionProgress| {};
        for seg_id in plan.old_seg_ids.clone() {
            let mut local_idx = 0usize;
            loop {
                match db
                    .compact_plan_segment(
                        &mut plan,
                        &mut batch,
                        seg_id,
                        &mut local_idx,
                        &cancel,
                        &mut noop,
                    )
                    .unwrap()
                {
                    CompactSegmentStep::SegmentDone => break,
                    CompactSegmentStep::NeedFlush(ready) => {
                        batch.finish_ready_writer(ready).unwrap();
                    }
                }
            }
        }
        if let Some(final_writer) = batch.take_final_writer() {
            batch.finish_ready_writer(final_writer).unwrap();
        }
        let (dedup_tmp, masks_tmp, dedup_count, dedup_hash, masks_hash) =
            batch.finish_dedup_writer().unwrap();
        let staged_dedup = db
            .dedup
            .prepare_compacted_stage_from_streamed(
                dedup_tmp,
                masks_tmp,
                dedup_count,
                dedup_hash,
                masks_hash,
                batch.live_hand_uids.as_ref(),
                &db.tombstoned_uploads,
            )
            .unwrap();

        // Simulate crash right after Phase 2 (`manifest.json` committed with `compaction_dedup_pending = true`,
        // before Phase 3 promoted `.tmp` dedup/overlay files).
        let mut next_manifest = db.manifest.clone();
        next_manifest.active_segments = batch.new_seg_ids.clone();
        next_manifest.next_segment_id = plan.next_seg_id;
        next_manifest.dedup_committed_count = Some(dedup_count);
        next_manifest.overlay_committed_count = Some(staged_dedup.kept_overlay_count());
        next_manifest.ev_overlay_committed_count = Some(staged_dedup.kept_ev_overlay_count());
        next_manifest.compaction_dedup_pending = true;
        next_manifest.compaction_remove_masks = staged_dedup.remove_masks();
        next_manifest.compaction_pending_hashes =
            Some(staged_dedup.pending_hashes(next_manifest.manifest_generation));
        next_manifest.updated_at = now_unix_secs();
        let manifest_json = serde_json::to_vec_pretty(&next_manifest).unwrap();
        atomic_write_file(&dir.path().join("manifest.json"), &manifest_json).unwrap();
        assert_eq!(batch.hands_kept, 2);

        drop(staged_dedup);
        drop(batch);
        drop(db);

        assert!(dir.path().join("dedup.idx.tmp").exists());
        assert!(dir.path().join("dedup_masks.bin.tmp").exists());
        assert!(dir.path().join("card_overlay.log.tmp").exists());

        // Read-only open refuses to serve stale dedup/overlay state until RW completes recovery
        assert!(matches!(
            Database::open_read_only(dir.path()),
            Err(StorageError::Corrupt { .. })
        ));

        // Read-write reopen promotes `.tmp` files idempotently and clears `compaction_dedup_pending`
        let mut db2 = Database::open_or_create(dir.path()).unwrap();
        assert!(!dir.path().join("dedup.idx.tmp").exists());
        assert!(!dir.path().join("dedup_masks.bin.tmp").exists());
        assert!(!dir.path().join("card_overlay.log.tmp").exists());
        assert!(!db2.manifest().compaction_dedup_pending);
        assert!(!db2.manifest().compaction_remove_masks);
        assert_eq!(db2.fast_live_hand_count(), 2);
        assert_eq!(db2.stats_summary().unwrap().total_hands, 2);

        let reader = db2.prepare_dedup_prefilter().unwrap();
        let dk1 = compute_hand_dedup_key(Room::PokerStars, "CR-1");
        let dk2 = compute_hand_dedup_key(Room::PokerStars, "CR-2");
        let dk3 = compute_hand_dedup_key(Room::PokerStars, "CR-3");
        assert!(reader.can_fast_skip_duplicate(dk1, seat_exposed_bit(1)));
        assert!(reader.can_fast_skip_duplicate(dk2, seat_exposed_bit(1)));
        assert!(!reader.can_fast_skip_duplicate(dk3, seat_exposed_bit(1)));
    }

    #[cfg(windows)]
    fn proc_mem_mb() -> (f64, f64) {
        #[repr(C)]
        #[derive(Default)]
        #[allow(non_snake_case)]
        struct ProcessMemoryCounters {
            cb: u32,
            PageFaultCount: u32,
            PeakWorkingSetSize: usize,
            WorkingSetSize: usize,
            QuotaPeakPagedPoolUsage: usize,
            QuotaPagedPoolUsage: usize,
            QuotaPeakNonPagedPoolUsage: usize,
            QuotaNonPagedPoolUsage: usize,
            PagefileUsage: usize,
            PeakPagefileUsage: usize,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn K32GetProcessMemoryInfo(
                process: isize,
                ppsmem_counters: *mut ProcessMemoryCounters,
                cb: u32,
            ) -> i32;
        }
        let mut pmc = ProcessMemoryCounters {
            cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
            ..Default::default()
        };
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) };
        if ok != 0 {
            let ws = pmc.WorkingSetSize as f64 / (1024.0 * 1024.0);
            let priv_mb = pmc.PagefileUsage as f64 / (1024.0 * 1024.0);
            (ws, priv_mb)
        } else {
            (0.0, 0.0)
        }
    }

    #[cfg(not(windows))]
    fn proc_mem_mb() -> (f64, f64) {
        (0.0, 0.0)
    }

    #[test]
    fn resolve_player_id_handles_trimmed_and_case_insensitive_within_room() {
        let tmp = TempDbDir::new("resolve_player_nocase_trim");
        let mut db = Database::open_or_create(tmp.path()).unwrap();
        let resolved = db
            .meta
            .ensure_players_batch(&[
                (Room::PokerStars as u8, "SayonaraPOKER".to_string()),
                (Room::Wpn as u8, "OnlyWpnNick".to_string()),
            ])
            .unwrap();
        let pid_ps = resolved
            .iter()
            .find(|r| r.0 == Room::PokerStars as u8)
            .unwrap()
            .2;

        assert_eq!(
            db.resolve_player_id(Room::PokerStars, "SayonaraPOKER").unwrap(),
            Some(pid_ps)
        );
        assert_eq!(
            db.resolve_player_id(Room::PokerStars, "SayonaraPOKER ").unwrap(),
            Some(pid_ps)
        );
        assert_eq!(
            db.resolve_player_id(Room::PokerStars, " sayonarapoker  ").unwrap(),
            Some(pid_ps)
        );
        assert_eq!(
            db.resolve_player_id(Room::GGPoker, "SayonaraPOKER").unwrap(),
            None
        );
        assert_eq!(
            db.resolve_player_id(Room::PokerStars, "OnlyWpnNick").unwrap(),
            None
        );
        assert_eq!(
            db.resolve_player_id(Room::PokerStars, "   ").unwrap(),
            None
        );
    }

    #[test]
    fn unique_players_matches_live_players_after_rollback() {
        let tmp = TempDbDir::new("pd_storage_live_unique_players");
        let mut db = Database::open_or_create(tmp.path()).unwrap();
        let h1 = make_sample_hand(
            Room::PokerStars,
            "LP-1",
            1_700_000_001,
            "LiveA",
            "As Ad",
            "LiveB",
            "",
            "LiveC",
            "",
            "PokerStars Hand #LP-1\n".into(),
        );
        let h2 = make_sample_hand(
            Room::PokerStars,
            "LP-2",
            1_700_000_002,
            "GhostOnly",
            "Ks Kd",
            "LiveA",
            "",
            "LiveB",
            "",
            "PokerStars Hand #LP-2\n".into(),
        );
        db.ingest_hands("u1.txt", vec![h1], vec![]).unwrap();
        let u2 = db.ingest_hands("u2.txt", vec![h2], vec![]).unwrap();
        assert_eq!(db.stats_summary().unwrap().unique_players, 4);

        db.rollback_upload(u2.upload_id).unwrap();
        assert_eq!(db.stats_summary().unwrap().unique_players, 3);
        drop(db);

        let inspected = Database::read_lightweight_summary(tmp.path()).unwrap();
        assert_eq!(inspected.stats.unique_players, 3);
    }

    #[test]
    #[ignore = "external large .pddb read-only benchmark (set PD_BENCH_DB_PATH)"]
    fn bench_external_db_open_readonly() {
        let Ok(raw_path) = std::env::var("PD_BENCH_DB_PATH") else {
            eprintln!("SKIP: PD_BENCH_DB_PATH not set");
            return;
        };
        let path = Path::new(&raw_path);
        if !path.is_dir() {
            eprintln!("SKIP: {} not found", path.display());
            return;
        }
        let (ws0, priv0) = proc_mem_mb();
        let t_open = Instant::now();
        let db = Database::open_read_only(path).unwrap();
        let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
        let (ws1, priv1) = proc_mem_mb();

        let t_cnt1 = Instant::now();
        let live1 = db.fast_live_hand_count();
        let cnt1_ms = t_cnt1.elapsed().as_secs_f64() * 1000.0;

        let t_cnt2 = Instant::now();
        let live2 = db.fast_live_hand_count();
        let cnt2_ms = t_cnt2.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(live1, live2);

        let t_sum = Instant::now();
        let sum = db.stats_summary().unwrap();
        let sum_ms = t_sum.elapsed().as_secs_f64() * 1000.0;
        let (ws2, priv2) = proc_mem_mb();

        eprintln!(
            "[External DB Wave1 Bench] segs={} hands={} tomb={} overlays_live={} | open={open_ms:.1} ms | live_cnt1={cnt1_ms:.2} ms | live_cnt2={cnt2_ms:.3} ms | stats_summary={sum_ms:.1} ms | WS: {ws0:.1} -> {ws1:.1} -> {ws2:.1} MB | Priv: {priv0:.1} -> {priv1:.1} -> {priv2:.1} MB",
            sum.active_segments,
            sum.total_hands,
            sum.tombstoned_hands,
            sum.card_overlays_live
        );
    }

    #[test]
    fn quarantine_dedup_handles_legacy_fp0_truncation_and_changed_reason() {
        let tmp = TempDbDir::new("q_dedup_legacy_fp0");
        let long_body = "Hero: posts small blind 10\n".repeat(120); // > 3000 bytes
        let full_ps = format!(
            "PokerStars Hand #254169777228: Tournament #999, $20+$2 USD Hold'em No Limit - Level I (10/20) - 2025/01/08 15:50:23 ET\n{long_body}"
        );
        let full_headerless = format!("corrupt headerless chunk start\n{long_body}");

        {
            let mut db = Database::open_or_create(tmp.path()).unwrap();
            let rec1 = db
                .ingest_hands(
                    "pack1.txt",
                    Vec::new(),
                    vec![
                        (
                            "pokerstars".to_string(),
                            full_ps.clone(),
                            QuarantineReason::ChipImbalance {
                                imbalance_units: 100,
                                bb_units: 10_000,
                            },
                        ),
                        (
                            "unknown".to_string(),
                            full_headerless.clone(),
                            QuarantineReason::ParseError("old reason".into()),
                        ),
                    ],
                )
                .unwrap();
            assert_eq!(rec1.hands_quarantined, 2);
        }

        // Simulate legacy 5.0.40 database rows: fingerprint = 0, room_hint = "unknown",
        // old reason, keeping the persisted 2048-byte truncated raw_snippet ending with "...[see quarantine jsonl]".
        {
            let conn = rusqlite::Connection::open(tmp.path().join("meta.sqlite")).unwrap();
            let snip1: String = conn
                .query_row("SELECT raw_snippet FROM quarantine_log WHERE id = 1", [], |r| r.get(0))
                .unwrap();
            assert!(snip1.ends_with("...[see quarantine jsonl]"));
            conn.execute(
                "UPDATE quarantine_log SET fingerprint = 0, room_hint = 'unknown', reason = 'chip conservation failed' WHERE id = 1",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE quarantine_log SET fingerprint = 0, room_hint = 'unknown', reason = 'old headerless err' WHERE id = 2",
                [],
            )
            .unwrap();
        }

        // Re-open DB (as on 5.0.48) and re-import the exact same hands with NEW reasons and full 4096+ snippets.
        let mut db2 = Database::open_or_create(tmp.path()).unwrap();
        let rec2 = db2
            .ingest_hands(
                "pack1.txt",
                Vec::new(),
                vec![
                    (
                        "pokerstars".to_string(),
                        full_ps,
                        QuarantineReason::InvalidAction("TURN header without preceding FLOP on board 0".into()),
                    ),
                    (
                        "unknown".to_string(),
                        full_headerless,
                        QuarantineReason::ParseError("new headerless err".into()),
                    ),
                ],
            )
            .unwrap();
        assert_eq!(
            rec2.hands_quarantined, 0,
            "re-importing same broken hands must never duplicate legacy fp=0 or changed-reason entries"
        );
        let summary = db2.stats_summary().unwrap();
        assert_eq!(summary.quarantined_hands, 2);
    }

    #[test]
    fn no_raw_persists_room_hand_ids_sidecar_across_reopen_and_compaction() {
        let tmp = TempDbDir::new("no_raw_room_hand_ids");
        let h1 = make_sample_hand(
            Room::Poker888,
            "928102400",
            1_750_000_100,
            "Alice",
            "Ah Kh",
            "Bob",
            "Qs Js",
            "Cara",
            "9c 9d",
            "raw1".to_string(),
        );
        let h2 = make_sample_hand(
            Room::Poker888,
            "928102401",
            1_750_000_200,
            "Alice",
            "Ad Kd",
            "Bob",
            "Qc Jc",
            "Cara",
            "8c 8d",
            "raw2".to_string(),
        );

        {
            let mut db = Database::open_or_create(tmp.path()).unwrap();
            let mut opts = IngestOptions::default();
            opts.store_raw_text = false;
            db.ingest_hands_with_options("blast1.txt", vec![h1], vec![], opts.clone())
                .unwrap();
            db.ingest_hands_with_options("blast2.txt", vec![h2], vec![], opts)
                .unwrap();
        }

        {
            let db = Database::open_read_only(tmp.path()).unwrap();
            assert_eq!(db.segments().len(), 2);
            for seg in db.segments() {
                assert!(!seg.has_raw_text());
                assert!(seg.has_room_hand_ids());
            }
            let st1 = db.get_hand_by_uid(1).unwrap().unwrap();
            assert_eq!(st1.raw_text, "");
            assert_eq!(st1.room_hand_id_num, 928_102_400);
            let st2 = db.get_hand_by_uid(2).unwrap().unwrap();
            assert_eq!(st2.room_hand_id_num, 928_102_401);
        }

        // Remove sidecar on first segment to verify legacy compatibility returns 0 cleanly
        let legacy_path = tmp.path().join("segments").join("seg_000001").join("room_hand_ids.bin");
        fs::remove_file(&legacy_path).unwrap();
        {
            let db_legacy = Database::open_read_only(tmp.path()).unwrap();
            assert_eq!(db_legacy.get_hand_by_uid(1).unwrap().unwrap().room_hand_id_num, 0);
            assert_eq!(
                db_legacy.get_hand_by_uid(2).unwrap().unwrap().room_hand_id_num,
                928_102_401
            );
        }

        // Restore sidecar and compact both --no-raw segments -> compacted segment preserves both IDs
        write_pod_for_test(&legacy_path, &[928_102_400u64]);
        {
            let mut db = Database::open_or_create(tmp.path()).unwrap();
            let rep = db.compact_segments().unwrap();
            assert_eq!(rep.segments_after, 1);
            assert_eq!(db.segments()[0].room_hand_id_u64(0), 928_102_400);
            assert_eq!(db.segments()[0].room_hand_id_u64(1), 928_102_401);
            assert_eq!(db.get_hand_by_uid(1).unwrap().unwrap().room_hand_id_num, 928_102_400);
            assert_eq!(db.get_hand_by_uid(2).unwrap().unwrap().room_hand_id_num, 928_102_401);
        }
    }

    fn write_pod_for_test(path: &Path, vals: &[u64]) {
        fs::write(path, bytemuck::cast_slice(vals)).unwrap();
    }

    #[test]
    fn v5050_point_player_lookup_and_nocase_index_plan() {
        let dir = TempDbDir::new("pd_storage_v5050_player_lookup");
        let mut db = Database::open_or_create(&dir.0).unwrap();
        let pid = db
            .meta
            .ensure_players_batch(&[(Room::PokerStars as u8, "HeroPointTest".to_string())])
            .unwrap()[0]
            .2;
        assert_eq!(
            db.resolve_player_id(Room::PokerStars, "heropointtest").unwrap(),
            Some(pid)
        );
        assert_eq!(
            db.resolve_player_id(Room::PokerStars, "MissingAliasNick").unwrap(),
            None
        );

        // Read-only reopen: verify `player_name_owned` and `player_names_batch` do NOT materialize `player_by_id`!
        drop(db);
        let ro = Database::open_read_only(&dir.0).unwrap();
        assert!(ro.player_by_id.get().is_none());
        assert_eq!(
            ro.player_name_owned(pid),
            Some((Room::PokerStars, "HeroPointTest".to_string()))
        );
        assert!(
            ro.player_by_id.get().is_none(),
            "player_name_owned must NEVER call load_all_players()"
        );
        let batch = ro.player_names_batch(&[pid, 999_999]);
        assert_eq!(batch.len(), 1);
        assert_eq!(
            batch.get(&pid),
            Some(&(Room::PokerStars, "HeroPointTest".to_string()))
        );
        assert!(ro.player_by_id.get().is_none());

        // Verify EXPLAIN QUERY PLAN uses `idx_players_name_nocase` with `+room_id = ?1`.
        let conn = rusqlite::Connection::open_with_flags(
            dir.path().join("meta.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let mut plan = String::new();
        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT player_id FROM players WHERE +room_id = ?1 AND name = ?2 COLLATE NOCASE LIMIT 1",
            )
            .unwrap();
        let rows = stmt
            .query_map(rusqlite::params![Room::PokerStars as i64, "MissingAliasNick"], |r| {
                r.get::<_, String>(3)
            })
            .unwrap();
        for r in rows {
            plan.push_str(&r.unwrap());
        }
        assert!(
            plan.contains("idx_players_name_nocase"),
            "expected idx_players_name_nocase in plan, got: {plan}"
        );
    }

    #[test]
    fn v5066_tournament_summaries_upsert_and_apply_to_segments() {
        let dir = TempDbDir::new("pd_storage_v5066_summaries");
        let mut db = Database::open_or_create(&dir.0).unwrap();

        let mut hand = make_sample_hand(
            Room::GGPoker,
            "SG100001",
            1_796_560_100,
            "Hero",
            "As Ks",
            "Villain1",
            "Jd Ts",
            "Villain2",
            "",
            "Poker Hand #SG100001: Spin&Gold #4 Hold'em No Limit (10/20)\n".to_string(),
        );
        hand.tournament_id = Some("326025542".to_string());
        hand.hand_rec.format = GameFormat::BlastSpin as u8;
        hand.hand_rec.buyin_cents = 0;
        hand.hand_rec.buyin_currency = Currency::Chips as u8;
        hand.hand_rec.flags &= !hand_flags::BUYIN_KNOWN;

        let rep = db.ingest_hands("gg_spin.txt", vec![hand], vec![]).unwrap();
        let uid = rep.first_hand_uid.unwrap();
        let before = db.get_hand_by_uid(uid).unwrap().unwrap().hand;
        assert!(!before.buyin_is_known());
        assert_eq!(before.buyin_cents, 0);

        let th = compute_tournament_hash(Room::GGPoker, "326025542");
        let sum = TournamentSummaryRecord {
            room_id: Room::GGPoker as u8,
            tournament_hash: th,
            tournament_id: "326025542".to_string(),
            title: "Spin&Gold #4".to_string(),
            format_code: Some(GameFormat::BlastSpin as u8),
            buyin_cents: Some(5000),
            rake_cents: None,
            buyin_currency: Currency::Usd as u8,
            players_count: Some(3),
            total_prize_pool_cents: Some(50000),
            multiplier_x100: Some(1000),
            hero_name: "Hero".to_string(),
            hero_place: Some(1),
            hero_prize_cents: Some(40000),
            started_at_ts: Some(1_796_560_000),
            updated_at: 1_796_560_500,
        };
        assert_eq!(db.upsert_tournament_summaries(&[sum.clone()]).unwrap(), 1);
        let applied = db.apply_tournament_summaries_to_segments(&[sum]).unwrap();
        assert_eq!(applied, 1);

        let after = db.get_hand_by_uid(uid).unwrap().unwrap().hand;
        assert!(after.buyin_is_known());
        assert_eq!(after.buyin_cents, 5000);
        assert_eq!(after.buyin_currency, Currency::Usd as u8);
        assert_eq!(
            db.get_tournament_summaries_map().unwrap().get(&(Room::GGPoker as u8, th)).unwrap().hero_prize_cents,
            Some(40000)
        );
    }

    #[test]
    fn v5077_segment_idx_map_stays_synced_on_removal_and_compaction() {
        let dir = TempDbDir::new("pd_storage_v5077_seg_idx");
        let mut db = Database::open_or_create(&dir.0).unwrap();
        let h1 = make_sample_hand(
            Room::PokerStars,
            "H_SEG1",
            1_796_600_100,
            "Hero1",
            "As Kd",
            "Villain1",
            "Qc Jh",
            "Villain2",
            "",
            "Hand #H_SEG1".to_string(),
        );
        let h2 = make_sample_hand(
            Room::PokerStars,
            "H_SEG2",
            1_796_600_200,
            "Hero2",
            "Ac Kc",
            "Villain3",
            "Qs Jd",
            "Villain4",
            "",
            "Hand #H_SEG2".to_string(),
        );
        let rep1 = db.ingest_hands("u1.txt", vec![h1], vec![]).unwrap();
        let rep2 = db.ingest_hands("u2.txt", vec![h2], vec![]).unwrap();
        let uid2 = rep2.first_hand_uid.unwrap();
        assert_eq!(db.segments().len(), 2);
        let seg1_id = db.segments()[0].segment_id();
        let seg2_id = db.segments()[1].segment_id();
        assert_eq!(db.segment_by_id(seg1_id).unwrap().segment_id(), seg1_id);
        assert_eq!(db.segment_by_id(seg2_id).unwrap().segment_id(), seg2_id);

        // A manifest can list older segments last. Lookup must still find both boundaries.
        let uid1 = rep1.first_hand_uid.unwrap();
        for _ in 0..2 {
            db.segments.reverse();
            db.rebuild_segment_idx_map();
            assert_eq!(db.hand_timestamp_utc_by_uid(uid1), Some(1_796_600_100));
            assert_eq!(db.hand_timestamp_utc_by_uid(uid2), Some(1_796_600_200));
            assert!(!db.hand_uid_is_live(0));
            assert!(!db.hand_uid_is_live(u64::MAX));
        }

        // Simulate missing segment reader recovery path + rebuild_segment_idx_map
        let removed = db.segments.remove(0);
        drop(removed);
        db.rebuild_segment_idx_map();
        assert!(db.segment_by_id(seg1_id).is_none());
        assert!(!db.hand_uid_is_live(uid1));
        assert!(db.hand_uid_is_live(uid2));
        assert_eq!(db.segment_by_id(seg2_id).unwrap().segment_id(), seg2_id);
        drop(db);

        // Clean reopen + tombstone upload 1 + compact -> verifies compaction swap preserves index map
        let mut db2 = Database::open_or_create(&dir.0).unwrap();
        db2.rollback_upload(rep1.upload_id).unwrap();
        let comp = db2.compact_segments().unwrap();
        assert_eq!(comp.hands_kept, 1);
        for (idx, s) in db2.segments().iter().enumerate() {
            assert_eq!(db2.segment_idx_by_id.get(&s.segment_id()).copied(), Some(idx));
        }
        assert!(db2.get_hand_by_uid(uid2).unwrap().is_some());
    }

    #[test]
    fn v5085_needs_formats_backfill_clears_after_run_and_new_db_clean() {
        // 1. Brand-new DB with tournament hands -> `needs_formats_buyins_backfill()` is false
        let mtt_dir = TempDbDir::new("pd_storage_v5085_bf_mtt");
        {
            let mut db = Database::open_or_create(&mtt_dir.0).unwrap();
            let mut hand = make_sample_hand(
                Room::IPoker,
                "99001122",
                1_796_700_100,
                "HeroBf",
                "As Kd",
                "VilBf",
                "Qc Qh",
                "VilBf2",
                "",
                "<game gamecode=\"99001122\"></game>".to_string(),
            );
            hand.hand_rec.format = GameFormat::Mtt as u8;
            db.ingest_hands("ipoker_bare.xml", vec![hand], vec![]).unwrap();
            assert!(!db.needs_formats_buyins_backfill());
        }
        assert!(!Database::read_lightweight_summary(&mtt_dir.0)
            .unwrap()
            .needs_formats_backfill);

        // 2. Simulate legacy DB before header_backfill_version existed (`header_backfill_version = 0`)
        let manifest_path = mtt_dir.0.join("manifest.json");
        let mut legacy_manifest: DbManifest =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        legacy_manifest.header_backfill_version = 0;
        fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&legacy_manifest).unwrap(),
        )
        .unwrap();

        assert!(Database::read_lightweight_summary(&mtt_dir.0)
            .unwrap()
            .needs_formats_backfill);
        {
            let mut db = Database::open_or_create(&mtt_dir.0).unwrap();
            assert!(db.needs_formats_buyins_backfill());
            // Backfill reclassifies 0 hands here (bare XML without tournamentcode), yet clears flag persistently!
            let rep = db.backfill_hand_headers_with_source(|_, _, _, _| None).unwrap();
            assert_eq!(rep.hands_updated, 0);
            assert!(!db.needs_formats_buyins_backfill());
        }
        assert!(!Database::read_lightweight_summary(&mtt_dir.0)
            .unwrap()
            .needs_formats_backfill);
        {
            let ro = Database::open_read_only(&mtt_dir.0).unwrap();
            assert!(!ro.needs_formats_buyins_backfill());
        }

        // 3. Legacy pure-Cash DB (`header_backfill_version = 0`) -> does NOT prompt backfill
        let cash_dir = TempDbDir::new("pd_storage_v5085_bf_cash");
        {
            let mut db = Database::open_or_create(&cash_dir.0).unwrap();
            let hand = make_sample_hand(
                Room::PokerStars,
                "88001122",
                1_796_700_200,
                "HeroCash",
                "Ah Kc",
                "VilCash",
                "Jd Ts",
                "VilCash2",
                "",
                "PokerStars Hand #88001122: Hold'em No Limit ($1/$2)".to_string(),
            );
            db.ingest_hands("cash.txt", vec![hand], vec![]).unwrap();
        }
        let cash_manifest_path = cash_dir.0.join("manifest.json");
        let mut cash_manifest: DbManifest =
            serde_json::from_str(&fs::read_to_string(&cash_manifest_path).unwrap()).unwrap();
        cash_manifest.header_backfill_version = 0;
        fs::write(
            &cash_manifest_path,
            serde_json::to_string_pretty(&cash_manifest).unwrap(),
        )
        .unwrap();
        assert!(!Database::read_lightweight_summary(&cash_dir.0)
            .unwrap()
            .needs_formats_backfill);
        let cash_ro = Database::open_read_only(&cash_dir.0).unwrap();
        assert!(!cash_ro.needs_formats_buyins_backfill());
    }

    #[test]
    fn v5090_peek_manifest_meta_and_fast_disk_estimate() {
        let dir = TempDbDir::new("pd_storage_v5090_peek_est");
        {
            let mut db = Database::open_or_create(&dir.0).unwrap();
            let hand = make_sample_hand(
                Room::PokerStars,
                "9090901",
                1_796_800_000,
                "HeroFast",
                "Ah Kh",
                "VilFast",
                "Qd Qc",
                "VilFast2",
                "",
                "PokerStars Hand #9090901: Hold'em No Limit ($1/$2)".to_string(),
            );
            db.ingest_hands("fast.txt", vec![hand], vec![]).unwrap();
        }

        let meta = Database::peek_manifest_meta(&dir.0).unwrap();
        assert_eq!(meta.format_version, DB_FORMAT_VERSION);
        assert_eq!(meta.active_segments, 1);
        assert!(!meta.summary_dirty);
        assert_eq!(meta.header_backfill_version, CURRENT_HEADER_BACKFILL_VERSION);

        // Missing path returns StorageError::NotFound cleanly
        assert!(matches!(
            Database::peek_manifest_meta(&dir.0.join("missing.pddb")),
            Err(StorageError::NotFound(_))
        ));

        // <= 64 segments uses exact dir_disk_bytes
        let exact = dir_disk_bytes(&dir.0).unwrap();
        assert_eq!(estimate_dir_disk_bytes_fast_weighted(&dir.0, &[1], None), exact);

        // > 64 segments samples up to 32 segments and scales accurately without walking missing files
        let synth = TempDbDir::new("pd_storage_v5090_many_segs");
        fs::create_dir_all(synth.0.join("segments")).unwrap();
        fs::write(synth.0.join("manifest.json"), vec![b'a'; 500]).unwrap();
        let mut seg_ids = Vec::with_capacity(80);
        for seg_id in 1..=80u32 {
            let sdir = synth.0.join("segments").join(segment_dir_name(seg_id));
            fs::create_dir_all(&sdir).unwrap();
            fs::write(sdir.join("hands.bin"), vec![b'b'; 1024]).unwrap();
            seg_ids.push(seg_id);
        }
        let est = estimate_dir_disk_bytes_fast_weighted(&synth.0, &seg_ids, None);
        let expected = 500u64 + 80 * 1024;
        assert_eq!(est, expected);
    }

    #[test]
    fn v5100_legacy_and_copied_db_uuid_isolation_and_corrupt_csr_rejected() {
        fn copy_dir_rec(src: &Path, dst: &Path) {
            fs::create_dir_all(dst).unwrap();
            for entry in fs::read_dir(src).unwrap().flatten() {
                let p = entry.path();
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str == ".write.lock" {
                    continue;
                }
                let out = dst.join(&name);
                if p.is_dir() {
                    copy_dir_rec(&p, &out);
                } else {
                    fs::copy(&p, &out).unwrap();
                }
            }
        }

        let orig = TempDbDir::new("pd_v5100_orig");
        let hand = make_sample_hand(
            Room::PokerStars,
            "9191001",
            1_797_100_000,
            "ForkHero",
            "As Ks",
            "ForkVil",
            "Qd Qc",
            "ForkVil2",
            "",
            "PokerStars Hand #9191001: Hold'em No Limit ($1/$2)".to_string(),
        );
        let (orig_uuid, orig_rev, hero_pid, clean_rec) = {
            let mut db = Database::open_or_create(&orig.0).unwrap();
            db.ingest_hands("orig.txt", vec![hand], vec![]).unwrap();
            let pid = db.resolve_player_id(Room::PokerStars, "ForkHero").unwrap().unwrap();
            let rev = read_validated_manifest(&orig.0).unwrap().write_revision;
            let rec0 = db.segments()[0].read_player_hands(pid).unwrap()[0];
            (db.db_uuid().to_string(), rev, pid, rec0)
        };

        // RO open of the SAME directory keeps identical db_uuid
        let orig_ro = Database::open_read_only(&orig.0).unwrap();
        assert_eq!(orig_ro.db_uuid(), orig_uuid);
        drop(orig_ro);

        // Modern copied DB opened RO must derive a distinct db_uuid (origin_root_hash != cur_root_hash)
        let modern_copy = TempDbDir::new("pd_v5100_modern_copy");
        copy_dir_rec(&orig.0, &modern_copy.0);
        let modern_ro = Database::open_read_only(&modern_copy.0).unwrap();
        assert_ne!(modern_ro.db_uuid(), orig_uuid);
        drop(modern_ro);

        // Legacy unanchored DB copy (empty origin_root_hash) opened RO & RW must not share db_uuid
        let legacy_ro_dir = TempDbDir::new("pd_v5100_legacy_ro");
        let legacy_rw_dir = TempDbDir::new("pd_v5100_legacy_rw");
        copy_dir_rec(&orig.0, &legacy_ro_dir.0);
        copy_dir_rec(&orig.0, &legacy_rw_dir.0);
        for d in [&legacy_ro_dir.0, &legacy_rw_dir.0] {
            let mp = d.join("manifest.json");
            let mut m: DbManifest = serde_json::from_str(&fs::read_to_string(&mp).unwrap()).unwrap();
            m.origin_root_hash.clear();
            fs::write(&mp, serde_json::to_vec_pretty(&m).unwrap()).unwrap();
        }
        let legacy_ro = Database::open_read_only(&legacy_ro_dir.0).unwrap();
        assert_ne!(legacy_ro.db_uuid(), orig_uuid);
        let legacy_rw = Database::open_or_create(&legacy_rw_dir.0).unwrap();
        assert_ne!(legacy_rw.db_uuid(), orig_uuid);
        assert_ne!(legacy_rw.db_uuid(), legacy_ro.db_uuid());
        drop(legacy_ro);
        drop(legacy_rw);
        let legacy_rw_manifest = read_validated_manifest(&legacy_rw_dir.0).unwrap();
        assert_ne!(legacy_rw_manifest.write_revision, orig_rev);
        assert!(!legacy_rw_manifest.origin_root_hash.is_empty());

        // Corrupt player_csr.idx (`end > n_ph`) must fail closed with StorageError::Corrupt
        let corrupt_dir = TempDbDir::new("pd_v5100_corrupt_csr");
        copy_dir_rec(&orig.0, &corrupt_dir.0);
        let seg_dir = corrupt_dir.0.join("segments").join(segment_dir_name(1));
        let idx_path = seg_dir.join("player_csr.idx");
        let mut idx_bytes = fs::read(&idx_path).unwrap();
        let entry_size = std::mem::size_of::<pd_model::PlayerCsrEntry>();
        assert!(idx_bytes.len() >= entry_size);
        let mut patched = false;
        for chunk in idx_bytes.chunks_exact_mut(entry_size) {
            let mut csr: pd_model::PlayerCsrEntry = *bytemuck::from_bytes(chunk);
            if csr.player_id == hero_pid {
                csr.count = 999;
                chunk.copy_from_slice(bytemuck::bytes_of(&csr));
                patched = true;
                break;
            }
        }
        assert!(patched, "hero_pid missing from player_csr.idx");
        fs::write(&idx_path, idx_bytes).unwrap();

        let seg = SegmentReader::open(&seg_dir).unwrap();
        let csr_err = seg.read_multi_player_hands_ephemeral_cancellable(
            &[(hero_pid, None, None)],
            0,
            false,
            None,
            |_, _, _| true,
        );
        assert!(
            matches!(csr_err, Err(StorageError::Corrupt { .. })),
            "out-of-range CSR count must fail closed: {csr_err:?}"
        );

        // SegmentReader::validate_hand_player_rec rejects player_id=0, duplicate seat_idx/seat_no, bad seat_no
        let hand_rec = seg.hands()[0];
        let mut rec0 = clean_rec;
        rec0.player_id = 0;
        let mut s_idx = 0u32;
        let mut s_no = 0u32;
        let mut pids = [0u64; 32];
        let mut np = 0usize;
        assert!(matches!(
            seg.validate_hand_player_rec(&hand_rec, 0, &rec0, &mut s_idx, &mut s_no, &mut pids, &mut np),
            Err(StorageError::Corrupt { .. })
        ));
    }

    #[test]
    fn v5109_duplicate_player_id_distinct_seats_readable_while_dup_seat_csr_rejected() {
        let dir = TempDbDir::new("pd_v5109_dup_pid");
        let hand_dup = make_sample_hand(
            Room::PokerStars,
            "9910901",
            1_797_100_000,
            "AnonSeat",
            "As Ks",
            "AnonSeat",
            "Qd Qc",
            "OtherSeat",
            "",
            "PokerStars Hand #9910901: Hold'em No Limit ($1/$2)".to_string(),
        );
        let hand_norm = make_sample_hand(
            Room::PokerStars,
            "9910902",
            1_797_100_060,
            "AnonSeat",
            "Ah Kh",
            "ThirdSeat",
            "Jc Jd",
            "",
            "",
            "PokerStars Hand #9910902: Hold'em No Limit ($1/$2)".to_string(),
        );

        let dup_pid = {
            let mut db = Database::open_or_create(&dir.0).unwrap();
            db.ingest_hands("dup.txt", vec![hand_dup, hand_norm], vec![])
                .unwrap();
            db.resolve_player_id(Room::PokerStars, "AnonSeat")
                .unwrap()
                .unwrap()
        };

        let ro = Database::open_read_only(&dir.0).unwrap();
        let stored = ro.get_hand_by_uid(1).unwrap().unwrap();
        assert_eq!(stored.players.len(), 3);
        assert_eq!(stored.players[0].player_id, dup_pid);
        assert_eq!(stored.players[1].player_id, dup_pid);
        assert_ne!(stored.players[0].seat_idx, stored.players[1].seat_idx);

        let report = ro.verify_restore_integrity().unwrap();
        assert!(report.ok && report.errors.is_empty(), "{report:?}");

        let seg = &ro.segments()[0];
        seg.ensure_no_hp_fallback_valid().unwrap();
        let owned = seg.read_player_hands(dup_pid).unwrap();
        assert_eq!(owned.len(), 3);
        assert_eq!(owned[0].hand_local_idx, 0);
        assert_eq!(owned[1].hand_local_idx, 0);
        assert_ne!(owned[0].seat_idx, owned[1].seat_idx);

        let eph = seg.read_player_hands_ephemeral(dup_pid).unwrap();
        assert_eq!(eph.len(), 3);

        let multi_cnt = std::sync::atomic::AtomicUsize::new(0);
        seg.read_multi_player_hands_ephemeral_cancellable(
            &[(dup_pid, None, None)],
            0,
            false,
            None,
            |_, _, _| {
                multi_cnt.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                true
            },
        )
        .unwrap();
        assert_eq!(multi_cnt.load(std::sync::atomic::Ordering::Relaxed), 3);

        let mut visit_cnt = 0usize;
        seg.try_for_each_player_hand_rec_while(dup_pid, |_| {
            visit_cnt += 1;
            Ok(true)
        })
        .unwrap();
        assert_eq!(visit_cnt, 3);

        // Low-level validation allows distinct seats sharing player_id in the same hand,
        // while rejecting duplicate seat_idx or seat_no in the same hand.
        let hand_rec = seg.hands()[0];
        let mut seen_seat_idxs = 0u32;
        let mut seen_seat_nos = 0u32;
        let mut seen_pids = [0u64; 32];
        let mut seen_cnt = 0usize;
        seg.validate_hand_player_rec(
            &hand_rec,
            0,
            &owned[0],
            &mut seen_seat_idxs,
            &mut seen_seat_nos,
            &mut seen_pids,
            &mut seen_cnt,
        )
        .unwrap();
        seg.validate_hand_player_rec(
            &hand_rec,
            0,
            &owned[1],
            &mut seen_seat_idxs,
            &mut seen_seat_nos,
            &mut seen_pids,
            &mut seen_cnt,
        )
        .unwrap();
        let dup_seat_err = seg.validate_hand_player_rec(
            &hand_rec,
            0,
            &owned[0],
            &mut seen_seat_idxs,
            &mut seen_seat_nos,
            &mut seen_pids,
            &mut seen_cnt,
        );
        assert!(matches!(dup_seat_err, Err(StorageError::Corrupt { .. })));
    }

    #[test]
    fn v5100_b1_inactive_uuid_and_b2_strict_storage_guards() {
        fn copy_dir_rec(src: &Path, dst: &Path) {
            fs::create_dir_all(dst).unwrap();
            for entry in fs::read_dir(src).unwrap().flatten() {
                let p = entry.path();
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str == ".write.lock" {
                    continue;
                }
                let out = dst.join(&name);
                if p.is_dir() {
                    copy_dir_rec(&p, &out);
                } else {
                    fs::copy(&p, &out).unwrap();
                }
            }
        }
        fn rewrite_single_player_block(seg_dir: &Path, recs: &[PlayerHandRec]) {
            let comp = segment::compress_block(bytemuck::cast_slice(recs), 3).unwrap();
            let blk_entry = segment::PlayerBlockEntry {
                first_rec_idx: 0,
                rec_count: recs.len() as u32,
                compressed_len: comp.len() as u32,
                block_offset: 0,
            };
            fs::write(seg_dir.join("player_hands.zst"), &comp).unwrap();
            fs::write(seg_dir.join("player_blocks.idx"), bytemuck::bytes_of(&blk_entry)).unwrap();
        }
        fn corrupt_csr_entry<F: FnMut(&mut pd_model::PlayerCsrEntry)>(
            seg_dir: &Path,
            target_pid: u64,
            mut f: F,
        ) {
            let idx_path = seg_dir.join("player_csr.idx");
            let mut idx_bytes = fs::read(&idx_path).unwrap();
            let sz = std::mem::size_of::<pd_model::PlayerCsrEntry>();
            for chunk in idx_bytes.chunks_exact_mut(sz) {
                let mut csr: pd_model::PlayerCsrEntry = *bytemuck::from_bytes(chunk);
                if csr.player_id == target_pid {
                    f(&mut csr);
                    chunk.copy_from_slice(bytemuck::bytes_of(&csr));
                }
            }
            fs::write(&idx_path, idx_bytes).unwrap();
        }

        let orig = TempDbDir::new("pd_v5100_b1b2_orig");
        let h1 = make_sample_hand(
            Room::PokerStars,
            "920001",
            1_797_100_010,
            "Alpha",
            "As Ks",
            "Bravo",
            "Qd Qc",
            "Charlie",
            "",
            "PokerStars Hand #920001: Hold'em No Limit ($1/$2)".to_string(),
        );
        let h2 = make_sample_hand(
            Room::PokerStars,
            "920002",
            1_797_100_020,
            "Alpha",
            "Ac Kc",
            "Bravo",
            "Jh Jd",
            "Charlie",
            "",
            "PokerStars Hand #920002: Hold'em No Limit ($1/$2)".to_string(),
        );
        let h3_gg = make_sample_hand(
            Room::GGPoker,
            "HD920003",
            1_797_100_030,
            "DeltaGG",
            "Ah Ad",
            "BravoGG",
            "Tc Ts",
            "EchoGG",
            "",
            "Poker Hand #HD920003: Hold'em No Limit ($1/$2)".to_string(),
        );

        let (bravo_pid, charlie_pid, gg_pid, orig_recs, h1_uid) = {
            let mut db = Database::open_or_create(&orig.0).unwrap();
            db.ingest_hands("b2.txt", vec![h1, h2, h3_gg], vec![]).unwrap();
            let b = db.resolve_player_id(Room::PokerStars, "Bravo").unwrap().unwrap();
            let c = db.resolve_player_id(Room::PokerStars, "Charlie").unwrap().unwrap();
            let g = db.resolve_player_id(Room::GGPoker, "DeltaGG").unwrap().unwrap();
            let seg = &db.segments()[0];
            let mut all_recs = Vec::new();
            seg.try_for_each_all_player_hands(|r| all_recs.push(r)).unwrap();
            let uid1 = seg.hands()[0].hand_uid;
            (b, c, g, all_recs, uid1)
        };

        // Б1: inactive read_lightweight_summary returns path-bound distinct db_uuid on copy without opening DB
        let inactive_copy = TempDbDir::new("pd_v5100_b1_inactive_copy");
        copy_dir_rec(&orig.0, &inactive_copy.0);
        let s_orig = Database::read_lightweight_summary(&orig.0).unwrap();
        let s_copy = Database::read_lightweight_summary(&inactive_copy.0).unwrap();
        assert_ne!(s_orig.db_uuid, s_copy.db_uuid);
        assert_eq!(s_orig.stats.total_hands, s_copy.stats.total_hands);

        // Б2.1: shrinking CSR count (2 -> 1), zero count (2 -> 0), or PID key mismatch fails closed
        for (tag, mut_fn) in [
            ("shrink", Box::new(|c: &mut pd_model::PlayerCsrEntry| c.count = 1) as Box<dyn FnMut(&mut pd_model::PlayerCsrEntry)>),
            ("zero", Box::new(|c: &mut pd_model::PlayerCsrEntry| c.count = 0)),
            ("pid_swap", Box::new(|c: &mut pd_model::PlayerCsrEntry| c.player_id = charlie_pid + 999)),
        ] {
            let d = TempDbDir::new(&format!("pd_v5100_csr_{tag}"));
            copy_dir_rec(&orig.0, &d.0);
            let seg_dir = d.0.join("segments").join(segment_dir_name(1));
            corrupt_csr_entry(&seg_dir, bravo_pid, mut_fn);
            let seg = SegmentReader::open(&seg_dir).unwrap();
            let err_ephem = seg.read_player_hands_ephemeral(bravo_pid);
            assert!(matches!(err_ephem, Err(StorageError::Corrupt { .. })), "{tag} eph: {err_ephem:?}");
            let err_multi = seg.read_multi_player_hands_ephemeral(&[(bravo_pid, None, None)], 0, false, |_, _, _| true);
            assert!(matches!(err_multi, Err(StorageError::Corrupt { .. })), "{tag} multi: {err_multi:?}");
            let err_visit = seg.try_for_each_player_hand_rec_while(bravo_pid, |_| Ok(true));
            assert!(matches!(err_visit, Err(StorageError::Corrupt { .. })), "{tag} visit: {err_visit:?}");
        }

        // Б2.2: corrupt seat_idx dup (cross-peer via hand_players / verify_restore_integrity), seat_idx OOB, bad hand_local_idx, and seat_no=7 on PS 6-max
        let mutate_bravo_rec = |tag: &str, f: &dyn Fn(&mut PlayerHandRec), remove_hp_idx: bool, peer_only_dup: bool| {
            let d = TempDbDir::new(&format!("pd_v5100_rec_{tag}"));
            copy_dir_rec(&orig.0, &d.0);
            let seg_dir = d.0.join("segments").join(segment_dir_name(1));
            let mut recs = orig_recs.clone();
            let target_pos = recs.iter().position(|r| r.player_id == bravo_pid).unwrap();
            f(&mut recs[target_pos]);
            rewrite_single_player_block(&seg_dir, &recs);
            if remove_hp_idx {
                let _ = fs::remove_file(seg_dir.join("hand_players.idx"));
            }
            let seg = SegmentReader::open(&seg_dir).unwrap();
            if peer_only_dup {
                // Deep peer duplicate check lives in verify_restore_integrity / point lookup / legacy hp visitor, not fast hot scan.
                let ro = Database::open_read_only(&d.0).unwrap();
                assert!(
                    matches!(ro.get_hand_by_uid(h1_uid), Err(StorageError::Corrupt { .. })),
                    "{tag} get_hand_by_uid must reject"
                );
                assert!(
                    !ro.verify_restore_integrity().unwrap().ok,
                    "{tag} verify_restore_integrity must reject"
                );
            } else {
                assert!(
                    matches!(seg.read_player_hands_ephemeral(bravo_pid), Err(StorageError::Corrupt { .. })),
                    "{tag} read_player_hands_ephemeral must reject"
                );
            }
            assert!(
                matches!(seg.try_for_each_player_hand_rec_while(bravo_pid, |_| Ok(true)), Err(StorageError::Corrupt { .. })),
                "{tag} try_for_each_player_hand_rec_while must reject"
            );
            if remove_hp_idx {
                assert!(
                    matches!(seg.ensure_no_hp_fallback_valid(), Err(StorageError::Corrupt { .. })),
                    "{tag} ensure_no_hp_fallback_valid must reject"
                );
            }
        };
        mutate_bravo_rec("seat_idx_dup", &|r| r.seat_idx = 0, false, true);
        mutate_bravo_rec("seat_idx_oob", &|r| r.seat_idx = 9, false, false);
        mutate_bravo_rec("bad_local_idx", &|r| r.hand_local_idx = 99, false, false);
        mutate_bravo_rec("seat_no_0", &|r| r.seat_no = 0, false, false);
        mutate_bravo_rec("seat_no_11", &|r| r.seat_no = 11, false, false);
        mutate_bravo_rec("seat_no_31", &|r| r.seat_no = 31, false, false);
        mutate_bravo_rec("missing_hp_bad_seat", &|r| r.seat_no = 11, true, false);
        mutate_bravo_rec("missing_hp_bad_idx", &|r| r.hand_local_idx = 99, true, false);

        // Clean missing hand_players.idx must still pass without error
        let clean_no_hp = TempDbDir::new("pd_v5100_clean_no_hp");
        copy_dir_rec(&orig.0, &clean_no_hp.0);
        let clean_seg_dir = clean_no_hp.0.join("segments").join(segment_dir_name(1));
        fs::remove_file(clean_seg_dir.join("hand_players.idx")).unwrap();
        let clean_seg = SegmentReader::open(&clean_seg_dir).unwrap();
        assert_eq!(clean_seg.read_player_hands_ephemeral(bravo_pid).unwrap().len(), 2);
        assert!(clean_seg.try_for_each_player_hand_rec_while(bravo_pid, |_| Ok(true)).is_ok());

        // Б2.3: cross-room PID (GG player_id placed in PS hand record) rejected by get_hand_by_uid & validate_player_room
        let cross_dir = TempDbDir::new("pd_v5100_cross_room_pid");
        copy_dir_rec(&orig.0, &cross_dir.0);
        let cross_db_pre = Database::open_read_only(&cross_dir.0).unwrap();
        assert!(cross_db_pre.validate_player_room(gg_pid, Room::PokerStars as u8, "test_cross").is_err());
        drop(cross_db_pre);
        let cross_seg_dir = cross_dir.0.join("segments").join(segment_dir_name(1));
        let hands_path = cross_seg_dir.join("hands.bin");
        let mut hand_bytes = fs::read(&hands_path).unwrap();
        let hands_mut: &mut [HandRec] = bytemuck::cast_slice_mut(&mut hand_bytes);
        // Flip the GG hand's room_id to PokerStars so its GG player records fail room validation!
        hands_mut[2].room_id = Room::PokerStars as u8;
        fs::write(&hands_path, &hand_bytes).unwrap();
        let cross_db = Database::open_read_only(&cross_dir.0).unwrap();
        let gg_uid = cross_db.segments()[0].hands()[2].hand_uid;
        assert!(
            matches!(cross_db.get_hand_by_uid(gg_uid), Err(StorageError::Corrupt { .. })),
            "cross-room PID in hand must fail get_hand_by_uid"
        );
        // PS hand remains readable when intact
        assert!(cross_db.get_hand_by_uid(h1_uid).unwrap().is_some());
    }

    #[test]
    fn v5100_large_csr_o_log_p_corruption_rejected() {
        fn copy_dir_rec(src: &Path, dst: &Path) {
            fs::create_dir_all(dst).unwrap();
            for entry in fs::read_dir(src).unwrap().flatten() {
                let p = entry.path();
                let name = entry.file_name();
                if name.to_string_lossy() == ".write.lock" {
                    continue;
                }
                let out = dst.join(&name);
                if p.is_dir() {
                    copy_dir_rec(&p, &out);
                } else {
                    fs::copy(&p, &out).unwrap();
                }
            }
        }

        let orig = TempDbDir::new("pd_v5100_large_csr_orig");
        let mut hands = Vec::with_capacity(130);
        for g in 0..65usize {
            let p1 = format!("LReg_{:03}_A", g);
            let p2 = format!("LReg_{:03}_B", g);
            let p3 = format!("LReg_{:03}_C", g);
            for rep in 0..2usize {
                let idx = g * 2 + rep;
                let id_str = format!("940{:03}", idx);
                let ts = 1_797_200_000 + (idx as i64) * 10;
                hands.push(make_sample_hand(
                    Room::PokerStars,
                    &id_str,
                    ts,
                    &p1,
                    "As Ks",
                    &p2,
                    "Qd Qc",
                    &p3,
                    "",
                    format!("PokerStars Hand #{id_str}: Hold'em No Limit ($1/$2)"),
                ));
            }
        }
        assert_eq!(hands.len(), 130);

        let (mid_pid, next_pid, mid_count) = {
            let mut db = Database::open_or_create(&orig.0).unwrap();
            db.ingest_hands("large_csr.txt", hands, vec![]).unwrap();
            let seg = &db.segments()[0];
            let csr = seg.player_csr();
            assert!(
                csr.len() > 170,
                "expected > 170 CSR entries to hit Bloom-first O(log P) path, got {}",
                csr.len()
            );
            let mid = csr.len() / 2;
            let mid_e = csr[mid];
            let nxt_e = csr[mid + 1];
            assert!(mid_e.count >= 2);
            assert!(seg.checked_player_csr_entry(mid_e.player_id).unwrap().is_some());
            assert_eq!(
                seg.read_player_hands_ephemeral(mid_e.player_id).unwrap().len(),
                mid_e.count as usize
            );
            assert!(seg.checked_player_csr_entry(u64::MAX - 17).unwrap().is_none());
            (mid_e.player_id, nxt_e.player_id, mid_e.count)
        };

        let cases: [(&str, Box<dyn Fn(&mut pd_model::PlayerCsrEntry)>); 5] = [
            ("count_minus_1", Box::new(move |c| c.count = mid_count - 1)),
            ("count_zero", Box::new(|c| c.count = 0)),
            ("count_plus_10", Box::new(|c| c.count = c.count.saturating_add(10))),
            ("offset_plus_1", Box::new(|c| c.offset = c.offset.saturating_add(1))),
            ("dup_next_pid", Box::new(move |c| c.player_id = next_pid)),
        ];

        for (tag, mutator) in cases {
            let d = TempDbDir::new(&format!("pd_v5100_lcsr_{tag}"));
            copy_dir_rec(&orig.0, &d.0);
            let seg_dir = d.0.join("segments").join(segment_dir_name(1));
            let idx_path = seg_dir.join("player_csr.idx");
            let mut bytes = fs::read(&idx_path).unwrap();
            let sz = std::mem::size_of::<pd_model::PlayerCsrEntry>();
            let mut patched = false;
            for chunk in bytes.chunks_exact_mut(sz) {
                let mut entry: pd_model::PlayerCsrEntry = *bytemuck::from_bytes(chunk);
                if entry.player_id == mid_pid {
                    mutator(&mut entry);
                    chunk.copy_from_slice(bytemuck::bytes_of(&entry));
                    patched = true;
                    break;
                }
            }
            assert!(patched, "{tag}: mid_pid missing in player_csr.idx");
            fs::write(&idx_path, bytes).unwrap();

            let seg = SegmentReader::open(&seg_dir).unwrap();
            assert!(
                matches!(seg.checked_player_csr_entry(mid_pid), Err(StorageError::Corrupt { .. })),
                "{tag}: checked_player_csr_entry(mid_pid) must fail with Corrupt"
            );
            assert!(
                matches!(seg.read_player_hands_ephemeral(mid_pid), Err(StorageError::Corrupt { .. })),
                "{tag}: read_player_hands_ephemeral(mid_pid) must fail with Corrupt"
            );
            if tag == "dup_next_pid" {
                assert!(
                    matches!(seg.checked_player_csr_entry(next_pid), Err(StorageError::Corrupt { .. })),
                    "{tag}: checked_player_csr_entry(next_pid) must also reject duplicate pid"
                );
            }
        }
    }

    #[test]
    fn r8_p1_13_post_manifest_publish_commit_error_preserves_resources_on_restore_failure() {
        let h1 = make_sample_hand(
            Room::PokerStars,
            "R8-P1-13-SEED",
            1_700_800_000,
            "Alice",
            "Ah Ad",
            "Bob",
            "",
            "Charlie",
            "",
            "seed".into(),
        );
        let h2 = make_sample_hand(
            Room::PokerStars,
            "R8-P1-13-CH2",
            1_700_800_010,
            "Alice",
            "Kh Kd",
            "Bob",
            "",
            "Charlie",
            "",
            "ch2".into(),
        );
        let q_bad = (
            "pokerstars".to_string(),
            "PokerStars Hand #9913001: broken".to_string(),
            QuarantineReason::ParseError("bad13".into()),
        );

        // 1) Post-publish SQLite failure with successful manifest restoration:
        //    old manifest stays published, logs roll back cleanly, and uncommitted segment dir is deleted.
        {
            let tmp = TempDbDir::new("r8_p1_13_restore_ok");
            let mut db = Database::open_or_create(tmp.path()).unwrap();
            db.ingest_hands("u1.txt", vec![h1.clone()], vec![]).unwrap();
            let seg1_dir = tmp.path().join("segments").join(segment_dir_name(2));

            let uid2 = db.begin_streaming_upload("u2_fail.txt", IngestOptions::default()).unwrap();
            let mf_before = fs::read(tmp.path().join("manifest.json")).unwrap();
            let dedup_len_before = fs::metadata(tmp.path().join("dedup.idx")).unwrap().len();
            let prep = db
                .prepare_upload_chunk(uid2, vec![h2.clone()], vec![q_bad.clone()])
                .unwrap();
            let built = prep.build_segment().unwrap();
            db.meta
                .fail_after_manifest_publish_once
                .store(true, Ordering::Release);
            let err = db.commit_prepared_chunk(built);
            assert!(err.is_err(), "injected SQLite error after publish must fail");
            assert_eq!(fs::read(tmp.path().join("manifest.json")).unwrap(), mf_before);
            assert_eq!(
                fs::metadata(tmp.path().join("dedup.idx")).unwrap().len(),
                dedup_len_before
            );
            assert!(!seg1_dir.exists(), "restored manifest must drop uncommitted segment dir");
            assert!(!db.pending_commit_recovery_required);
            assert_eq!(db.count_quarantine().unwrap(), 0);
        }

        // 2) Post-publish SQLite failure + failed manifest restoration (R8-P1-13):
        //    next_manifest stays published on disk; logs, quarantine JSONL, and new segment MUST be preserved,
        //    further writes on the dirty handle must fail with Busy, and reopening recovers all state.
        {
            let tmp = TempDbDir::new("r8_p1_13_restore_fail");
            let mut db = Database::open_or_create(tmp.path()).unwrap();
            db.ingest_hands("u1.txt", vec![h1], vec![]).unwrap();
            let uid2 = db.begin_streaming_upload("u2_fail2.txt", IngestOptions::default()).unwrap();
            let mf_before = fs::read(tmp.path().join("manifest.json")).unwrap();
            let dedup_len_before = fs::metadata(tmp.path().join("dedup.idx")).unwrap().len();
            let prep = db
                .prepare_upload_chunk(uid2, vec![h2.clone()], vec![q_bad])
                .unwrap();
            let built = prep.build_segment().unwrap();
            let new_seg_dir = built.reader.as_ref().unwrap().dir().to_path_buf();
            db.meta
                .fail_after_manifest_publish_once
                .store(true, Ordering::Release);
            db.fail_manifest_restore_once = true;
            let err = db.commit_prepared_chunk(built);
            assert!(err.is_err(), "injected SQLite error after publish must fail");

            let mf_after = fs::read(tmp.path().join("manifest.json")).unwrap();
            assert_ne!(mf_after, mf_before, "failed restoration must leave next_manifest published");
            assert!(new_seg_dir.is_dir(), "must preserve new segment referenced by published manifest");
            assert!(
                fs::metadata(tmp.path().join("dedup.idx")).unwrap().len() > dedup_len_before,
                "must preserve appended dedup.idx entries referenced by published manifest"
            );
            let q_jsonl = tmp
                .path()
                .join("quarantine")
                .join(format!("upload_{uid2:06}.jsonl"));
            assert!(q_jsonl.is_file() && fs::metadata(&q_jsonl).unwrap().len() > 0);
            assert!(db.pending_commit_recovery_required);
            assert!(matches!(
                db.begin_streaming_upload("u3_blocked.txt", IngestOptions::default()),
                Err(StorageError::Busy(_))
            ));
            drop(db);

            // Reopen recovers upload row, quarantine log, and both hands cleanly!
            let rec = Database::open_or_create(tmp.path()).unwrap();
            assert_eq!(rec.fast_live_hand_count(), 2);
            let up2 = rec.get_upload(uid2).unwrap().expect("upload 2 recovered");
            assert_eq!(up2.hands_inserted, 1);
            assert_eq!(up2.hands_quarantined, 1);
            assert_eq!(rec.count_quarantine().unwrap(), 1);
            assert!(rec
                .get_hand_by_dedup_key(h2.hand_rec.dedup_key)
                .unwrap()
                .is_some());
        }
    }

    #[test]
    fn r8_p2_03_pending_compaction_over_scan_limit_returns_busy_not_empty() {
        let tmp = TempDbDir::new("r8_p2_03_busy");
        let mut db = Database::open_or_create(tmp.path()).unwrap();
        let h1 = make_sample_hand(
            Room::PokerStars,
            "R8-P2-03-1",
            1_700_810_000,
            "Alice",
            "Ah Ad",
            "Bob",
            "",
            "Charlie",
            "",
            "p1".into(),
        );
        let h2 = make_sample_hand(
            Room::PokerStars,
            "R8-P2-03-2",
            1_700_810_010,
            "Alice",
            "Kh Kd",
            "Bob",
            "",
            "Charlie",
            "",
            "p2".into(),
        );
        db.ingest_hands("u1.txt", vec![h1.clone(), h2], vec![]).unwrap();
        let keys = HashSet::from([h1.hand_rec.dedup_key]);

        // Unloaded dedup over scan limit (1 < 2 live hands) must return Busy, never Ok(empty).
        db.dedup.unload_dedup_index();
        assert!(matches!(
            db.lookup_hand_uids_by_dedup_keys_with_scan_limit(&keys, 1),
            Err(StorageError::Busy(_))
        ));

        // Even with dedup loaded in RAM, pending compaction + over scan limit must return Busy.
        db.dedup.ensure_dedup_loaded().unwrap();
        db.manifest.compaction_dedup_pending = true;
        let err = db.lookup_hand_uids_by_dedup_keys_with_scan_limit(&keys, 1);
        assert!(matches!(err, Err(StorageError::Busy(_))), "got {err:?}");

        // Within scan limit, fallback linear scan still succeeds cleanly.
        let ok = db
            .lookup_hand_uids_by_dedup_keys_with_scan_limit(&keys, 10)
            .unwrap();
        assert_eq!(ok.get(&h1.hand_rec.dedup_key).copied(), Some(1));
    }

    #[test]
    fn r9_p1_12_log_rollback_failure_latches_recovery_required_both_branches() {
        let h1 = make_sample_hand(
            Room::PokerStars,
            "R9-P1-12-1",
            1_700_820_000,
            "Alice",
            "Ah Ad",
            "Bob",
            "",
            "Charlie",
            "",
            "h1".into(),
        );
        let h2 = make_sample_hand(
            Room::PokerStars,
            "R9-P1-12-2",
            1_700_820_010,
            "Alice",
            "Kh Kd",
            "Bob",
            "",
            "Charlie",
            "",
            "h2".into(),
        );
        let q_bad = (
            "PokerStars".to_string(),
            "bad".to_string(),
            pd_model::QuarantineReason::ParseError("synthetic".into()),
        );

        // 1) Pre-publish failure + logs.rollback() failure: must latch pending_commit_recovery_required
        //    and block further mutations until reopen.
        {
            let tmp = TempDbDir::new("r9_p1_12_pre_pub_rb_fail");
            let mut db = Database::open_or_create(tmp.path()).unwrap();
            db.ingest_hands("u1.txt", vec![h1.clone()], vec![]).unwrap();
            let uid2 = db
                .begin_streaming_upload("u2_rb1.txt", IngestOptions::default())
                .unwrap();
            let built = db
                .prepare_upload_chunk(uid2, vec![h2.clone()], vec![q_bad.clone()])
                .unwrap()
                .build_segment()
                .unwrap();
            let blocking_tmp_dir = tmp.path().join("manifest.json.tmp");
            fs::create_dir(&blocking_tmp_dir).unwrap();
            db.fail_log_rollback_once = true;
            let err = db.commit_prepared_chunk(built);
            assert!(
                matches!(err, Err(StorageError::Corrupt { .. })),
                "expected Corrupt on rollback failure, got {err:?}"
            );
            assert!(db.pending_commit_recovery_required);
            assert!(matches!(
                db.begin_streaming_upload("u3_blocked.txt", IngestOptions::default()),
                Err(StorageError::Busy(_))
            ));
            drop(db);
            let _ = fs::remove_dir_all(&blocking_tmp_dir);

            let rec = Database::open_or_create(tmp.path()).unwrap();
            assert_eq!(rec.fast_live_hand_count(), 1);
            assert!(rec
                .get_hand_by_dedup_key(h1.hand_rec.dedup_key)
                .unwrap()
                .is_some());
        }

        // 2) Post-publish failure + manifest restore OK + logs.rollback() failure: must also latch.
        {
            let tmp = TempDbDir::new("r9_p1_12_post_pub_rb_fail");
            let mut db = Database::open_or_create(tmp.path()).unwrap();
            db.ingest_hands("u1.txt", vec![h1.clone()], vec![]).unwrap();
            let uid2 = db
                .begin_streaming_upload("u2_rb2.txt", IngestOptions::default())
                .unwrap();
            let built = db
                .prepare_upload_chunk(uid2, vec![h2], vec![q_bad])
                .unwrap()
                .build_segment()
                .unwrap();
            db.meta
                .fail_after_manifest_publish_once
                .store(true, Ordering::Release);
            db.fail_log_rollback_once = true;
            let err = db.commit_prepared_chunk(built);
            assert!(
                matches!(err, Err(StorageError::Corrupt { .. })),
                "expected Corrupt on post-publish rollback failure, got {err:?}"
            );
            assert!(db.pending_commit_recovery_required);
            assert!(matches!(
                db.begin_streaming_upload("u3_blocked.txt", IngestOptions::default()),
                Err(StorageError::Busy(_))
            ));
            drop(db);

            let rec = Database::open_or_create(tmp.path()).unwrap();
            assert_eq!(rec.fast_live_hand_count(), 1);
        }
    }

    #[test]
    fn r10_p1_12_ev_overlay_rollback_and_backfill_recovery_latch() {
        let mk_turn_3way = |hand_id: &str,
                            c1: &str,
                            c2: &str,
                            c3: &str,
                            raw_text: String|
         -> CanonicalHand {
            let mut boards = BoardSet::EMPTY;
            let bc: Vec<Card> = ["2c", "7d", "9h", "Jc", "3s"]
                .into_iter()
                .map(|s| Card::parse(s).unwrap())
                .collect();
            boards.set_board(0, &bc);
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: hand_id.to_string(),
                tournament_id: None,
                table_name: "T3Way".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_700_900_000,
                sb_units: 5_000,
                bb_units: 10_000,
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
                total_pot_reported: Some(300_000),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                buyin_currency: Currency::Usd,
                buyin_known: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Alice3".into(),
                        starting_stack: 100_000,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens(c1),
                        is_hero: !c1.is_empty(),
                        is_sitting_out: false,
                        showed_hand: !c1.is_empty(),
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Bob3".into(),
                        starting_stack: 100_000,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens(c2),
                        is_hero: !c2.is_empty(),
                        is_sitting_out: false,
                        showed_hand: !c2.is_empty(),
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 3,
                        player_name: "Charlie3".into(),
                        starting_stack: 100_000,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens(c3),
                        is_hero: !c3.is_empty(),
                        is_sitting_out: false,
                        showed_hand: !c3.is_empty(),
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Call, 10_000),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 5_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Turn,
                        action: ActionKind::Bet,
                        amount: 90_000,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 1000,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 2,
                        street: Street::Turn,
                        action: ActionKind::Call,
                        amount: 90_000,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 1000,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 3,
                        street: Street::Turn,
                        action: ActionKind::Call,
                        amount: 90_000,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 1000,
                        synthesized: false,
                    },
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 300_000),
                ],
                boards,
                raw_text,
            };
            let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
            pd_equity::enrich_hand(&mut ch);
            let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
            ch
        };

        // 1) `rollback_upload` writing replacement EV records: SQLite commit failure + log
        //    rollback failure must return Corrupt, latch pending_commit_recovery_required,
        //    block further mutations (including backfill & another rollback), and truncate the
        //    aborted EV overlay tail cleanly on reopen so unrelated later EV appends never absorb it.
        {
            let tmp = TempDbDir::new("r10_p1_12_rollback_ev_latch");
            let h1 = mk_turn_3way("991201", "Ah Ad", "", "", "h1\n".into());
            let h2 = mk_turn_3way("991201", "", "Kh Kd", "", "h2\n".into());
            let h3 = mk_turn_3way("991201", "", "", "Qd Qc", "h3\n".into());
            let dedup_key = h1.hand_rec.dedup_key;

            let mut db = Database::open_or_create(tmp.path()).unwrap();
            db.ingest_hands("u1.txt", vec![h1], vec![]).unwrap();
            let u2 = db.ingest_hands("u2.txt", vec![h2], vec![]).unwrap().upload_id;
            db.ingest_hands("u3.txt", vec![h3], vec![]).unwrap();

            let ev_len_before = fs::metadata(tmp.path().join("ev_overlay.log")).unwrap().len();
            let ev_cnt_before = db.dedup.on_disk_ev_overlay_count();
            assert_eq!(ev_cnt_before, 6);
            let stored_before = db.get_hand_by_dedup_key(dedup_key).unwrap().unwrap();
            assert_ne!(
                stored_before.hand.flags & pd_model::hand_flags::HAS_ALLIN_EQUITY,
                0
            );
            let ev_before_units = stored_before.players[0].ev_net_units;

            db.fail_ev_overlay_commit_once = true;
            db.fail_log_rollback_once = true;
            let err = db.rollback_upload(u2);
            assert!(
                matches!(err, Err(StorageError::Corrupt { .. })),
                "expected Corrupt when EV overlay rollback fails, got {err:?}"
            );
            assert!(db.pending_commit_recovery_required);
            assert!(matches!(
                db.begin_streaming_upload("blocked.txt", IngestOptions::default()),
                Err(StorageError::Busy(_))
            ));
            assert!(matches!(db.rollback_upload(u2), Err(StorageError::Busy(_))));
            assert!(matches!(
                db.backfill_missing_ev_overlays_cancellable(true, None),
                Err(StorageError::Busy(_))
            ));
            let ev_len_dirty = fs::metadata(tmp.path().join("ev_overlay.log")).unwrap().len();
            assert!(
                ev_len_dirty > ev_len_before,
                "fault injection should have left aborted EV records on disk prior to reopen"
            );
            drop(db);

            // Reopen truncates aborted tail down to committed count and allows unrelated commits safely.
            let mut reopened = Database::open_or_create(tmp.path()).unwrap();
            assert!(!reopened.pending_commit_recovery_required);
            assert_eq!(
                fs::metadata(tmp.path().join("ev_overlay.log")).unwrap().len(),
                ev_len_before
            );
            assert_eq!(reopened.dedup.on_disk_ev_overlay_count(), ev_cnt_before);
            let stored_after = reopened.get_hand_by_dedup_key(dedup_key).unwrap().unwrap();
            assert_eq!(stored_after.players[0].ev_net_units, ev_before_units);

            let h_unrel_a = mk_turn_3way("991202", "As Ac", "", "", "ha\n".into());
            let h_unrel_b = mk_turn_3way("991202", "As Ac", "Ks Kc", "Qs Qc", "hb\n".into());
            reopened.ingest_hands("u4.txt", vec![h_unrel_a], vec![]).unwrap();
            reopened.ingest_hands("u5.txt", vec![h_unrel_b], vec![]).unwrap();
            let stored_after_unrel = reopened.get_hand_by_dedup_key(dedup_key).unwrap().unwrap();
            assert_eq!(
                stored_after_unrel.players[0].ev_net_units, ev_before_units,
                "unrelated later EV append must not absorb aborted rollback tail"
            );
        }

        // 2) `backfill_missing_ev_overlays_cancellable`: SQLite failure + log rollback failure
        //    must also latch pending_commit_recovery_required and truncate safely on reopen.
        {
            let tmp = TempDbDir::new("r10_p1_12_backfill_ev_latch");
            let h1 = mk_turn_3way("991211", "Ah Ad", "", "", "bf1\n".into());
            let h2 = mk_turn_3way("991211", "Ah Ad", "Kh Kd", "Qd Qc", "bf2\n".into());
            {
                let mut db = Database::open_or_create(tmp.path()).unwrap();
                db.ingest_hands("u1.txt", vec![h1], vec![]).unwrap();
                db.ingest_hands("u2.txt", vec![h2], vec![]).unwrap();
            }
            // Simulate legacy DB with live card overlays (`ev_overlay.log` truncated to 16B header, committed=0).
            {
                let f = fs::OpenOptions::new()
                    .write(true)
                    .open(tmp.path().join("ev_overlay.log"))
                    .unwrap();
                f.set_len(16).unwrap();
            }
            {
                let conn = rusqlite::Connection::open(tmp.path().join("meta.sqlite")).unwrap();
                conn.execute(
                    "DELETE FROM db_settings WHERE key = 'ev_overlay_committed_for_gen'",
                    [],
                )
                .unwrap();
            }
            {
                let mf_path = tmp.path().join("manifest.json");
                let mut mf: DbManifest =
                    serde_json::from_slice(&fs::read(&mf_path).unwrap()).unwrap();
                mf.ev_overlay_committed_count = Some(0);
                mf.ev_overlay_backfill_pending = false;
                fs::write(&mf_path, serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
            }
            let mut db = Database::open_or_create(tmp.path()).unwrap();
            assert_eq!(db.dedup.on_disk_ev_overlay_count(), 0);
            db.manifest.ev_overlay_backfill_pending = true;
            db.fail_ev_overlay_commit_once = true;
            db.fail_log_rollback_once = true;
            let err = db.backfill_missing_ev_overlays_cancellable(true, None);
            assert!(
                matches!(err, Err(StorageError::Corrupt { .. })),
                "expected Corrupt when backfill EV log rollback fails, got {err:?}"
            );
            assert!(db.pending_commit_recovery_required);
            assert!(matches!(
                db.backfill_missing_ev_overlays_cancellable(true, None),
                Err(StorageError::Busy(_))
            ));
            drop(db);

            let mut reopened = Database::open_or_create(tmp.path()).unwrap();
            assert!(!reopened.pending_commit_recovery_required);
            assert_eq!(reopened.dedup.on_disk_ev_overlay_count(), 0);
            reopened.manifest.ev_overlay_backfill_pending = true;
            let added = reopened
                .backfill_missing_ev_overlays_cancellable(true, None)
                .unwrap();
            assert_eq!(added, 3);
            assert_eq!(reopened.dedup.on_disk_ev_overlay_count(), 3);
        }

        // 3) `commit_ev_overlays_append`: `Ok(false)` + rollback failure AND count mismatch guard.
        {
            let tmp = TempDbDir::new("r10_p1_12_direct_ev_writer");
            let mut db = Database::open_or_create(tmp.path()).unwrap();
            let rec = EvOverlayRec {
                hand_uid: 1,
                ev_net_units: 42,
                upload_id: 1,
                seat_no: 1,
                flags: 1,
                flop_hand_class: 0,
                turn_hand_class: 0,
                river_hand_class: 0,
                _pad: [0; 3],
                ev_seq: 0,
            };
            assert!(matches!(
                db.dedup.commit_ev_overlays_append(&[rec], Some(99), false, |_| Ok(true)),
                Err(dedup::EvOverlayCommitError::Storage(StorageError::Corrupt { .. }))
            ));
            assert!(matches!(
                db.dedup.commit_ev_overlays_append(&[rec], Some(0), true, |_| Ok(false)),
                Err(dedup::EvOverlayCommitError::RollbackFailed {
                    commit_err: None,
                    ..
                })
            ));
        }
    }

    #[test]
    fn r11_p1_12_carry_sqlite_ev_count_across_generation_bump_after_manifest_failure() {
        let mk_turn_3way = |hand_id: &str, c1: &str, c2: &str, c3: &str| -> pd_model::CanonicalHand {
            use pd_model::{
                canonicalize_and_verify, ActionKind, BoardSet, Card, Currency, GameFormat,
                GameType, HoleCards, RawEvent, RawParsedHand, RawSeat, Street,
            };
            let parse_cards = |s: &str| -> Vec<Card> {
                if s.trim().is_empty() {
                    Vec::new()
                } else {
                    s.split_whitespace()
                        .map(|tok| Card::parse(tok).unwrap())
                        .collect()
                }
            };
            let mut boards = BoardSet::EMPTY;
            boards.set_board(0, &parse_cards("2c 7d 9h Js"));
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: hand_id.into(),
                tournament_id: None,
                table_name: "R11EvDur".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_797_300_000,
                sb_units: 5_000,
                bb_units: 10_000,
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
                total_pot_reported: Some(300_000),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "P1".into(),
                        starting_stack: 100_000,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens(c1),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: !c1.is_empty(),
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "P2".into(),
                        starting_stack: 100_000,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens(c2),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: !c2.is_empty(),
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 3,
                        player_name: "P3".into(),
                        starting_stack: 100_000,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens(c3),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: !c3.is_empty(),
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Call, 10_000),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 5_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Turn,
                        action: ActionKind::Bet,
                        amount: 90_000,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 1000,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 2,
                        street: Street::Turn,
                        action: ActionKind::Call,
                        amount: 90_000,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 1000,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 3,
                        street: Street::Turn,
                        action: ActionKind::Call,
                        amount: 90_000,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 1000,
                        synthesized: false,
                    },
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 300_000),
                ],
                boards,
                raw_text: String::new(),
            };
            let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
            pd_equity::enrich_hand(&mut ch);
            let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
            ch
        };

        let mk_ordinary = |hand_id: &str| -> pd_model::CanonicalHand {
            use pd_model::{
                canonicalize_and_verify, ActionKind, BoardSet, Currency, GameFormat, GameType,
                HoleCards, RawEvent, RawParsedHand, RawSeat, Street,
            };
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: hand_id.into(),
                tournament_id: None,
                table_name: "R11Ord".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_797_300_100,
                sb_units: 5_000,
                bb_units: 10_000,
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
                total_pot_reported: Some(15_000),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "OrdA".into(),
                        starting_stack: 100_000,
                        bounty: 0,
                        hole_cards: HoleCards::EMPTY,
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "OrdB".into(),
                        starting_stack: 100_000,
                        bounty: 0,
                        hole_cards: HoleCards::EMPTY,
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 5_000),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 10_000),
                ],
                boards: BoardSet::EMPTY,
                raw_text: String::new(),
            };
            let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
            pd_equity::enrich_hand(&mut ch);
            ch
        };

        // Case A: rollback_upload post-commit manifest.json.tmp failure -> blocker removed ->
        // ordinary chunk advances manifest_generation G -> G+1 -> reopen must NOT truncate EV!
        for same_handle in [false, true] {
            let tmp = TempDbDir::new(if same_handle {
                "r11_p1_12_rb_same_handle"
            } else {
                "r11_p1_12_rb_reopen"
            });
            let h1 = mk_turn_3way("991301", "Ah Ad", "", "");
            let h2 = mk_turn_3way("991301", "", "Kh Kd", "");
            let h3 = mk_turn_3way("991301", "", "", "Qd Qc");
            let dedup_key = h1.hand_rec.dedup_key;

            let mut db = Database::open_or_create(tmp.path()).unwrap();
            db.ingest_hands("u1.txt", vec![h1], vec![]).unwrap();
            let u2 = db.ingest_hands("u2.txt", vec![h2], vec![]).unwrap().upload_id;
            db.ingest_hands("u3.txt", vec![h3], vec![]).unwrap();
            let ev_expected_units = db
                .get_hand_by_dedup_key(dedup_key)
                .unwrap()
                .unwrap()
                .players[0]
                .ev_net_units;
            assert_eq!(db.dedup.on_disk_ev_overlay_count(), 6);

            let blocking_tmp_dir = tmp.path().join("manifest.json.tmp");
            fs::create_dir(&blocking_tmp_dir).unwrap();
            let rb_res = db.rollback_upload(u2);
            assert!(rb_res.is_err(), "manifest.json.tmp blocker must fail rollback manifest publish");
            assert!(!db.pending_commit_recovery_required);
            let ev_after_rb = db.dedup.on_disk_ev_overlay_count();
            assert_eq!(ev_after_rb, 9);
            let gen_before = db.manifest_generation();

            fs::remove_dir_all(&blocking_tmp_dir).unwrap();
            if same_handle {
                db.ingest_hands("ord.txt", vec![mk_ordinary("991302")], vec![]).unwrap();
                assert!(db.manifest_generation() > gen_before);
                assert_eq!(db.manifest.ev_overlay_committed_count, Some(ev_after_rb));
                drop(db);
            } else {
                drop(db);
                let mut reopened1 = Database::open_or_create(tmp.path()).unwrap();
                assert_eq!(reopened1.dedup.on_disk_ev_overlay_count(), ev_after_rb);
                reopened1
                    .ingest_hands("ord.txt", vec![mk_ordinary("991302")], vec![])
                    .unwrap();
                assert!(reopened1.manifest_generation() > gen_before);
                assert_eq!(reopened1.manifest.ev_overlay_committed_count, Some(ev_after_rb));
                drop(reopened1);
            }

            let reopened2 = Database::open_or_create(tmp.path()).unwrap();
            assert_eq!(
                reopened2.dedup.on_disk_ev_overlay_count(),
                ev_after_rb,
                "rollback EV overlays must survive generation bump and reopen without truncation"
            );
            assert_eq!(
                reopened2.get_hand_by_dedup_key(dedup_key).unwrap().unwrap().players[0].ev_net_units,
                ev_expected_units
            );
        }

        // Case B: backfill post-commit manifest.json.tmp failure (both manifest Some(0)/None and same_handle/reopen) ->
        // ordinary chunk advances G -> G+1 -> reopen must preserve all backfilled EV records!
        for manifest_some_zero in [true, false] {
            for same_handle in [false, true] {
                let tmp = TempDbDir::new(match (manifest_some_zero, same_handle) {
                    (true, false) => "r11_p1_12_bf_some0",
                    (true, true) => "r11_p1_12_bf_some0_same",
                    (false, false) => "r11_p1_12_bf_none",
                    (false, true) => "r11_p1_12_bf_none_same",
                });
                let h1 = mk_turn_3way("991311", "Ah Ad", "", "");
                let h2 = mk_turn_3way("991311", "", "Kh Kd", "Qd Qc");
                let dedup_key = h1.hand_rec.dedup_key;
                let expected_ev_units;
                {
                    let mut db = Database::open_or_create(tmp.path()).unwrap();
                    db.ingest_hands("u1.txt", vec![h1], vec![]).unwrap();
                    db.ingest_hands("u2.txt", vec![h2], vec![]).unwrap();
                    expected_ev_units = db
                        .get_hand_by_dedup_key(dedup_key)
                        .unwrap()
                        .unwrap()
                        .players[0]
                        .ev_net_units;
                }
                {
                    let f = fs::OpenOptions::new()
                        .write(true)
                        .open(tmp.path().join("ev_overlay.log"))
                        .unwrap();
                    f.set_len(16).unwrap();
                }
                {
                    let conn = rusqlite::Connection::open(tmp.path().join("meta.sqlite")).unwrap();
                    conn.execute(
                        "DELETE FROM db_settings WHERE key = 'ev_overlay_committed_for_gen'",
                        [],
                    )
                    .unwrap();
                }
                {
                    let mf_path = tmp.path().join("manifest.json");
                    let mut mf: DbManifest =
                        serde_json::from_slice(&fs::read(&mf_path).unwrap()).unwrap();
                    mf.ev_overlay_committed_count = manifest_some_zero.then_some(0);
                    mf.ev_overlay_backfill_pending = false;
                    fs::write(&mf_path, serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
                }

                let mut db = Database::open_or_create(tmp.path()).unwrap();
                db.manifest.ev_overlay_backfill_pending = true;
                let gen_before = db.manifest_generation();
                let blocking_tmp_dir = tmp.path().join("manifest.json.tmp");
                fs::create_dir(&blocking_tmp_dir).unwrap();
                let bf_err = db.backfill_missing_ev_overlays_cancellable(true, None);
                assert!(bf_err.is_err(), "manifest.json.tmp blocker must fail backfill publish");
                assert_eq!(db.dedup.on_disk_ev_overlay_count(), 3);
                fs::remove_dir_all(&blocking_tmp_dir).unwrap();
                if same_handle {
                    db.ingest_hands("ord.txt", vec![mk_ordinary("991312")], vec![])
                        .unwrap();
                    assert!(db.manifest_generation() > gen_before);
                    assert_eq!(db.manifest.ev_overlay_committed_count, Some(3));
                    drop(db);
                } else {
                    drop(db);
                    let mut reopened1 = Database::open_or_create(tmp.path()).unwrap();
                    assert_eq!(reopened1.dedup.on_disk_ev_overlay_count(), 3);
                    reopened1
                        .ingest_hands("ord.txt", vec![mk_ordinary("991312")], vec![])
                        .unwrap();
                    assert!(reopened1.manifest_generation() > gen_before);
                    assert_eq!(reopened1.manifest.ev_overlay_committed_count, Some(3));
                    drop(reopened1);
                }

                let reopened2 = Database::open_or_create(tmp.path()).unwrap();
                assert_eq!(reopened2.dedup.on_disk_ev_overlay_count(), 3);
                assert_eq!(reopened2.manifest.ev_overlay_committed_count, Some(3));
                assert_eq!(
                    reopened2.get_hand_by_dedup_key(dedup_key).unwrap().unwrap().players[0].ev_net_units,
                    expected_ev_units
                );
            }
        }
    }

    #[test]
    fn v5106_batch_no_raw_tournament_slice_and_max_pid_parity() {
        let tmp = TempDbDir::new("v5106_batch_no_raw");
        let mut db = Database::open_or_create(tmp.path()).unwrap();
        let h1 = make_sample_hand(
            Room::PokerStars,
            "992001",
            1_797_300_000,
            "Alpha",
            "Ah Ad",
            "Bravo",
            "",
            "Charlie",
            "",
            "raw_hand_992001".to_string(),
        );
        let h2 = make_sample_hand(
            Room::PokerStars,
            "992002",
            1_797_300_060,
            "Alpha",
            "Kh Kd",
            "Bravo",
            "Qh Qd",
            "Charlie",
            "",
            "raw_hand_992002".to_string(),
        );
        let h3 = make_sample_hand(
            Room::PokerStars,
            "992003",
            1_797_300_120,
            "Alpha",
            "Jh Js",
            "Bravo",
            "",
            "Charlie",
            "",
            "raw_hand_992003".to_string(),
        );
        let r1 = db.ingest_hands("u1.txt", vec![h1, h2], vec![]).unwrap();
        let r2 = db.ingest_hands("u2.txt", vec![h3], vec![]).unwrap();
        // Overlay on u1's first hand via duplicate ingest, plus tombstone u2 cleanly.
        let h1_ov = make_sample_hand(
            Room::PokerStars,
            "992001",
            1_797_300_000,
            "Alpha",
            "",
            "Bravo",
            "Jh Jd",
            "Charlie",
            "Th Td",
            "raw_hand_992001_ov".to_string(),
        );
        let _r3 = db.ingest_hands("u3.txt", vec![h1_ov], vec![]).unwrap();
        db.rollback_upload(r2.upload_id).unwrap();

        let uid_alive_1 = r1.first_hand_uid.unwrap();
        let uid_alive_2 = uid_alive_1 + 1;
        let uid_dead = r2.first_hand_uid.unwrap();
        let query_uids = [uid_alive_2, 999_999_999, uid_dead, uid_alive_1, uid_alive_2];
        let batch = db.get_hand_records_batch_no_raw(&query_uids).unwrap();
        assert_eq!(batch.len(), query_uids.len());
        assert!(batch[1].is_none(), "missing uid must be None");
        assert!(batch[2].is_none(), "tombstoned uid must be None");

        for (slot, uid) in [(0, uid_alive_2), (3, uid_alive_1), (4, uid_alive_2)] {
            let expected = db.get_hand_by_uid(uid).unwrap().unwrap();
            let got = batch[slot].as_ref().unwrap();
            assert_eq!(got.hand.hand_uid, expected.hand.hand_uid);
            assert_eq!(got.hand.flags, expected.hand.flags);
            assert_eq!(got.events.len(), expected.events.len());
            assert_eq!(got.players.len(), expected.players.len());
            assert_eq!(got.room_hand_id_num, expected.room_hand_id_num);
            assert!(got.raw_text.is_empty(), "batch no_raw must skip raw_text");
            for (gp, ep) in got.players.iter().zip(expected.players.iter()) {
                assert_eq!(gp.player_id, ep.player_id);
                assert_eq!(gp.hole_len, ep.hole_len);
                assert_eq!(gp.hole_cards, ep.hole_cards);
                assert_eq!(gp.ev_net_units, ep.ev_net_units);
            }
        }

        // Verify tournament_hashes_slice agrees with per-index tournament_hash().
        for seg in db.segments() {
            let expected_hashes: Vec<u64> = (0..seg.header().n_hands as u32)
                .map(|idx| seg.tournament_hash(idx))
                .collect();
            if let Some(slice) = seg.tournament_hashes_slice() {
                assert_eq!(slice, expected_hashes.as_slice());
            } else {
                assert!(expected_hashes.iter().all(|&v| v == 0));
            }
        }

        // Verify max_player_id_fast matches actual max player ID.
        let expected_max = db.list_all_player_ids().unwrap().into_iter().max().unwrap_or(0);
        assert_eq!(db.max_player_id_fast(), expected_max);
    }

    #[test]
    fn built_chunk_discard_removes_uncommitted_segment_dir() {
        let tmp = TempDbDir::new("built_chunk_discard");
        let mut db = Database::open_or_create(tmp.path()).unwrap();
        let upload_id = db
            .begin_streaming_upload("discard_test.txt", IngestOptions::default())
            .unwrap();
        let h1 = make_sample_hand(
            Room::PokerStars,
            "995001",
            1_797_301_000,
            "Alpha",
            "As Kd",
            "Bravo",
            "Qh Qc",
            "Charlie",
            "",
            "raw_hand_995001".to_string(),
        );
        let prep = db.prepare_upload_chunk(upload_id, vec![h1], vec![]).unwrap();
        let built = prep.build_segment().unwrap();
        let seg_dir = built
            .segment_dir
            .clone()
            .expect("built chunk should hold uncommitted segment_dir");
        assert!(seg_dir.exists(), "segment dir should exist after build_segment");
        built.discard();
        assert!(!seg_dir.exists(), "discard() must remove uncommitted segment dir");
        assert_eq!(db.segments().len(), 0);
        assert_eq!(db.fast_live_hand_count(), 0);
    }

    #[test]
    fn v50122_backfill_sibling_mystery_and_lazy_cache_invalidation() {
        assert_eq!(CURRENT_HEADER_BACKFILL_VERSION, 4);
        let tmp = TempDbDir::new("v50122_bf");
        let mut db = Database::open_or_create(tmp.path()).unwrap();
        let make_t = |id: &str, ts: i64, raw_text: &str| {
            let mut h = make_sample_hand(
                Room::WptGlobal,
                id,
                ts,
                "Hero",
                "As Kd",
                "Vil",
                "Qh Qc",
                "Seat3",
                "",
                raw_text.to_string(),
            );
            h.hand_rec.format = GameFormat::Mtt as u8;
            h.hand_rec.buyin_cents = 11_000;
            h.hand_rec.buyin_currency = Currency::Usd as u8;
            h.hand_rec.flags |= hand_flags::BUYIN_KNOWN;
            h.tournament_id = Some("596516".to_string());
            h
        };
        let h_pre = make_t(
            "bf_pre",
            1_797_400_100,
            "PokerStars Hand #1: Tournament #596516, $110 Daily Crown Friday Main Event Hold'em No Limit",
        );
        let h_elim = make_t(
            "bf_elim",
            1_797_400_200,
            "PokerStars Hand #2: Tournament #596516, $110 Daily Crown Friday Main Event Hold'em No Limit\nHero wins the $100.00 bounty for eliminating Vil",
        );
        // Directory source_path simulates WPT_Open.pddb upload_id=2 (no filename hint).
        db.ingest_hands(r"E:\db\wpt", vec![h_pre, h_elim], vec![])
            .unwrap();

        // Populate lazy caches and confirm upload invalidates them.
        let sig = db.db_snapshot_sig();
        let mut m0 = HashMap::new();
        m0.insert((Room::WptGlobal as u8, 123u64), 500_000i64);
        db.store_tourney_s0(sig.clone(), Arc::new(m0));
        let mut m1 = HashMap::new();
        m1.insert((42u64, Room::WptGlobal as u8, 123u64), 500_000i64);
        db.store_subject_s0(sig.clone(), 99, Arc::new(m1));
        let mut m2 = HashMap::new();
        m2.insert((Room::WptGlobal as u8, 123u64), (100i64, 1u64));
        db.store_mystery_bounty_starts(sig, Arc::new(m2));
        assert!(db.cached_tourney_s0().is_some());
        assert!(db.cached_subject_s0(99).is_some());
        assert!(db.cached_mystery_bounty_starts().is_some());

        let rep = db
            .backfill_hand_headers(|_room, raw, existing| {
                if pd_model::raw_text_has_bounty_elim_award(raw) {
                    Some((
                        GameFormat::MysteryBounty as u8,
                        existing.buyin_cents,
                        existing.bounty_pool_cents,
                        existing.buyin_currency,
                        existing.flags | hand_flags::HAS_PKO | hand_flags::HAS_BOUNTY_ELIM,
                    ))
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(rep.hands_updated, 2, "both elim and pre-bounty sibling hands must promote");
        for h in db.segments()[0].hands() {
            assert_eq!(h.format, GameFormat::MysteryBounty as u8);
            assert_ne!(h.flags & hand_flags::HAS_PKO, 0);
        }
        let elim_hand = db.segments()[0]
            .hands()
            .iter()
            .find(|h| h.timestamp_utc == 1_797_400_200)
            .unwrap();
        let pre_hand = db.segments()[0]
            .hands()
            .iter()
            .find(|h| h.timestamp_utc == 1_797_400_100)
            .unwrap();
        assert_ne!(elim_hand.flags & hand_flags::HAS_BOUNTY_ELIM, 0);
        assert_eq!(pre_hand.flags & hand_flags::HAS_BOUNTY_ELIM, 0);

        assert!(db.cached_tourney_s0().is_none());
        assert!(db.cached_subject_s0(99).is_none());
        assert!(db.cached_mystery_bounty_starts().is_none());
    }

    #[test]
    fn v50122_rocket_dash_lightweight_summary_and_missing_hashes_backfill() {
        let tmp = TempDbDir::new("v50122_rd_bf");
        let mut db = Database::open_or_create(tmp.path()).unwrap();

        let mut h_rd = make_sample_hand(
            Room::WptGlobal,
            "rd_1",
            1_797_500_000,
            "Hero",
            "As Kd",
            "Vil",
            "Qh Qc",
            "Seat3",
            "",
            "PokerStars Hand #10: Tournament #599060, Rocket Dash 10BB Hold'em No Limit".to_string(),
        );
        h_rd.hand_rec.format = GameFormat::RocketDash as u8;
        h_rd.tournament_id = Some("599060".to_string());

        let mut h_pre = make_sample_hand(
            Room::WptGlobal,
            "mh_pre",
            1_797_500_100,
            "Hero",
            "As Kd",
            "Vil",
            "Qh Qc",
            "Seat3",
            "",
            "PokerStars Hand #11: Tournament #596516, $110 Daily Crown Hold'em No Limit".to_string(),
        );
        h_pre.hand_rec.format = GameFormat::Mtt as u8;
        h_pre.tournament_id = Some("596516".to_string());

        let mut h_elim = make_sample_hand(
            Room::WptGlobal,
            "mh_elim",
            1_797_500_200,
            "Hero",
            "As Kd",
            "Vil",
            "Qh Qc",
            "Seat3",
            "",
            "PokerStars Hand #12: Tournament #596516, $110 Daily Crown Hold'em No Limit\nHero wins the $100.00 bounty for eliminating Vil".to_string(),
        );
        h_elim.hand_rec.format = GameFormat::Mtt as u8;
        h_elim.tournament_id = Some("596516".to_string());

        db.ingest_hands(r"E:\db\wpt", vec![h_rd, h_pre, h_elim], vec![])
            .unwrap();

        let lw = Database::read_lightweight_summary(tmp.path()).unwrap();
        assert!(
            lw.game_format_counts
                .iter()
                .any(|&(fmt, cnt)| fmt == GameFormat::RocketDash as u8 && cnt == 1),
            "read_lightweight_summary dropped RocketDash: {:?}",
            lw.game_format_counts
        );

        // Simulate legacy DB lacking `tournament_hashes.bin` before backfill.
        let th_path = tmp
            .path()
            .join("segments")
            .join(segment_dir_name(db.segments()[0].header().segment_id))
            .join("tournament_hashes.bin");
        drop(db);
        let _ = std::fs::remove_file(&th_path);

        let mut db = Database::open_or_create(tmp.path()).unwrap();
        assert!(!db.segments()[0].has_tournament_hashes());
        let rep = db
            .backfill_hand_headers_with_source(|_room, _src, raw, existing| {
                if pd_model::raw_text_has_bounty_elim_award(raw) {
                    Some((
                        GameFormat::MysteryBounty as u8,
                        existing.buyin_cents,
                        existing.bounty_pool_cents,
                        existing.buyin_currency,
                        existing.flags | hand_flags::HAS_PKO | hand_flags::HAS_BOUNTY_ELIM,
                    ))
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(rep.hands_updated, 2, "missing tournament_hashes.bin must rebuild before sibling promotion");
        assert!(db.segments()[0].has_tournament_hashes());
        let mb_cnt = db.segments()[0]
            .hands()
            .iter()
            .filter(|h| h.format == GameFormat::MysteryBounty as u8)
            .count();
        assert_eq!(mb_cnt, 2);
    }
}
