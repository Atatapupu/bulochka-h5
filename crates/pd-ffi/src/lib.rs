//! C ABI shared library (`pokerdesk.dll` / `libpokerdesk.so`) for Python SDK (`ctypes`)
//! and custom analytical scripts reading `.pddb` directly at native Rust/mmap speed.
//!
//! All returned `*mut c_char` JSON strings MUST be freed via [`pd_free_string`].
//! On error, functions returning `*mut c_char` return JSON `{"ok": false, "error": "..."}`
//! (and set the thread-local error buffer readable via [`pd_last_error`]), while functions
//! returning a handle return `NULL`.

mod ingest;
#[cfg(test)]
mod regress_player_id;

use pd_antifraud::{
    build_spin_blast_profile, compare_players_in_db, detect_account_changes,
    detect_chipdump_softplay, detect_coseat, evaluate_and_save_dynamic_cohort_cancellable,
    evaluate_dynamic_cohort_cancellable, evaluate_player_portrait, load_or_builtin_profile,
    parse_cohort_rule_expr, run_profile_cancellable, AccountChangeConfig, AntiFraudProfile,
    ChipdumpSoftplayConfig, CohortRule, CoseatConfig, RunProfileOptions, SimilarityConfig,
    SpinBlastConfig,
};
use pd_h2n::{
    apply_stat_to_popup, compile_h2n_popup, default_metric_for_stat, import_popup_from_config,
    new_empty_custom_popup, normalize_and_validate_custom_popup, resolve_stat_id_in_registry,
    sanitize_imported_popup, scan_h2n3_config, strip_nul, CompiledPopupBundle, ImportedPopup,
};
use pd_model::{
    ActionKind, Card, Currency, EventV2Rec, GameFormat, GameType, HandRec, PlayerHandRec, Position,
    Room, Street, UNIT_SCALE,
};
use pd_stats::{
    build_plain_stat_from_spec, canonical_table_position,
    compile_custom_stat_spec_into_registry_with_group, compile_custom_stats_two_pass_with_groups, compute_cell_distribution_cancellable,
    compute_cell_distribution_with_hands_cancellable, core_builtin_pack, default_registry,
    is_core_builtin_stat_id, portrait_cubes_pack, query_stat_hands_cancellable,
    query_stat_hands_with_minus_set_cancellable, CellDistributionRequest, CustomStatStoredSpec,
    DrilldownFilter, ExpressionBuilderSpec, ExpressionStatDef, HandSet, InlineDrilldownSpec,
    PlainBuilderSpec, QueryFilter, SizingBasis, StatDef, StatEngine, StatRegistry, StatValueMode,
    Subject, CANONICAL_NUMERIC_FIELDS, CORE_BUILTIN_STAT_IDS,
};
use pd_storage::{default_global_config_path, AliasRecord, CustomStatRecord, Database, GlobalConfigStore};
use serde_json::Value;
use std::cell::RefCell;
use std::ffi::{c_char, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

pub const PD_ABI_VERSION: u32 = 1;

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn set_last_error(msg: impl Into<String>) {
    let s = msg.into().replace('\0', " ");
    LAST_ERROR.with(|cell| {
        *cell.borrow_mut() = CString::new(s).ok();
    });
}

fn clear_last_error() {
    LAST_ERROR.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

fn panic_payload_msg(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

fn ffi_guard_json<F: FnOnce() -> *mut c_char>(fn_name: &str, f: F) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(ptr) => ptr,
        Err(payload) => err_json(format!("{fn_name} panicked: {}", panic_payload_msg(payload))),
    }
}

fn ffi_guard_i32<F: FnOnce() -> i32>(fn_name: &str, f: F) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(rc) => rc,
        Err(payload) => {
            set_last_error(format!("{fn_name} panicked: {}", panic_payload_msg(payload)));
            -1
        }
    }
}

fn ffi_guard_i64<F: FnOnce() -> i64>(fn_name: &str, f: F) -> i64 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(rc) => rc,
        Err(payload) => {
            set_last_error(format!("{fn_name} panicked: {}", panic_payload_msg(payload)));
            -1
        }
    }
}

fn ffi_guard_ptr<T, F: FnOnce() -> *mut T>(fn_name: &str, f: F) -> *mut T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(p) => p,
        Err(payload) => {
            set_last_error(format!("{fn_name} panicked: {}", panic_payload_msg(payload)));
            ptr::null_mut()
        }
    }
}

fn ffi_guard_void<F: FnOnce()>(fn_name: &str, f: F) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(f)) {
        set_last_error(format!("{fn_name} panicked: {}", panic_payload_msg(payload)));
    }
}

/// Opaque C handle wrapping a thread-safe `RwLock<pd_storage::Database>`.
pub struct PdDbHandle {
    db: RwLock<Database>,
}

/// Opaque cooperative cancellation token shared safely across threads.
pub struct PdCancelToken {
    flag: Arc<AtomicBool>,
}

fn read_db<'a>(
    db: *mut PdDbHandle,
    fn_name: &str,
) -> Result<std::sync::RwLockReadGuard<'a, Database>, String> {
    let Some(handle) = (unsafe { db.as_ref() }) else {
        return Err(format!("{fn_name}: null db handle"));
    };
    handle
        .db
        .read()
        .map_err(|_| format!("{fn_name}: database RwLock poisoned"))
}

fn write_db<'a>(
    db: *mut PdDbHandle,
    fn_name: &str,
) -> Result<std::sync::RwLockWriteGuard<'a, Database>, String> {
    let Some(handle) = (unsafe { db.as_ref() }) else {
        return Err(format!("{fn_name}: null db handle"));
    };
    handle
        .db
        .write()
        .map_err(|_| format!("{fn_name}: database RwLock poisoned"))
}

fn cancel_flag_from_ptr(tok: *const PdCancelToken) -> Option<Arc<AtomicBool>> {
    unsafe { tok.as_ref() }.map(|t| Arc::clone(&t.flag))
}

/// Zero-copy `#[repr(C)]` item delivered in batches to [`pd_iter_player_hands`] callbacks.
/// `hand` and `events` pointers reference ephemeral segment/block buffers valid STRICTLY
/// during the callback invocation — copy needed values before returning.
#[repr(C)]
pub struct PdPlayerHandBatchItem {
    pub hand: *const HandRec,
    pub events: *const EventV2Rec,
    pub event_count: u32,
    pub segment_id: u32,
    pub player: PlayerHandRec,
}

/// C callback invoked once per batch of up to `batch_size` player-hands.
/// Return `0` to continue iteration, or any non-zero value to stop early.
pub type PdPlayerHandBatchCb = extern "C" fn(
    items: *const PdPlayerHandBatchItem,
    count: usize,
    user_data: *mut c_void,
) -> i32;

/// Zero-copy `#[repr(C)]` whole-hand item delivered in batches to [`pd_iter_hands`] callbacks.
/// Gives direct access to `hand`, ALL seated `players[0..player_count]` (ordered by `seat_idx`),
/// and `events[0..event_count]` in bounded ~30 MB ephemeral RAM.
/// Pointers (`hand`, `players`, `events`) are valid STRICTLY during the callback invocation.
#[repr(C)]
pub struct PdHandBatchItem {
    pub hand: *const HandRec,
    pub players: *const PlayerHandRec,
    pub events: *const EventV2Rec,
    pub player_count: u32,
    pub event_count: u32,
    pub segment_id: u32,
    pub _pad: u32,
}

/// C callback invoked once per batch of up to `batch_size` whole hands.
/// Return `0` to continue iteration, or any non-zero value to stop early.
pub type PdHandBatchCb = extern "C" fn(
    items: *const PdHandBatchItem,
    count: usize,
    user_data: *mut c_void,
) -> i32;

/// Zero-copy `#[repr(C)]` whole-hand v2 item delivered by [`pd_iter_hands_filtered`].
/// Extends [`PdHandBatchItem`] with precomputed `#Game No` (`room_hand_id_num`) and
/// `tournament_hash` for zero-lookup Spin/BLAST chains and single-player CSR scans.
#[repr(C)]
pub struct PdHandBatchItemV2 {
    pub hand: *const HandRec,
    pub players: *const PlayerHandRec,
    pub events: *const EventV2Rec,
    pub room_hand_id_num: u64,
    pub tournament_hash: u64,
    pub player_count: u32,
    pub event_count: u32,
    pub segment_id: u32,
    pub _pad: u32,
}

/// C callback invoked once per batch of up to `batch_size` whole hands (`V2`).
/// Return `0` to continue iteration, or any non-zero value to stop early.
pub type PdHandBatchV2Cb = extern "C" fn(
    items: *const PdHandBatchItemV2,
    count: usize,
    user_data: *mut c_void,
) -> i32;

fn cstr_to_str<'a>(ptr: *const c_char) -> Option<&'a str> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Caller passes valid NUL-terminated UTF-8 C string.
    unsafe { CStr::from_ptr(ptr) }.to_str().ok()
}

fn cstr_to_opt_str<'a>(ptr: *const c_char, arg_name: &str) -> Result<Option<&'a str>, String> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: Caller passes valid NUL-terminated C string.
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map(Some)
        .map_err(|_| format!("{arg_name} is not valid UTF-8"))
}

fn into_c_string(s: String) -> *mut c_char {
    let clean = if s.contains('\0') {
        s.replace('\0', " ")
    } else {
        s
    };
    CString::new(clean)
        .map(CString::into_raw)
        .unwrap_or(ptr::null_mut())
}

fn ok_value(value: Value) -> *mut c_char {
    clear_last_error();
    into_c_string(value.to_string())
}

fn err_json(msg: impl Into<String>) -> *mut c_char {
    let msg = msg.into();
    set_last_error(&msg);
    let payload = serde_json::json!({
        "ok": false,
        "error": msg,
    });
    into_c_string(payload.to_string())
}

fn parse_room_str(s: &str) -> Option<Room> {
    match s.trim().to_ascii_lowercase().as_str() {
        "888" | "888poker" | "poker888" => Some(Room::Poker888),
        "coin" | "coinpoker" => Some(Room::CoinPoker),
        "ps" | "stars" | "pokerstars" => Some(Room::PokerStars),
        "gg" | "ggpoker" => Some(Room::GGPoker),
        "wpn" | "acr" => Some(Room::Wpn),
        "winamax" | "wmx" => Some(Room::Winamax),
        "ipoker" => Some(Room::IPoker),
        "wpt" | "wptglobal" => Some(Room::WptGlobal),
        "chico" | "betonline" => Some(Room::Chico),
        "clubgg" => Some(Room::ClubGG),
        "suprema" => Some(Room::Suprema),
        "clawpoker" | "claw" => Some(Room::ClawPoker),
        "party" | "partypoker" | "bwin" => Some(Room::PartyPoker),
        "pppoker" | "ppp" => Some(Room::PPPoker),
        "pokerdom" | "pdom" => Some(Room::Pokerdom),
        "xpoker" | "x-poker" | "xpk" => Some(Room::XPoker),
        "vbet" => Some(Room::VBet),
        _ => None,
    }
}

fn lookup_alias_global_or_db(
    db: &Database,
    obj: &Value,
    alias_name: Option<&str>,
    alias_id: Option<i64>,
) -> Result<Option<(AliasRecord, &'static str)>, String> {
    let clean_name = alias_name.map(str::trim).filter(|s| !s.is_empty());
    if clean_name.is_none() && alias_id.is_none() {
        return Ok(None);
    }
    let has_explicit_cfg = obj
        .get("config_path")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());
    let cfg_path = resolve_config_path_opt(Some(obj));
    match GlobalConfigStore::open_readonly_if_exists(&cfg_path) {
        Ok(Some(cfg)) => {
            if let Some(name) = clean_name {
                if let Some(rec) = cfg.get_alias_by_name(name).map_err(|e| e.to_string())? {
                    return Ok(Some((rec, "global")));
                }
            }
            if let Some(aid) = alias_id {
                if let Some(rec) = cfg.get_alias(aid).map_err(|e| e.to_string())? {
                    return Ok(Some((rec, "global")));
                }
            }
        }
        Ok(None) => {}
        Err(e) if has_explicit_cfg => {
            return Err(format!("open_readonly config failed: {e}"));
        }
        Err(_) => {}
    }

    if let Some(name) = clean_name {
        if let Some(rec) = db.get_alias_by_name(name).map_err(|e| e.to_string())? {
            return Ok(Some((rec, "db")));
        }
        let all = db.list_aliases().map_err(|e| e.to_string())?;
        if let Some(rec) = all
            .into_iter()
            .find(|a| a.name.eq_ignore_ascii_case(name))
        {
            return Ok(Some((rec, "db")));
        }
    }
    if let Some(aid) = alias_id {
        if let Some(rec) = db.get_alias(aid).map_err(|e| e.to_string())? {
            return Ok(Some((rec, "db")));
        }
    }
    Ok(None)
}

fn resolve_subject_from_val(db: &Database, obj: &Value) -> Result<Subject, String> {
    if let Some(sub_val) = obj.get("subject").filter(|v| !v.is_null()) {
        if let Some(sub_obj) = sub_val.as_object() {
            let is_alias = sub_obj
                .get("kind")
                .and_then(|v| v.as_str())
                .is_some_and(|k| k.trim().eq_ignore_ascii_case("alias"));
            if is_alias {
                let sub_name = sub_obj
                    .get("alias_name")
                    .or_else(|| sub_obj.get("name"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let sub_id = sub_obj.get("alias_id").and_then(|v| v.as_i64());
                if sub_name.is_some() || sub_id.is_some() {
                    let (rec, _) = lookup_alias_global_or_db(db, obj, sub_name, sub_id)?
                        .ok_or_else(|| {
                            if let Some(n) = sub_name {
                                format!("alias not found: '{n}'")
                            } else {
                                format!("alias not found: id={}", sub_id.unwrap_or_default())
                            }
                        })?;
                    return Subject::from_alias_record(db, &rec).map_err(|e| e.to_string());
                }
            }
        }
        return serde_json::from_value(sub_val.clone())
            .map_err(|e| format!("invalid subject JSON: {e}"));
    }
    if let Some(pv) = obj.get("player_id").filter(|v| !v.is_null()) {
        let pid = pv
            .as_u64()
            .ok_or_else(|| format!("invalid player_id: {pv} (expected a non-negative integer)"))?;
        return Ok(Subject::player(pid));
    }
    if let Some(alias) = obj
        .get("alias_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (rec, _) = lookup_alias_global_or_db(db, obj, Some(alias), None)?
            .ok_or_else(|| format!("alias not found: '{alias}'"))?;
        return Subject::from_alias_record(db, &rec).map_err(|e| e.to_string());
    }
    if let Some(aid) = obj.get("alias_id").and_then(|v| v.as_i64()) {
        let (rec, _) = lookup_alias_global_or_db(db, obj, None, Some(aid))?
            .ok_or_else(|| format!("alias not found: id={aid}"))?;
        return Subject::from_alias_record(db, &rec).map_err(|e| e.to_string());
    }
    if let Some(coh) = obj.get("cohort_name").and_then(|v| v.as_str()) {
        let rec = db
            .get_cohort_by_name(coh)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("cohort not found: '{coh}'"))?;
        return Subject::from_cohort_record(&rec).map_err(|e| e.to_string());
    }
    if let Some(name) = obj.get("player_name").and_then(|v| v.as_str()) {
        let room_opt = obj
            .get("room")
            .and_then(|v| v.as_str())
            .and_then(parse_room_str);
        if let Some(r) = room_opt {
            if let Some(pid) = db.resolve_player_id(r, name).map_err(|e| e.to_string())? {
                return Ok(Subject::player(pid));
            }
        }
        let matches = db
            .list_players(room_opt, Some(name), 50, 0)
            .map_err(|e| e.to_string())?;
        if let Some(exact) = matches
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
        {
            return Ok(Subject::player(exact.player_id));
        }
        return Err(format!("player not found: '{name}'"));
    }
    Ok(Subject::AllPlayers)
}

fn parse_optional_query(obj: &Value) -> Result<QueryFilter, String> {
    match obj.get("query").or_else(|| obj.get("filter")).filter(|v| !v.is_null()) {
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| {
            format!(
                "invalid query JSON: {e} (allowed keys: rooms, game_types ['Nlh'|'Plo4'|'Plo5'|'Plo6'|'ShortDeck'], game_formats, min_bb_units, max_bb_units, min_buyin_cents, max_buyin_cents, only_unknown_buyin, min_timestamp_utc, max_timestamp_utc, min_table_max, max_table_max, min_players, max_players, positions, stack_filters, allin_mode, exclude_walks, only_with_hole_cards, board_texture_all/any/none, hand_flags_all/none)"
            )
        }),
        None => Ok(QueryFilter::new()),
    }
}

fn parse_hand_set_str(s: &str) -> HandSet {
    match s.trim().to_ascii_lowercase().as_str() {
        "miss" => HandSet::Miss,
        "opp" | "opportunity" => HandSet::Opportunity,
        _ => HandSet::Action,
    }
}

// ============================================================================
// Core Lifecycle & Memory Management
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn pd_abi_version() -> u32 {
    PD_ABI_VERSION
}

/// Returns the last thread-local error message (borrowed; do NOT pass to `pd_free_string`), or `NULL`.
#[unsafe(no_mangle)]
pub extern "C" fn pd_last_error() -> *const c_char {
    catch_unwind(AssertUnwindSafe(|| {
        LAST_ERROR.with(|cell| {
            cell.borrow()
                .as_ref()
                .map_or(ptr::null(), |cs| cs.as_ptr())
        })
    }))
    .unwrap_or(ptr::null())
}

/// Free a UTF-8 JSON string returned by any `pd_*_json` function. Safe to call with `NULL`.
#[unsafe(no_mangle)]
pub extern "C" fn pd_free_string(ptr: *mut c_char) {
    ffi_guard_void("pd_free_string", || {
        if !ptr.is_null() {
            // SAFETY: Pointer was allocated by `CString::into_raw` inside this DLL.
            unsafe {
                let _ = CString::from_raw(ptr);
            }
        }
    });
}

/// Create a cooperative cancellation token for long-running C ABI calls. Free via [`pd_cancel_token_free`].
#[unsafe(no_mangle)]
pub extern "C" fn pd_cancel_token_new() -> *mut PdCancelToken {
    ffi_guard_ptr("pd_cancel_token_new", || {
        Box::into_raw(Box::new(PdCancelToken {
            flag: Arc::new(AtomicBool::new(false)),
        }))
    })
}

/// Signal cancellation on `tok`. Safe to call from any thread while a cancellable C ABI call runs.
#[unsafe(no_mangle)]
pub extern "C" fn pd_cancel_token_cancel(tok: *mut PdCancelToken) {
    ffi_guard_void("pd_cancel_token_cancel", || {
        if let Some(t) = unsafe { tok.as_ref() } {
            t.flag.store(true, Ordering::SeqCst);
        }
    });
}

/// Returns `1` if `tok` has been cancelled, `0` otherwise (or `-1` on panic).
#[unsafe(no_mangle)]
pub extern "C" fn pd_cancel_token_is_cancelled(tok: *const PdCancelToken) -> i32 {
    ffi_guard_i32("pd_cancel_token_is_cancelled", || {
        if unsafe { tok.as_ref() }.is_some_and(|t| t.flag.load(Ordering::Relaxed)) {
            1
        } else {
            0
        }
    })
}

/// Free a cancellation token allocated by [`pd_cancel_token_new`]. Safe to call with `NULL`.
#[unsafe(no_mangle)]
pub extern "C" fn pd_cancel_token_free(tok: *mut PdCancelToken) {
    ffi_guard_void("pd_cancel_token_free", || {
        if !tok.is_null() {
            // SAFETY: Allocated via `Box::into_raw` in `pd_cancel_token_new`.
            unsafe {
                let _ = Box::from_raw(tok);
            }
        }
    });
}

/// Open (or create when `read_only == 0`) a `.pddb` directory. Returns `NULL` on failure.
#[unsafe(no_mangle)]
pub extern "C" fn pd_open_db(path: *const c_char, read_only: i32) -> *mut PdDbHandle {
    ffi_guard_ptr("pd_open_db", || {
        clear_last_error();
        let Some(path_str) = cstr_to_str(path) else {
            set_last_error("pd_open_db: path is null or invalid UTF-8");
            return ptr::null_mut();
        };
        let res = if read_only != 0 {
            Database::open_read_only(path_str)
        } else {
            Database::open_or_create(path_str)
        };
        match res {
            Ok(db) => Box::into_raw(Box::new(PdDbHandle { db: RwLock::new(db) })),
            Err(e) => {
                set_last_error(format!("pd_open_db failed for '{path_str}': {e}"));
                ptr::null_mut()
            }
        }
    })
}

/// Close a `.pddb` handle and release all `mmap` and SQLite resources. Safe to call with `NULL`.
#[unsafe(no_mangle)]
pub extern "C" fn pd_close_db(db: *mut PdDbHandle) {
    ffi_guard_void("pd_close_db", || {
        if !db.is_null() {
            // SAFETY: Allocated via `Box::into_raw` in `pd_open_db`.
            unsafe {
                let _ = Box::from_raw(db);
            }
        }
    });
}

/// Return struct sizes in bytes (`HandRec`, `PlayerHandRec`, `EventV2Rec`, `PdPlayerHandBatchItem`)
/// so Python `ctypes` bindings self-verify exact ABI layout at load time.
#[unsafe(no_mangle)]
pub extern "C" fn pd_struct_sizes_json() -> *mut c_char {
    ffi_guard_json("pd_struct_sizes_json", || {
        ok_value(serde_json::json!({
            "abi_version": PD_ABI_VERSION,
            "hand_rec": std::mem::size_of::<HandRec>(),
            "player_hand_rec": std::mem::size_of::<PlayerHandRec>(),
            "event_v2_rec": std::mem::size_of::<EventV2Rec>(),
            "batch_item": std::mem::size_of::<PdPlayerHandBatchItem>(),
            "hand_batch_item": std::mem::size_of::<PdHandBatchItem>(),
            "hand_batch_item_v2": std::mem::size_of::<PdHandBatchItemV2>(),
        }))
    })
}

// ============================================================================
// Database Summary, Players, Import, Rollback, Compaction
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn pd_db_summary_json(db: *mut PdDbHandle) -> *mut c_char {
    ffi_guard_json("pd_db_summary_json", || {
        let db_guard = match read_db(db, "pd_db_summary_json") {
            Ok(g) => g,
            Err(e) => return err_json(e),
        };
        match db_guard.stats_summary() {
            Ok(summary) => ok_value(serde_json::json!({
                "ok": true,
                "summary": summary,
                "db_snapshot_sig": db_guard.db_snapshot_sig(),
                "read_only": db_guard.is_read_only(),
            })),
            Err(e) => err_json(format!("stats_summary failed: {e}")),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_list_players_json(
    db: *mut PdDbHandle,
    room_id: i32,
    query: *const c_char,
    limit: u32,
    offset: u32,
) -> *mut c_char {
    ffi_guard_json("pd_list_players_json", || {
        let db_guard = match read_db(db, "pd_list_players_json") {
            Ok(g) => g,
            Err(e) => return err_json(e),
        };
        let room_filter = if room_id >= 0 {
            Some(Room::from_u8(room_id as u8))
        } else {
            None
        };
        let q = cstr_to_str(query).filter(|s| !s.is_empty());
        let lim = if limit == 0 { 100 } else { limit as usize };
        match db_guard.list_players(room_filter, q, lim, offset as usize) {
            Ok(list) => {
                let players: Vec<Value> = list
                    .into_iter()
                    .map(|p| {
                        let hands = db_guard.player_hand_count(p.player_id);
                        serde_json::json!({
                            "player_id": p.player_id,
                            "room_id": p.room_id,
                            "room": Room::from_u8(p.room_id).as_str(),
                            "name": p.name,
                            "hands": hands,
                        })
                    })
                    .collect();
                ok_value(serde_json::json!({
                    "ok": true,
                    "count": players.len(),
                    "players": players,
                }))
            }
            Err(e) => err_json(format!("list_players failed: {e}")),
        }
    })
}

fn impl_import_path_json(
    db: *mut PdDbHandle,
    path: *const c_char,
    compute_allin_ev_flag: i32,
    threads: u32,
    cancel_tok: *const PdCancelToken,
    fn_name: &str,
) -> *mut c_char {
    let Some(path_str) = cstr_to_str(path) else {
        return err_json(format!("{fn_name}: path is null or invalid UTF-8"));
    };
    let n_threads = if threads == 0 { 4 } else { threads as usize };
    let cancel_flag = cancel_flag_from_ptr(cancel_tok);
    let mut db_guard = match write_db(db, fn_name) {
        Ok(g) => g,
        Err(e) => return err_json(e),
    };
    match ingest::import_path_into_db_with_cancel(
        &mut db_guard,
        Path::new(path_str),
        compute_allin_ev_flag != 0,
        n_threads,
        cancel_flag.as_deref(),
    ) {
        Ok(rep) => ok_value(serde_json::json!({
            "ok": true,
            "report": rep,
        })),
        Err(e) => err_json(e),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_import_path_json(
    db: *mut PdDbHandle,
    path: *const c_char,
    compute_allin_ev_flag: i32,
    threads: u32,
) -> *mut c_char {
    ffi_guard_json("pd_import_path_json", || {
        impl_import_path_json(
            db,
            path,
            compute_allin_ev_flag,
            threads,
            ptr::null(),
            "pd_import_path_json",
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_import_path_cancellable_json(
    db: *mut PdDbHandle,
    path: *const c_char,
    compute_allin_ev_flag: i32,
    threads: u32,
    cancel_tok: *const PdCancelToken,
) -> *mut c_char {
    ffi_guard_json("pd_import_path_cancellable_json", || {
        impl_import_path_json(
            db,
            path,
            compute_allin_ev_flag,
            threads,
            cancel_tok,
            "pd_import_path_cancellable_json",
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_rollback_upload(db: *mut PdDbHandle, upload_id: u32) -> i32 {
    ffi_guard_i32("pd_rollback_upload", || {
        clear_last_error();
        let mut db_guard = match write_db(db, "pd_rollback_upload") {
            Ok(g) => g,
            Err(e) => {
                set_last_error(e);
                return -1;
            }
        };
        match db_guard.rollback_upload(upload_id) {
            Ok(true) => 1,
            Ok(false) => 0,
            Err(e) => {
                set_last_error(format!("rollback_upload failed: {e}"));
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_compact_db_json(db: *mut PdDbHandle) -> *mut c_char {
    ffi_guard_json("pd_compact_db_json", || {
        let mut db_guard = match write_db(db, "pd_compact_db_json") {
            Ok(g) => g,
            Err(e) => return err_json(e),
        };
        match db_guard.compact_segments() {
            Ok(rep) => ok_value(serde_json::json!({
                "ok": true,
                "report": rep,
            })),
            Err(e) => err_json(format!("compact_segments failed: {e}")),
        }
    })
}

// ============================================================================
// Fast Zero-Copy Batch Player-Hand Iterator (`pd_iter_player_hands`)
// ============================================================================

/// Zero-copy batched iterator over live hands for `player_id` (or ALL live player-hands when `player_id == 0`).
///
/// Delivers slices of [`PdPlayerHandBatchItem`] up to `batch_size` (defaults to `1024` if `0`),
/// where `hand` and `events` point directly into the `mmap`'d segment buffers!
/// Returns the total number of items delivered (`>= 0`), or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn pd_iter_player_hands(
    db: *mut PdDbHandle,
    player_id: u64,
    batch_size: u32,
    cb: Option<PdPlayerHandBatchCb>,
    user_data: *mut c_void,
) -> i64 {
    ffi_guard_i64("pd_iter_player_hands", || {
        clear_last_error();
        let db_guard = match read_db(db, "pd_iter_player_hands") {
            Ok(g) => g,
            Err(e) => {
                set_last_error(e);
                return -1;
            }
        };
        let Some(callback) = cb else {
            set_last_error("pd_iter_player_hands: null callback");
            return -1;
        };

        let cap = if batch_size == 0 {
            1024usize
        } else {
            (batch_size as usize).clamp(1, 65_536)
        };
        let mut batch: Vec<PdPlayerHandBatchItem> = Vec::with_capacity(cap);
        let mut total: i64 = 0;
        let mut stopped = false;

        let flush = |batch: &mut Vec<PdPlayerHandBatchItem>, total: &mut i64, stopped: &mut bool| {
            if batch.is_empty() || *stopped {
                return;
            }
            let n = batch.len();
            let rc = callback(batch.as_ptr(), n, user_data);
            *total += n as i64;
            batch.clear();
            if rc != 0 {
                *stopped = true;
            }
        };

        if player_id != 0 {
            for seg in db_guard.segments() {
                let hdr = seg.header();
                if hdr.upload_id != 0 && db_guard.is_upload_tombstoned(hdr.upload_id) {
                    continue;
                }
                if seg.player_csr_entry(player_id).is_none() {
                    continue;
                }
                let seg_id = hdr.segment_id;
                let hands = seg.hands();
                let recs = match seg.read_player_hands_ephemeral(player_id) {
                    Ok(v) => v,
                    Err(e) => {
                        set_last_error(format!("read_player_hands_ephemeral failed: {e}"));
                        return -1;
                    }
                };
                let mut cur_blk: Option<(usize, u64, Vec<EventV2Rec>)> = None;
                for raw_rec in recs {
                    if db_guard.is_upload_tombstoned(raw_rec.upload_id) {
                        continue;
                    }
                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        continue;
                    };
                    if db_guard.is_upload_tombstoned(hand.upload_id) {
                        continue;
                    }
                    let mut rec = raw_rec;
                    db_guard.apply_card_overlay(&mut rec);
                    let b_idx = seg.event_block_for_hand_idx(raw_rec.hand_local_idx);
                    if cur_blk.as_ref().is_none_or(|(b, _, _)| *b != b_idx) {
                        // Flush pending batch BEFORE replacing `cur_blk` so event pointers stay valid!
                        flush(&mut batch, &mut total, &mut stopped);
                        if stopped {
                            break;
                        }
                        cur_blk = match seg.read_event_block_ephemeral(b_idx) {
                            Ok(opt) => opt.map(|(_, _, base_off, buf)| (b_idx, base_off, buf)),
                            Err(e) => {
                                set_last_error(format!("read_event_block_ephemeral failed: {e}"));
                                return -1;
                            }
                        };
                    }
                    let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                        &[]
                    } else if let Some((_, base_off, ref buf)) = cur_blk {
                        let s_off = hand.event_offset.saturating_sub(base_off) as usize;
                        let e_off = s_off.saturating_add(hand.event_count as usize);
                        buf.get(s_off..e_off).unwrap_or(&[])
                    } else {
                        &[]
                    };
                    batch.push(PdPlayerHandBatchItem {
                        hand: hand as *const HandRec,
                        events: if ev_slice.is_empty() {
                            ptr::null()
                        } else {
                            ev_slice.as_ptr()
                        },
                        event_count: ev_slice.len() as u32,
                        segment_id: seg_id,
                        player: rec,
                    });
                    if batch.len() >= cap {
                        flush(&mut batch, &mut total, &mut stopped);
                        if stopped {
                            break;
                        }
                    }
                }
                flush(&mut batch, &mut total, &mut stopped);
                if stopped {
                    break;
                }
            }
        } else {
            for seg in db_guard.segments() {
                let hdr = seg.header();
                if hdr.upload_id != 0 && db_guard.is_upload_tombstoned(hdr.upload_id) {
                    continue;
                }
                let seg_id = hdr.segment_id;
                let hands = seg.hands();
                if let Some((hp_offsets, hp_positions)) = seg.hand_players_index() {
                    let players_buf = match seg.read_all_player_hands_ephemeral() {
                        Ok(v) => v,
                        Err(e) => {
                            set_last_error(format!("read_all_player_hands_ephemeral failed: {e}"));
                            return -1;
                        }
                    };
                    let n_blocks = seg.event_block_count();
                    for blk_idx in 0..n_blocks {
                        let Some((h_start, h_end, base_ev_off, ev_buf)) =
                            (match seg.read_event_block_ephemeral(blk_idx) {
                                Ok(opt) => opt,
                                Err(e) => {
                                    set_last_error(format!("read_event_block_ephemeral failed: {e}"));
                                    return -1;
                                }
                            })
                        else {
                            continue;
                        };
                        for h_idx in h_start..h_end {
                            let Some(hand) = hands.get(h_idx) else {
                                continue;
                            };
                            if db_guard.is_upload_tombstoned(hand.upload_id) {
                                continue;
                            }
                            let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                                &[]
                            } else {
                                let rs = hand.event_offset.saturating_sub(base_ev_off) as usize;
                                let re = rs.saturating_add(hand.event_count as usize);
                                ev_buf.get(rs..re).unwrap_or(&[])
                            };
                            let (Some(&p_start_u64), Some(&p_end_u64)) = (
                                hp_offsets.get(h_idx),
                                hp_offsets.get(h_idx.saturating_add(1)),
                            ) else {
                                continue;
                            };
                            let p_start = p_start_u64 as usize;
                            let p_end = p_end_u64 as usize;
                            for &pos in hp_positions.get(p_start..p_end).unwrap_or(&[]) {
                                let Some(&raw_rec) = players_buf.get(pos as usize) else {
                                    continue;
                                };
                                if db_guard.is_upload_tombstoned(raw_rec.upload_id) {
                                    continue;
                                }
                                let mut rec = raw_rec;
                                db_guard.apply_card_overlay(&mut rec);
                                batch.push(PdPlayerHandBatchItem {
                                    hand: hand as *const HandRec,
                                    events: if ev_slice.is_empty() {
                                        ptr::null()
                                    } else {
                                        ev_slice.as_ptr()
                                    },
                                    event_count: ev_slice.len() as u32,
                                    segment_id: seg_id,
                                    player: rec,
                                });
                                if batch.len() >= cap {
                                    flush(&mut batch, &mut total, &mut stopped);
                                    if stopped {
                                        break;
                                    }
                                }
                            }
                            if stopped {
                                break;
                            }
                        }
                        // Always flush before `ev_buf` drops!
                        flush(&mut batch, &mut total, &mut stopped);
                        if stopped {
                            break;
                        }
                    }
                } else {
                    // Legacy segment without hand_players.idx: ephemeral sequential fallback
                    let mut err_msg: Option<String> = None;
                    let mut cur_blk: Option<(usize, u64, Vec<EventV2Rec>)> = None;
                    if let Err(e) = seg.for_each_player_block_serial(|blk| {
                        if stopped || err_msg.is_some() {
                            return;
                        }
                        for &raw_rec in blk {
                            if db_guard.is_upload_tombstoned(raw_rec.upload_id) {
                                continue;
                            }
                            let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                continue;
                            };
                            if db_guard.is_upload_tombstoned(hand.upload_id) {
                                continue;
                            }
                            let mut rec = raw_rec;
                            db_guard.apply_card_overlay(&mut rec);
                            let b_idx = seg.event_block_for_hand_idx(raw_rec.hand_local_idx);
                            if cur_blk.as_ref().is_none_or(|(b, _, _)| *b != b_idx) {
                                flush(&mut batch, &mut total, &mut stopped);
                                if stopped {
                                    return;
                                }
                                match seg.read_event_block_ephemeral(b_idx) {
                                    Ok(opt) => {
                                        cur_blk =
                                            opt.map(|(_, _, base_off, buf)| (b_idx, base_off, buf));
                                    }
                                    Err(e) => {
                                        err_msg =
                                            Some(format!("read_event_block_ephemeral failed: {e}"));
                                        return;
                                    }
                                }
                            }
                            let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                                &[]
                            } else if let Some((_, base_off, ref buf)) = cur_blk {
                                let s_off = hand.event_offset.saturating_sub(base_off) as usize;
                                let e_off = s_off.saturating_add(hand.event_count as usize);
                                buf.get(s_off..e_off).unwrap_or(&[])
                            } else {
                                &[]
                            };
                            batch.push(PdPlayerHandBatchItem {
                                hand: hand as *const HandRec,
                                events: if ev_slice.is_empty() {
                                    ptr::null()
                                } else {
                                    ev_slice.as_ptr()
                                },
                                event_count: ev_slice.len() as u32,
                                segment_id: seg_id,
                                player: rec,
                            });
                            if batch.len() >= cap {
                                flush(&mut batch, &mut total, &mut stopped);
                                if stopped {
                                    return;
                                }
                            }
                        }
                    }) {
                        if err_msg.is_none() {
                            err_msg = Some(format!("for_each_player_block_serial failed: {e}"));
                        }
                    }
                    flush(&mut batch, &mut total, &mut stopped);
                    if let Some(m) = err_msg {
                        set_last_error(m);
                        return -1;
                    }
                }
                if stopped {
                    break;
                }
            }
        }

        flush(&mut batch, &mut total, &mut stopped);
        total
    })
}

// ============================================================================
// Fast Ephemeral Whole-Hand Iterator (`pd_iter_hands`)
// ============================================================================

/// Zero-copy bounded-RAM batched iterator over whole live hands (each hand delivered ONCE with
/// all seated `players[0..player_count]` ordered by `seat_idx` and `events[0..event_count]`).
///
/// - `game_type_filter`: `-1` = all game types, `0` = NLH, `1` = PLO4, `2` = PLO5, `3` = PLO6, `4` = ShortDeck.
/// - `min_players`: `0` = all hands, `3` = strictly 3-max+ (excludes HU).
/// - `batch_size`: defaults to `256` if `0`.
/// Returns total hands delivered (`>= 0`), or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn pd_iter_hands(
    db: *mut PdDbHandle,
    game_type_filter: i32,
    min_players: u32,
    batch_size: u32,
    cb: Option<PdHandBatchCb>,
    user_data: *mut c_void,
) -> i64 {
    ffi_guard_i64("pd_iter_hands", || {
        clear_last_error();
        let db_guard = match read_db(db, "pd_iter_hands") {
            Ok(g) => g,
            Err(e) => {
                set_last_error(e);
                return -1;
            }
        };
        let Some(callback) = cb else {
            set_last_error("pd_iter_hands: null callback");
            return -1;
        };

        let cap = if batch_size == 0 {
            256usize
        } else {
            (batch_size as usize).clamp(1, 16_384)
        };
        let mut batch: Vec<PdHandBatchItem> = Vec::with_capacity(cap);
        let mut block_players: Vec<PlayerHandRec> = Vec::with_capacity(256 * 9);
        let mut pending_meta: Vec<(usize, usize, usize, usize, usize)> = Vec::with_capacity(256);
        let mut total: i64 = 0;
        let mut stopped = false;

        let flush = |batch: &mut Vec<PdHandBatchItem>, total: &mut i64, stopped: &mut bool| {
            if batch.is_empty() || *stopped {
                return;
            }
            let n = batch.len();
            let rc = callback(batch.as_ptr(), n, user_data);
            *total += n as i64;
            batch.clear();
            if rc != 0 {
                *stopped = true;
            }
        };

        for seg in db_guard.segments() {
            let hdr = seg.header();
            if hdr.upload_id != 0 && db_guard.is_upload_tombstoned(hdr.upload_id) {
                continue;
            }
            if game_type_filter >= 0 && game_type_filter < 32 {
                if (hdr.game_mask & (1u32 << (game_type_filter as u32))) == 0 {
                    continue;
                }
            }
            let seg_id = hdr.segment_id;
            let hands = seg.hands();
            let players_buf = match seg.read_all_player_hands_ephemeral() {
                Ok(v) => v,
                Err(e) => {
                    set_last_error(format!("read_all_player_hands_ephemeral failed: {e}"));
                    return -1;
                }
            };

            // Build or borrow hand -> player_hand positions index
            let existing_hp = seg.hand_players_index();
            let fallback_hp: Option<(Vec<u64>, Vec<u32>)> = if existing_hp.is_none() {
                let n_h = hands.len();
                let mut counts = vec![0u32; n_h];
                for r in &players_buf {
                    let idx = r.hand_local_idx as usize;
                    if idx < n_h {
                        counts[idx] += 1;
                    }
                }
                let mut offsets = Vec::with_capacity(n_h + 1);
                let mut acc = 0u64;
                for &c in &counts {
                    offsets.push(acc);
                    acc += c as u64;
                }
                offsets.push(acc);
                let mut cursors: Vec<usize> = offsets[..n_h].iter().map(|&o| o as usize).collect();
                let mut positions = vec![0u32; acc as usize];
                for (pos, r) in players_buf.iter().enumerate() {
                    let idx = r.hand_local_idx as usize;
                    if idx < n_h {
                        positions[cursors[idx]] = pos as u32;
                        cursors[idx] += 1;
                    }
                }
                for h_idx in 0..n_h {
                    let s = offsets[h_idx] as usize;
                    let e = offsets[h_idx + 1] as usize;
                    if e - s > 1 {
                        positions[s..e].sort_unstable_by_key(|&p| players_buf[p as usize].seat_idx);
                    }
                }
                Some((offsets, positions))
            } else {
                None
            };
            let (hp_offsets, hp_positions): (&[u64], &[u32]) =
                if let Some((o, p)) = existing_hp {
                    (o, p)
                } else if let Some((ref o, ref p)) = fallback_hp {
                    (o.as_slice(), p.as_slice())
                } else {
                    (&[], &[])
                };

            let n_blocks = seg.event_block_count();
            for blk_idx in 0..n_blocks {
                // Fast pre-check: skip decompressing the Zstd event block if zero hands pass filters!
                let (h_start_est, h_end_est) =
                    seg.event_block_hand_range(blk_idx).unwrap_or((0, 0));
                let h_end_est = h_end_est.min(hands.len());
                let mut any_match = false;
                for h_idx in h_start_est..h_end_est {
                    let Some(h) = hands.get(h_idx) else {
                        break;
                    };
                    if db_guard.is_upload_tombstoned(h.upload_id) {
                        continue;
                    }
                    if game_type_filter >= 0 && (h.game_type as i32) != game_type_filter {
                        continue;
                    }
                    if min_players > 0 && (h.n_players as u32) < min_players {
                        continue;
                    }
                    any_match = true;
                    break;
                }
                if !any_match {
                    continue;
                }

                let Some((h_start, h_end, base_ev_off, ev_buf)) =
                    (match seg.read_event_block_ephemeral(blk_idx) {
                        Ok(opt) => opt,
                        Err(e) => {
                            set_last_error(format!("read_event_block_ephemeral failed: {e}"));
                            return -1;
                        }
                    })
                else {
                    continue;
                };

                block_players.clear();
                pending_meta.clear();
                for h_idx in h_start..h_end {
                    let Some(h) = hands.get(h_idx) else {
                        continue;
                    };
                    if db_guard.is_upload_tombstoned(h.upload_id) {
                        continue;
                    }
                    if game_type_filter >= 0 && (h.game_type as i32) != game_type_filter {
                        continue;
                    }
                    if min_players > 0 && (h.n_players as u32) < min_players {
                        continue;
                    }
                    let bp_start = block_players.len();
                    let (Some(&p_start_u64), Some(&p_end_u64)) = (
                        hp_offsets.get(h_idx),
                        hp_offsets.get(h_idx.saturating_add(1)),
                    ) else {
                        continue;
                    };
                    let p_start = p_start_u64 as usize;
                    let p_end = p_end_u64 as usize;
                    for &pos in hp_positions.get(p_start..p_end).unwrap_or(&[]) {
                        let Some(&raw_rec) = players_buf.get(pos as usize) else {
                            continue;
                        };
                        if db_guard.is_upload_tombstoned(raw_rec.upload_id) {
                            continue;
                        }
                        let mut rec = raw_rec;
                        db_guard.apply_card_overlay(&mut rec);
                        block_players.push(rec);
                    }
                    let bp_len = block_players.len() - bp_start;
                    let (ev_s, ev_len) = if h.event_count == 0 {
                        (0usize, 0usize)
                    } else {
                        let rs = h.event_offset.saturating_sub(base_ev_off) as usize;
                        let re = rs.saturating_add(h.event_count as usize).min(ev_buf.len());
                        (rs, re.saturating_sub(rs))
                    };
                    pending_meta.push((h_idx, bp_start, bp_len, ev_s, ev_len));
                }

                // Now `block_players` will NOT reallocate; build `PdHandBatchItem` pointers safely!
                let bp_ptr = block_players.as_ptr();
                let ev_ptr = ev_buf.as_ptr();
                for &(h_idx, bp_start, bp_len, ev_s, ev_len) in &pending_meta {
                    let Some(hand) = hands.get(h_idx) else {
                        continue;
                    };
                    batch.push(PdHandBatchItem {
                        hand: hand as *const HandRec,
                        players: if bp_len == 0 {
                            ptr::null()
                        } else {
                            unsafe { bp_ptr.add(bp_start) }
                        },
                        events: if ev_len == 0 {
                            ptr::null()
                        } else {
                            unsafe { ev_ptr.add(ev_s) }
                        },
                        player_count: bp_len as u32,
                        event_count: ev_len as u32,
                        segment_id: seg_id,
                        _pad: 0,
                    });
                    if batch.len() >= cap {
                        flush(&mut batch, &mut total, &mut stopped);
                        if stopped {
                            break;
                        }
                    }
                }
                // Always flush before `ev_buf` and `block_players` are cleared/dropped!
                flush(&mut batch, &mut total, &mut stopped);
                if stopped {
                    break;
                }
            }
            if stopped {
                break;
            }
        }

        flush(&mut batch, &mut total, &mut stopped);
        total
    })
}

struct PendingV2Meta {
    hand_local_idx: usize,
    bp_start: usize,
    bp_len: usize,
    ev_s: usize,
    ev_len: usize,
    room_hand_id_num: u64,
    tournament_hash: u64,
}

/// Filtered whole-hand iterator (`pd_iter_hands_filtered`) delivering [`PdHandBatchItemV2`].
///
/// - When `player_id != 0`: uses O(1) Bloom + O(log P) CSR `player_csr.idx` + ephemeral block
///   decompression and `hand_players_ephemeral_cached` so scanning 1 player's hands on a
///   500M-hand database touches only segments & blocks containing that player.
/// - When `player_id == 0`: scans all live hands block-by-block identical to [`pd_iter_hands`].
#[unsafe(no_mangle)]
pub extern "C" fn pd_iter_hands_filtered(
    db: *mut PdDbHandle,
    player_id: u64,
    game_type_filter: i32,
    min_players: u32,
    batch_size: u32,
    cb: Option<PdHandBatchV2Cb>,
    user_data: *mut c_void,
) -> i64 {
    iter_hands_filtered_impl(
        "pd_iter_hands_filtered",
        db,
        player_id,
        game_type_filter,
        min_players,
        batch_size,
        0,
        1,
        cb,
        user_data,
    )
}

/// Sharded variant of [`pd_iter_hands_filtered`]: visits only live segments whose ordinal position
/// satisfies `seg_pos % shard_count == shard_index` (`0 <= shard_index < shard_count`, `shard_count >= 1`).
/// `N` worker processes running shards `0..N` together scan every matching hand exactly once.
#[unsafe(no_mangle)]
pub extern "C" fn pd_iter_hands_sharded(
    db: *mut PdDbHandle,
    player_id: u64,
    game_type_filter: i32,
    min_players: u32,
    batch_size: u32,
    shard_index: u32,
    shard_count: u32,
    cb: Option<PdHandBatchV2Cb>,
    user_data: *mut c_void,
) -> i64 {
    iter_hands_filtered_impl(
        "pd_iter_hands_sharded",
        db,
        player_id,
        game_type_filter,
        min_players,
        batch_size,
        shard_index,
        shard_count,
        cb,
        user_data,
    )
}

#[allow(clippy::too_many_arguments)]
fn iter_hands_filtered_impl(
    fn_name: &'static str,
    db: *mut PdDbHandle,
    player_id: u64,
    game_type_filter: i32,
    min_players: u32,
    batch_size: u32,
    shard_index: u32,
    shard_count: u32,
    cb: Option<PdHandBatchV2Cb>,
    user_data: *mut c_void,
) -> i64 {
    ffi_guard_i64(fn_name, || {
        clear_last_error();
        if shard_count == 0 {
            set_last_error(format!("{fn_name}: shard_count must be >= 1"));
            return -1;
        }
        if shard_index >= shard_count {
            set_last_error(format!(
                "{fn_name}: shard_index ({shard_index}) must be < shard_count ({shard_count})"
            ));
            return -1;
        }
        let sc = shard_count as usize;
        let si = shard_index as usize;
        let db_guard = match read_db(db, fn_name) {
            Ok(g) => g,
            Err(e) => {
                set_last_error(e);
                return -1;
            }
        };
        let Some(callback) = cb else {
            set_last_error(format!("{fn_name}: null callback"));
            return -1;
        };

        let cap = if batch_size == 0 {
            256usize
        } else {
            (batch_size as usize).clamp(1, 16_384)
        };
        let mut batch: Vec<PdHandBatchItemV2> = Vec::with_capacity(cap);
        let mut block_players: Vec<PlayerHandRec> = Vec::with_capacity(256 * 9);
        let mut pending_meta: Vec<PendingV2Meta> = Vec::with_capacity(256);
        let mut total: i64 = 0;
        let mut stopped = false;

        let flush = |batch: &mut Vec<PdHandBatchItemV2>, total: &mut i64, stopped: &mut bool| {
            if batch.is_empty() || *stopped {
                return;
            }
            let n = batch.len();
            let rc = callback(batch.as_ptr(), n, user_data);
            *total += n as i64;
            batch.clear();
            if rc != 0 {
                *stopped = true;
            }
        };

        let emit_pending = |hands: &[HandRec],
                            seg_id: u32,
                            pending_meta: &[PendingV2Meta],
                            block_players: &[PlayerHandRec],
                            ev_buf: &[EventV2Rec],
                            batch: &mut Vec<PdHandBatchItemV2>,
                            total: &mut i64,
                            stopped: &mut bool| {
            let bp_ptr = block_players.as_ptr();
            let ev_ptr = ev_buf.as_ptr();
            for m in pending_meta {
                let Some(hand) = hands.get(m.hand_local_idx) else {
                    continue;
                };
                batch.push(PdHandBatchItemV2 {
                    hand: hand as *const HandRec,
                    players: if m.bp_len == 0 {
                        ptr::null()
                    } else {
                        unsafe { bp_ptr.add(m.bp_start) }
                    },
                    events: if m.ev_len == 0 {
                        ptr::null()
                    } else {
                        unsafe { ev_ptr.add(m.ev_s) }
                    },
                    room_hand_id_num: m.room_hand_id_num,
                    tournament_hash: m.tournament_hash,
                    player_count: m.bp_len as u32,
                    event_count: m.ev_len as u32,
                    segment_id: seg_id,
                    _pad: 0,
                });
                if batch.len() >= cap {
                    flush(batch, total, stopped);
                    if *stopped {
                        break;
                    }
                }
            }
            // Flush before caller clears or drops `block_players` / `ev_buf`.
            flush(batch, total, stopped);
        };

        for (seg_pos, seg) in db_guard.segments().iter().enumerate() {
            if sc > 1 && (seg_pos % sc) != si {
                continue;
            }
            let hdr = seg.header();
            if hdr.upload_id != 0 && db_guard.is_upload_tombstoned(hdr.upload_id) {
                continue;
            }
            if game_type_filter >= 0 && game_type_filter < 32 {
                if (hdr.game_mask & (1u32 << (game_type_filter as u32))) == 0 {
                    continue;
                }
            }
            let seg_id = hdr.segment_id;
            let hands = seg.hands();

            if player_id != 0 {
                if seg.player_csr_entry(player_id).is_none() {
                    continue;
                }
                let mut recs = match seg.read_player_hands_ephemeral(player_id) {
                    Ok(v) => v,
                    Err(e) => {
                        set_last_error(format!("read_player_hands_ephemeral failed: {e}"));
                        return -1;
                    }
                };
                recs.sort_unstable_by_key(|r| r.hand_local_idx);
                let mut matched_h_idxs: Vec<u32> = Vec::with_capacity(recs.len());
                let mut last_h: Option<u32> = None;
                for raw_rec in recs {
                    if db_guard.is_upload_tombstoned(raw_rec.upload_id) {
                        continue;
                    }
                    let h_u32 = raw_rec.hand_local_idx;
                    if last_h == Some(h_u32) {
                        continue;
                    }
                    let Some(h) = hands.get(h_u32 as usize) else {
                        continue;
                    };
                    if db_guard.is_upload_tombstoned(h.upload_id) {
                        continue;
                    }
                    if game_type_filter >= 0 && (h.game_type as i32) != game_type_filter {
                        continue;
                    }
                    if min_players > 0 && (h.n_players as u32) < min_players {
                        continue;
                    }
                    last_h = Some(h_u32);
                    matched_h_idxs.push(h_u32);
                }
                if matched_h_idxs.is_empty() {
                    continue;
                }

                let mut hp_blk_cache: std::collections::HashMap<(u32, usize), Vec<PlayerHandRec>> =
                    std::collections::HashMap::new();
                let mut idx_pos = 0usize;
                while idx_pos < matched_h_idxs.len() {
                    let blk_idx = seg.event_block_for_hand_idx(matched_h_idxs[idx_pos]);
                    let grp_start = idx_pos;
                    idx_pos += 1;
                    while idx_pos < matched_h_idxs.len()
                        && seg.event_block_for_hand_idx(matched_h_idxs[idx_pos]) == blk_idx
                    {
                        idx_pos += 1;
                    }

                    let ev_blk_opt = match seg.read_event_block_ephemeral(blk_idx) {
                        Ok(opt) => opt,
                        Err(e) => {
                            set_last_error(format!("read_event_block_ephemeral failed: {e}"));
                            return -1;
                        }
                    };
                    let (base_ev_off, ev_buf) = match ev_blk_opt {
                        Some((_, _, base_off, buf)) => (base_off, buf),
                        None => (0u64, Vec::new()),
                    };

                    block_players.clear();
                    pending_meta.clear();
                    for &h_u32 in &matched_h_idxs[grp_start..idx_pos] {
                        let h_idx = h_u32 as usize;
                        let Some(hand) = hands.get(h_idx) else {
                            continue;
                        };
                        let bp_start = block_players.len();
                        for mut rec in seg.hand_players_ephemeral_cached(h_u32, &mut hp_blk_cache)
                        {
                            if db_guard.is_upload_tombstoned(rec.upload_id) {
                                continue;
                            }
                            db_guard.apply_card_overlay(&mut rec);
                            block_players.push(rec);
                        }
                        let bp_len = block_players.len() - bp_start;
                        let (ev_s, ev_len) = if hand.event_count == 0 {
                            (0usize, 0usize)
                        } else {
                            let rs = hand.event_offset.saturating_sub(base_ev_off) as usize;
                            let re = rs.saturating_add(hand.event_count as usize).min(ev_buf.len());
                            (rs, re.saturating_sub(rs))
                        };
                        pending_meta.push(PendingV2Meta {
                            hand_local_idx: h_idx,
                            bp_start,
                            bp_len,
                            ev_s,
                            ev_len,
                            room_hand_id_num: seg.room_hand_id_u64(h_u32),
                            tournament_hash: seg.tournament_hash(h_u32),
                        });
                    }
                    emit_pending(
                        hands,
                        seg_id,
                        &pending_meta,
                        &block_players,
                        &ev_buf,
                        &mut batch,
                        &mut total,
                        &mut stopped,
                    );
                    if stopped {
                        break;
                    }
                }
            } else {
                let players_buf = match seg.read_all_player_hands_ephemeral() {
                    Ok(v) => v,
                    Err(e) => {
                        set_last_error(format!("read_all_player_hands_ephemeral failed: {e}"));
                        return -1;
                    }
                };
                let existing_hp = seg.hand_players_index();
                let fallback_hp: Option<(Vec<u64>, Vec<u32>)> = if existing_hp.is_none() {
                    let n_h = hands.len();
                    let mut counts = vec![0u32; n_h];
                    for r in &players_buf {
                        let idx = r.hand_local_idx as usize;
                        if idx < n_h {
                            counts[idx] += 1;
                        }
                    }
                    let mut offsets = Vec::with_capacity(n_h + 1);
                    let mut acc = 0u64;
                    for &c in &counts {
                        offsets.push(acc);
                        acc += c as u64;
                    }
                    offsets.push(acc);
                    let mut cursors: Vec<usize> =
                        offsets[..n_h].iter().map(|&o| o as usize).collect();
                    let mut positions = vec![0u32; acc as usize];
                    for (pos, r) in players_buf.iter().enumerate() {
                        let idx = r.hand_local_idx as usize;
                        if idx < n_h {
                            positions[cursors[idx]] = pos as u32;
                            cursors[idx] += 1;
                        }
                    }
                    for h_idx in 0..n_h {
                        let s = offsets[h_idx] as usize;
                        let e = offsets[h_idx + 1] as usize;
                        if e - s > 1 {
                            positions[s..e]
                                .sort_unstable_by_key(|&p| players_buf[p as usize].seat_idx);
                        }
                    }
                    Some((offsets, positions))
                } else {
                    None
                };
                let (hp_offsets, hp_positions): (&[u64], &[u32]) =
                    if let Some((o, p)) = existing_hp {
                        (o, p)
                    } else if let Some((ref o, ref p)) = fallback_hp {
                        (o.as_slice(), p.as_slice())
                    } else {
                        (&[], &[])
                    };

                let n_blocks = seg.event_block_count();
                for blk_idx in 0..n_blocks {
                    let (h_start_est, h_end_est) =
                        seg.event_block_hand_range(blk_idx).unwrap_or((0, 0));
                    let h_end_est = h_end_est.min(hands.len());
                    let mut any_match = false;
                    for h_idx in h_start_est..h_end_est {
                        let Some(h) = hands.get(h_idx) else {
                            break;
                        };
                        if db_guard.is_upload_tombstoned(h.upload_id) {
                            continue;
                        }
                        if game_type_filter >= 0 && (h.game_type as i32) != game_type_filter {
                            continue;
                        }
                        if min_players > 0 && (h.n_players as u32) < min_players {
                            continue;
                        }
                        any_match = true;
                        break;
                    }
                    if !any_match {
                        continue;
                    }

                    let Some((h_start, h_end, base_ev_off, ev_buf)) =
                        (match seg.read_event_block_ephemeral(blk_idx) {
                            Ok(opt) => opt,
                            Err(e) => {
                                set_last_error(format!("read_event_block_ephemeral failed: {e}"));
                                return -1;
                            }
                        })
                    else {
                        continue;
                    };

                    block_players.clear();
                    pending_meta.clear();
                    for h_idx in h_start..h_end {
                        let Some(h) = hands.get(h_idx) else {
                            continue;
                        };
                        if db_guard.is_upload_tombstoned(h.upload_id) {
                            continue;
                        }
                        if game_type_filter >= 0 && (h.game_type as i32) != game_type_filter {
                            continue;
                        }
                        if min_players > 0 && (h.n_players as u32) < min_players {
                            continue;
                        }
                        let bp_start = block_players.len();
                        let (Some(&p_start_u64), Some(&p_end_u64)) = (
                            hp_offsets.get(h_idx),
                            hp_offsets.get(h_idx.saturating_add(1)),
                        ) else {
                            continue;
                        };
                        let p_start = p_start_u64 as usize;
                        let p_end = p_end_u64 as usize;
                        for &pos in hp_positions.get(p_start..p_end).unwrap_or(&[]) {
                            let Some(&raw_rec) = players_buf.get(pos as usize) else {
                                continue;
                            };
                            if db_guard.is_upload_tombstoned(raw_rec.upload_id) {
                                continue;
                            }
                            let mut rec = raw_rec;
                            db_guard.apply_card_overlay(&mut rec);
                            block_players.push(rec);
                        }
                        let bp_len = block_players.len() - bp_start;
                        let (ev_s, ev_len) = if h.event_count == 0 {
                            (0usize, 0usize)
                        } else {
                            let rs = h.event_offset.saturating_sub(base_ev_off) as usize;
                            let re = rs.saturating_add(h.event_count as usize).min(ev_buf.len());
                            (rs, re.saturating_sub(rs))
                        };
                        pending_meta.push(PendingV2Meta {
                            hand_local_idx: h_idx,
                            bp_start,
                            bp_len,
                            ev_s,
                            ev_len,
                            room_hand_id_num: seg.room_hand_id_u64(h_idx as u32),
                            tournament_hash: seg.tournament_hash(h_idx as u32),
                        });
                    }
                    emit_pending(
                        hands,
                        seg_id,
                        &pending_meta,
                        &block_players,
                        &ev_buf,
                        &mut batch,
                        &mut total,
                        &mut stopped,
                    );
                    if stopped {
                        break;
                    }
                }
            }
            if stopped {
                break;
            }
        }

        flush(&mut batch, &mut total, &mut stopped);
        total
    })
}
// ============================================================================

fn resolve_config_path_opt(req: Option<&Value>) -> PathBuf {
    if let Some(s) = req
        .and_then(|v| v.get("config_path"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let p = PathBuf::from(s);
        let looks_like_file = p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("sqlite") || e.eq_ignore_ascii_case("db"));
        if p.is_dir() || (!p.exists() && !looks_like_file) {
            return p.join("config.sqlite");
        }
        return p;
    }
    for var in ["HAND2NOTE5_CONFIG_DIR", "POKERDESK_CONFIG_DIR"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                if p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("sqlite") || e.eq_ignore_ascii_case("db"))
                {
                    return p;
                }
                return p.join("config.sqlite");
            }
        }
    }
    default_global_config_path()
}

fn merge_config_and_popup_into_registry_with_extras(
    reg: &mut StatRegistry,
    cfg: &GlobalConfigStore,
    req: Option<&Value>,
) -> Result<(Option<CompiledPopupBundle>, std::collections::HashSet<String>), String> {
    let popup_rec = req.and_then(|r| {
        if let Some(pid) = r.get("popup_id").and_then(|v| v.as_i64()) {
            cfg.get_popup(pid).ok().flatten()
        } else if let Some(pname) = r
            .get("popup_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            cfg.get_popup_by_name(pname).ok().flatten()
        } else {
            None
        }
    });
    let mut compiled_bundle = None;
    if let Some(rec) = popup_rec {
        let mut imported: ImportedPopup = serde_json::from_str(&rec.layout_json).map_err(|e| {
            format!(
                "failed to parse popup '{}' (id={}) layout_json: {e}",
                strip_nul(&rec.name),
                rec.popup_id
            )
        })?;
        sanitize_imported_popup(&mut imported);
        let bundle = compile_h2n_popup(&imported);
        reg.merge_from(&bundle.registry);
        compiled_bundle = Some(bundle);
    }
    let mut extra_ids = std::collections::HashSet::new();
    if let Some(ref bundle) = compiled_bundle {
        for bid in bundle.registry.all_ids() {
            extra_ids.insert(bid.to_ascii_lowercase());
        }
    }
    if let Ok(customs) = cfg.list_custom_stats(None) {
        for rec in &customs {
            extra_ids.insert(rec.stat_id.to_ascii_lowercase());
        }
        let triples: Vec<(&str, &str, &str)> = customs
            .iter()
            .map(|r| (r.stat_id.as_str(), r.category.as_str(), r.spec_json.as_str()))
            .collect();
        compile_custom_stats_two_pass_with_groups(reg, &triples);
    }
    Ok((compiled_bundle, extra_ids))
}

fn merge_config_and_popup_into_registry(
    reg: &mut StatRegistry,
    cfg: &GlobalConfigStore,
    req: Option<&Value>,
) -> Result<Option<CompiledPopupBundle>, String> {
    let (bundle, _) = merge_config_and_popup_into_registry_with_extras(reg, cfg, req)?;
    Ok(bundle)
}

fn build_registry_with_store(
    mut reg: StatRegistry,
    cfg: &GlobalConfigStore,
    req: Option<&Value>,
) -> Result<StatRegistry, String> {
    merge_config_and_popup_into_registry(&mut reg, cfg, req)?;
    Ok(reg)
}

fn merge_custom_stats_from_config_with_extras(
    reg: &mut StatRegistry,
    req: &Value,
) -> Result<(Option<CompiledPopupBundle>, std::collections::HashSet<String>), String> {
    let cfg_path = resolve_config_path_opt(Some(req));
    let Some(cfg) = GlobalConfigStore::open_readonly_if_exists(&cfg_path)
        .map_err(|e| format!("open config failed: {e}"))?
    else {
        return Ok((None, std::collections::HashSet::new()));
    };
    merge_config_and_popup_into_registry_with_extras(reg, &cfg, Some(req))
}

fn merge_custom_stats_from_config(
    reg: &mut StatRegistry,
    req: &Value,
) -> Result<Option<CompiledPopupBundle>, String> {
    let (bundle, _) = merge_custom_stats_from_config_with_extras(reg, req)?;
    Ok(bundle)
}

fn impl_eval_stats_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
    cancel_tok: *const PdCancelToken,
    fn_name: &str,
) -> *mut c_char {
    let db_guard = match read_db(db, fn_name) {
        Ok(g) => g,
        Err(e) => return err_json(e),
    };
    let req: Value = match cstr_to_opt_str(req_json, "req_json") {
        Ok(Some(s)) if !s.trim().is_empty() => match serde_json::from_str(s) {
            Ok(v) => v,
            Err(e) => return err_json(format!("invalid eval_stats JSON: {e}")),
        },
        Ok(_) => serde_json::json!({}),
        Err(e) => return err_json(e),
    };

    let subject = match resolve_subject_from_val(&db_guard, &req) {
        Ok(s) => s,
        Err(e) => return err_json(e),
    };
    let query = match parse_optional_query(&req) {
        Ok(q) => q,
        Err(e) => return err_json(e),
    };
    let req_stat_ids: Vec<String> = req
        .get("stat_ids")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let pack_val = req.get("pack").filter(|v| !v.is_null());
    let pack = if let Some(pv) = pack_val {
        let Some(s) = pv.as_str() else {
            return err_json("invalid 'pack' (expected string)");
        };
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_ascii_lowercase())
    } else {
        None
    };

    let (mut reg, owned_ids): (pd_stats::StatRegistry, Vec<String>) = match pack.as_deref() {
        Some("core") | Some("builtin") => {
            let r = core_builtin_pack();
            let ids = if req_stat_ids.is_empty() {
                CORE_BUILTIN_STAT_IDS.iter().map(|s| (*s).to_string()).collect()
            } else {
                req_stat_ids
            };
            (r, ids)
        }
        Some("hud102") | Some("portrait") | Some("portrait-cubes") => {
            let p = portrait_cubes_pack();
            let ids = if req_stat_ids.is_empty() {
                p.stat_keys
            } else {
                req_stat_ids
            };
            (p.registry, ids)
        }
        None => {
            let r = default_registry();
            let ids = if req_stat_ids.is_empty() {
                vec![
                    "HANDS".into(),
                    "VPIP".into(),
                    "PFR".into(),
                    "RFI".into(),
                    "WTSD".into(),
                    "WSD".into(),
                    "WWSF".into(),
                    "BB_PER_100".into(),
                    "EV_BB_PER_100".into(),
                ]
            } else {
                req_stat_ids
            };
            (r, ids)
        }
        Some(other) => {
            return err_json(format!(
                "unknown stat pack '{other}' (supported: 'core', 'builtin', 'hud102', 'portrait', 'portrait-cubes')"
            ));
        }
    };
    if let Err(e) = merge_custom_stats_from_config(&mut reg, &req) {
        return err_json(e);
    }

    let resolved_pairs: Vec<(String, String)> = owned_ids
        .iter()
        .map(|req_id| {
            let canonical =
                resolve_stat_id_in_registry(&reg, req_id).unwrap_or_else(|| req_id.clone());
            (req_id.clone(), canonical)
        })
        .collect();
    let id_refs: Vec<&str> = resolved_pairs
        .iter()
        .map(|(_, canonical)| canonical.as_str())
        .collect();
    let cancel_flag = cancel_flag_from_ptr(cancel_tok);
    let is_cancelled = || {
        cancel_flag
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
    };
    match StatEngine::compute_cancellable(&db_guard, &reg, &subject, &query, &id_refs, &is_cancelled)
    {
        Ok(mut stats) => {
            for (req_id, canonical) in &resolved_pairs {
                if req_id != canonical && !stats.contains_key(req_id) {
                    if let Some(res) = stats.get(canonical).cloned() {
                        stats.insert(req_id.clone(), res);
                    }
                }
            }
            ok_value(serde_json::json!({
                "ok": true,
                "stats": stats,
            }))
        }
        Err(e) => err_json(format!("StatEngine::compute failed: {e}")),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_eval_stats_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
) -> *mut c_char {
    ffi_guard_json("pd_eval_stats_json", || {
        impl_eval_stats_json(db, req_json, ptr::null(), "pd_eval_stats_json")
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_eval_stats_cancellable_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
    cancel_tok: *const PdCancelToken,
) -> *mut c_char {
    ffi_guard_json("pd_eval_stats_cancellable_json", || {
        impl_eval_stats_json(db, req_json, cancel_tok, "pd_eval_stats_cancellable_json")
    })
}

fn impl_inspect_cell_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
    cancel_tok: *const PdCancelToken,
    fn_name: &str,
) -> *mut c_char {
    let db_guard = match read_db(db, fn_name) {
        Ok(g) => g,
        Err(e) => return err_json(e),
    };
    let Some(s) = cstr_to_str(req_json) else {
        return err_json(format!("{fn_name}: req_json is null"));
    };
    let req: Value = match serde_json::from_str(s) {
        Ok(v) => v,
        Err(e) => return err_json(format!("invalid inspect_cell JSON: {e}")),
    };
    let Some(stat_id) = req.get("stat_id").and_then(|v| v.as_str()) else {
        return err_json(format!("{fn_name}: missing `stat_id`"));
    };
    let subject = match resolve_subject_from_val(&db_guard, &req) {
        Ok(s) => s,
        Err(e) => return err_json(e),
    };
    let query = match parse_optional_query(&req) {
        Ok(q) => q,
        Err(e) => return err_json(e),
    };
    let dist_req: CellDistributionRequest = match req.get("distribution").filter(|v| !v.is_null()) {
        Some(v) => match serde_json::from_value(v.clone()) {
            Ok(d) => d,
            Err(e) => return err_json(format!("invalid distribution spec: {e}")),
        },
        None => CellDistributionRequest::default(),
    };
    let include_hands = req
        .get("include_hands")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let hand_set = req
        .get("hand_set")
        .and_then(|v| v.as_str())
        .map(parse_hand_set_str)
        .unwrap_or(HandSet::Action);
    let minus_stat_id = req.get("minus_stat_id").and_then(|v| v.as_str());
    let dd_filter: DrilldownFilter = match req.get("drilldown_filter").filter(|v| !v.is_null()) {
        Some(v) => match serde_json::from_value(v.clone()) {
            Ok(f) => f,
            Err(e) => return err_json(format!("invalid drilldown_filter: {e}")),
        },
        None => DrilldownFilter::none(),
    };
    let limit = req
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(50);
    let offset = req
        .get("offset")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(0);

    let mut reg = default_registry();
    if let Err(e) = merge_custom_stats_from_config(&mut reg, &req) {
        return err_json(e);
    }
    let resolved_stat_id =
        resolve_stat_id_in_registry(&reg, stat_id).unwrap_or_else(|| stat_id.to_string());
    let stat_id = resolved_stat_id.as_str();
    let resolved_minus = minus_stat_id.map(|m| {
        resolve_stat_id_in_registry(&reg, m).unwrap_or_else(|| m.to_string())
    });
    let minus_stat_id = resolved_minus.as_deref();
    let can_inline = include_hands
        && minus_stat_id.is_none()
        && dd_filter.bucket_index.is_none()
        && !dd_filter.has_combo_filter()
        && dd_filter.postflop_category.is_none()
        && dd_filter.hand_class_slot.is_none()
        && matches!(reg.get(stat_id), Some(StatDef::Plain(_)));

    let cancel_flag = cancel_flag_from_ptr(cancel_tok);
    let is_cancelled = || {
        cancel_flag
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
    };

    let (dist, hands) = if can_inline {
        let inline_spec = InlineDrilldownSpec {
            set: hand_set,
            only_with_hole_cards: dd_filter.only_with_hole_cards,
            sizing_basis: dd_filter.sizing_basis.unwrap_or(SizingBasis::AmountToPot),
            is_facing_bet: dd_filter.is_facing_bet,
            limit,
            offset,
        };
        match compute_cell_distribution_with_hands_cancellable(
            &db_guard,
            &reg,
            &subject,
            &query,
            stat_id,
            &dist_req,
            Some(&inline_spec),
            &is_cancelled,
        ) {
            Ok((d, h_opt)) => (d, h_opt),
            Err(e) => return err_json(format!("compute_cell_distribution failed: {e}")),
        }
    } else {
        let dist = match compute_cell_distribution_cancellable(
            &db_guard,
            &reg,
            &subject,
            &query,
            stat_id,
            &dist_req,
            &is_cancelled,
        ) {
            Ok(d) => d,
            Err(e) => return err_json(format!("compute_cell_distribution failed: {e}")),
        };
        let hands = if include_hands {
            match query_stat_hands_cancellable(
                &db_guard,
                &reg,
                &subject,
                &query,
                stat_id,
                hand_set,
                minus_stat_id,
                &dd_filter,
                limit,
                offset,
                &is_cancelled,
            ) {
                Ok(dd) => Some(dd),
                Err(e) => return err_json(format!("query_stat_hands failed: {e}")),
            }
        } else {
            None
        };
        (dist, hands)
    };

    ok_value(serde_json::json!({
        "ok": true,
        "distribution": dist,
        "drilldown": hands,
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_inspect_cell_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
) -> *mut c_char {
    ffi_guard_json("pd_inspect_cell_json", || {
        impl_inspect_cell_json(db, req_json, ptr::null(), "pd_inspect_cell_json")
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_inspect_cell_cancellable_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
    cancel_tok: *const PdCancelToken,
) -> *mut c_char {
    ffi_guard_json("pd_inspect_cell_cancellable_json", || {
        impl_inspect_cell_json(
            db,
            req_json,
            cancel_tok,
            "pd_inspect_cell_cancellable_json",
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_get_hand_json(db: *mut PdDbHandle, hand_uid: u64) -> *mut c_char {
    ffi_guard_json("pd_get_hand_json", || {
        let db_guard = match read_db(db, "pd_get_hand_json") {
            Ok(g) => g,
            Err(e) => return err_json(e),
        };
        let stored = match db_guard.get_hand_by_uid(hand_uid) {
            Ok(Some(h)) => h,
            Ok(None) => return err_json(format!("hand_uid {hand_uid} not found")),
            Err(e) => return err_json(format!("get_hand_by_uid failed: {e}")),
        };
        let h = &stored.hand;
        let bb = h.bb_units.max(1) as f64;
        let scale = UNIT_SCALE as f64;

        let mut boards: Vec<Vec<String>> = Vec::new();
        for b in 0..(h.num_boards as usize).min(3) {
            let len = (h.board_lens[b] as usize).min(5);
            let cards: Vec<String> = (0..len)
                .map(|i| Card(h.boards[b * 5 + i]).to_string())
                .collect();
            boards.push(cards);
        }

        let seats: Vec<Value> = stored
            .players
            .iter()
            .map(|p| {
                let name = db_guard
                    .player_name(p.player_id)
                    .map(|(_, n)| n.to_string())
                    .unwrap_or_else(|| format!("player_{}", p.player_id));
                let hole: Vec<String> = (0..(p.hole_len as usize).min(6))
                    .map(|i| Card(p.hole_cards[i]).to_string())
                    .collect();
                serde_json::json!({
                    "player_id": p.player_id,
                    "player_name": name,
                    "seat_idx": p.seat_idx,
                    "seat_no": p.seat_no,
                    "position": Position::from_u8(canonical_table_position(h, p)).as_str(),
                    "starting_stack_units": p.starting_stack,
                    "starting_stack_bb": p.starting_stack as f64 / bb,
                    "bounty_units": p.bounty_units,
                    "hole_cards": hole,
                    "net_units": p.net_units,
                    "net_bb": p.net_units as f64 / bb,
                    "ev_net_units": p.ev_net_units,
                    "ev_net_bb": p.ev_net_units as f64 / bb,
                    "rake_units": p.rake_units,
                    "splash_units": p.splash_units,
                    "preflop_flags": p.preflop_flags,
                    "flop_hand_class": p.flop_hand_class,
                    "turn_hand_class": p.turn_hand_class,
                    "river_hand_class": p.river_hand_class,
                })
            })
            .collect();

        let events: Vec<Value> = stored
            .events
            .iter()
            .enumerate()
            .map(|(idx, e)| {
                serde_json::json!({
                    "step_idx": idx,
                    "actor_seat": e.actor_seat,
                    "street": Street::from_u8(e.street),
                    "action": ActionKind::from_u8(e.action),
                    "action_num_on_street": e.action_num_on_street,
                    "active_players_with_chips": e.active_players_with_chips,
                    "players_in_pot": e.players_in_pot,
                    "aggressor_seat": e.aggressor_seat,
                    "board_idx": e.board_idx,
                    "flags": e.flags,
                    "time_ms": e.time_ms,
                    "amount_units": e.amount,
                    "amount_bb": e.amount as f64 / bb,
                    "total_street_bet_units": e.total_street_bet,
                    "effective_amount_units": e.effective_amount,
                    "pot_before_units": e.pot_before,
                    "pot_before_bb": e.pot_before as f64 / bb,
                    "street_initial_pot_units": e.street_initial_pot,
                    "own_stack_before_bb": e.own_stack_before as f64 / bb,
                    "eff_stack_at_decision_bb": e.eff_stack_at_decision as f64 / bb,
                    "eff_stack_vpiped_bb": e.eff_stack_vpiped as f64 / bb,
                    "actor_invested_before_bb": e.actor_invested_before as f64 / bb,
                })
            })
            .collect();

        ok_value(serde_json::json!({
            "ok": true,
            "hand": {
                "hand_uid": h.hand_uid,
                "room_hand_id_num": (stored.room_hand_id_num > 0).then_some(stored.room_hand_id_num),
                "room_hand_id": (stored.room_hand_id_num > 0).then(|| stored.room_hand_id_num.to_string()),
                "dedup_key": h.dedup_key,
                "upload_id": h.upload_id,
                "segment_id": stored.segment_id,
                "local_idx": stored.local_idx,
                "timestamp_utc": h.timestamp_utc,
                "room": Room::from_u8(h.room_id).as_str(),
                "game_type": GameType::from_u8(h.game_type),
                "format": GameFormat::from_u8(h.format),
                "currency": Currency::from_u8(h.currency),
                "table_max": h.table_max,
                "n_players": h.n_players,
                "button_seat": h.button_seat,
                "sb": h.sb_units as f64 / scale,
                "bb": h.bb_units as f64 / scale,
                "ante": h.ante_units as f64 / scale,
                "rake": h.rake_units as f64 / scale,
                "splash": h.splash_units as f64 / scale,
                "buyin_cents": h.buyin_cents,
                "flags": h.flags,
                "board_texture_bits": h.board_texture_bits,
                "boards": boards,
                "seats": seats,
                "events": events,
                "raw_text": stored.raw_text,
            }
        }))
    })
}

// ============================================================================
// Research Runs Persistence (`meta.sqlite::research_runs`)
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn pd_save_research_run_json(
    db: *mut PdDbHandle,
    title: *const c_char,
    kind: *const c_char,
    script_path: *const c_char,
    script_hash: *const c_char,
    params_json: *const c_char,
    payload_json: *const c_char,
) -> *mut c_char {
    ffi_guard_json("pd_save_research_run_json", || {
        let db_guard = match read_db(db, "pd_save_research_run_json") {
            Ok(g) => g,
            Err(e) => return err_json(e),
        };
        let Some(title) = cstr_to_str(title) else {
            return err_json("pd_save_research_run_json: title is null");
        };
        let kind = cstr_to_str(kind).unwrap_or("table");
        let script_path = cstr_to_str(script_path).unwrap_or("");
        let script_hash = cstr_to_str(script_hash).unwrap_or("");
        let raw_params = cstr_to_str(params_json).unwrap_or("{}");
        let raw_payload = cstr_to_str(payload_json).unwrap_or("{}");

        let mut params_val: Value = match serde_json::from_str(raw_params) {
            Ok(v) => v,
            Err(e) => return err_json(format!("invalid params_json: {e}")),
        };
        if let Err(e) = serde_json::from_str::<Value>(raw_payload) {
            return err_json(format!("invalid payload_json: {e}"));
        }
        if let Some(obj) = params_val.as_object_mut() {
            obj.entry("db_snapshot_sig".to_string())
                .or_insert_with(|| Value::String(db_guard.db_snapshot_sig()));
        }
        let normalized_params = params_val.to_string();

        match db_guard.create_research_run(
            title,
            kind,
            script_path,
            script_hash,
            &normalized_params,
            raw_payload,
        ) {
            Ok(rec) => ok_value(serde_json::json!({
                "ok": true,
                "run": rec,
            })),
            Err(e) => err_json(format!("create_research_run failed: {e}")),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_list_research_runs_json(
    db: *mut PdDbHandle,
    kind: *const c_char,
    limit: u32,
    offset: u32,
) -> *mut c_char {
    ffi_guard_json("pd_list_research_runs_json", || {
        let db_guard = match read_db(db, "pd_list_research_runs_json") {
            Ok(g) => g,
            Err(e) => return err_json(e),
        };
        let kind_opt = cstr_to_str(kind).filter(|s| !s.is_empty());
        let lim = if limit == 0 { 50 } else { limit as usize };
        match db_guard.list_research_runs(kind_opt, lim, offset as usize) {
            Ok(runs) => ok_value(serde_json::json!({
                "ok": true,
                "count": runs.len(),
                "runs": runs,
            })),
            Err(e) => err_json(format!("list_research_runs failed: {e}")),
        }
    })
}

// ============================================================================
// Hand2Note 3 Config Scanner & Popup Importer
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn pd_scan_h2n_config_json(config_dir: *const c_char) -> *mut c_char {
    ffi_guard_json("pd_scan_h2n_config_json", || {
        let Some(dir) = cstr_to_str(config_dir) else {
            return err_json("pd_scan_h2n_config_json: config_dir is null");
        };
        match scan_h2n3_config(dir) {
            Ok(cat) => {
                let popups: Vec<Value> = cat
                    .list_popups()
                    .into_iter()
                    .map(|(id, name, locked, path)| {
                        serde_json::json!({
                            "id": id,
                            "name": name,
                            "locked": locked,
                            "path": path.display().to_string(),
                        })
                    })
                    .collect();
                let huds: Vec<Value> = cat
                    .list_huds()
                    .into_iter()
                    .map(|(id, name, locked, path)| {
                        serde_json::json!({
                            "id": id,
                            "name": name,
                            "locked": locked,
                            "path": path.display().to_string(),
                        })
                    })
                    .collect();
                ok_value(serde_json::json!({
                    "ok": true,
                    "root_dir": cat.root_dir.display().to_string(),
                    "stats": cat.stats,
                    "popups": popups,
                    "huds": huds,
                    "aliases_count": cat.aliases.len(),
                    "failures": cat.failures,
                }))
            }
            Err(e) => err_json(format!("scan_h2n3_config failed: {e}")),
        }
    })
}

fn impl_import_h2n_popup_json(
    config_dir: *const c_char,
    popup_name_or_all: *const c_char,
    config_path: *const c_char,
    fn_name: &str,
) -> *mut c_char {
    let Some(dir) = cstr_to_str(config_dir) else {
        return err_json(format!("{fn_name}: config_dir is null"));
    };
    let Some(target) = cstr_to_str(popup_name_or_all) else {
        return err_json(format!("{fn_name}: popup_name_or_all is null"));
    };
    let cfg_req = match cstr_to_opt_str(config_path, "config_path") {
        Ok(Some(s)) if !s.trim().is_empty() => Some(serde_json::json!({ "config_path": s })),
        Ok(_) => None,
        Err(e) => return err_json(e),
    };

    let cat = match scan_h2n3_config(dir) {
        Ok(c) => c,
        Err(e) => return err_json(format!("scan_h2n3_config failed: {e}")),
    };

    let targets: Vec<String> = if target.eq_ignore_ascii_case("all") || target == "*" {
        cat.popups
            .iter()
            .map(|e| e.profile.header.id.to_string())
            .collect()
    } else {
        vec![target.to_string()]
    };

    let cfg_path = resolve_config_path_opt(cfg_req.as_ref());
    let mut cfg = match GlobalConfigStore::open_or_create(&cfg_path) {
        Ok(c) => c,
        Err(e) => return err_json(format!("open_or_create config failed: {e}")),
    };

    let mut imported_summaries = Vec::new();
    let mut errors = Vec::new();
    for q in targets {
        match import_popup_from_config(&cat, &q) {
            Ok(mut popup) => {
                let clean_name = strip_nul(&popup.name);
                if !clean_name.is_empty() {
                    popup.name = clean_name;
                }
                sanitize_imported_popup(&mut popup);
                let compilation_report =
                    (!popup.filters.is_empty() || !popup.expressions.is_empty())
                        .then(|| compile_h2n_popup(&popup).report);
                let layout_json = match serde_json::to_string(&popup) {
                    Ok(j) => j,
                    Err(e) => {
                        errors.push(format!("{q}: serialize failed: {e}"));
                        continue;
                    }
                };
                match cfg.upsert_popup(&popup.name, "h2n3", &layout_json, "{}") {
                    Ok(rec) => imported_summaries.push(serde_json::json!({
                        "popup_id": rec.popup_id,
                        "name": rec.name,
                        "pages": popup.pages.len(),
                        "filters": popup.filters.len(),
                        "expressions": popup.expressions.len(),
                        "was_encrypted": popup.was_encrypted,
                        "compilation_report": compilation_report,
                    })),
                    Err(e) => errors.push(format!("{}: save failed: {e}", popup.name)),
                }
            }
            Err(e) => errors.push(format!("{q}: {e}")),
        }
    }

    ok_value(serde_json::json!({
        "ok": errors.is_empty() || !imported_summaries.is_empty(),
        "imported_count": imported_summaries.len(),
        "imported": imported_summaries,
        "errors": errors,
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_import_h2n_popup_json(
    _db: *mut PdDbHandle,
    config_dir: *const c_char,
    popup_name_or_all: *const c_char,
) -> *mut c_char {
    ffi_guard_json("pd_import_h2n_popup_json", || {
        impl_import_h2n_popup_json(
            config_dir,
            popup_name_or_all,
            ptr::null(),
            "pd_import_h2n_popup_json",
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_import_h2n_popup_with_config_json(
    _db: *mut PdDbHandle,
    config_dir: *const c_char,
    popup_name_or_all: *const c_char,
    config_path: *const c_char,
) -> *mut c_char {
    ffi_guard_json("pd_import_h2n_popup_with_config_json", || {
        impl_import_h2n_popup_json(
            config_dir,
            popup_name_or_all,
            config_path,
            "pd_import_h2n_popup_with_config_json",
        )
    })
}

// ============================================================================
// AntiFraud, Similarity, Behavioral & Dynamic Cohorts FFI Helpers
// ============================================================================

fn impl_run_antifraud_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
    cancel_tok: *const PdCancelToken,
    fn_name: &str,
) -> *mut c_char {
    let db_guard = match read_db(db, fn_name) {
        Ok(g) => g,
        Err(e) => return err_json(e),
    };
    let req: Value = match cstr_to_opt_str(req_json, "req_json") {
        Ok(Some(s)) if !s.trim().is_empty() => match serde_json::from_str(s) {
            Ok(v) => v,
            Err(e) => return err_json(format!("invalid antifraud request JSON: {e}")),
        },
        Ok(_) => serde_json::json!({}),
        Err(e) => return err_json(e),
    };
    let profile = if let Some(p_val) = req.get("profile_obj").filter(|v| !v.is_null()) {
        match serde_json::from_value::<AntiFraudProfile>(p_val.clone()) {
            Ok(p) => p,
            Err(e) => return err_json(format!("invalid profile_obj JSON: {e}")),
        }
    } else {
        let id_or_path = req
            .get("profile")
            .and_then(|v| v.as_str())
            .unwrap_or("wpn-mtt-v4");
        match load_or_builtin_profile(id_or_path) {
            Ok(p) => p,
            Err(e) => return err_json(e.to_string()),
        }
    };
    let options: RunProfileOptions = match req.get("options").filter(|v| !v.is_null()) {
        Some(v) => match serde_json::from_value(v.clone()) {
            Ok(o) => o,
            Err(e) => return err_json(format!("invalid options JSON: {e}")),
        },
        None => RunProfileOptions::default(),
    };

    let cancel_flag = cancel_flag_from_ptr(cancel_tok);
    let is_cancelled = || {
        cancel_flag
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
    };
    match run_profile_cancellable(&db_guard, &profile, None, &options, &is_cancelled) {
        Ok(rep) => ok_value(serde_json::json!({
            "ok": true,
            "report": rep,
        })),
        Err(e) => err_json(format!("run_profile failed: {e}")),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_run_antifraud_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
) -> *mut c_char {
    ffi_guard_json("pd_run_antifraud_json", || {
        impl_run_antifraud_json(db, req_json, ptr::null(), "pd_run_antifraud_json")
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_run_antifraud_cancellable_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
    cancel_tok: *const PdCancelToken,
) -> *mut c_char {
    ffi_guard_json("pd_run_antifraud_cancellable_json", || {
        impl_run_antifraud_json(
            db,
            req_json,
            cancel_tok,
            "pd_run_antifraud_cancellable_json",
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_player_portrait_json(
    db: *mut PdDbHandle,
    player_id: u64,
    query_json: *const c_char,
) -> *mut c_char {
    ffi_guard_json("pd_player_portrait_json", || {
        let db_guard = match read_db(db, "pd_player_portrait_json") {
            Ok(g) => g,
            Err(e) => return err_json(e),
        };
        let query: QueryFilter = match cstr_to_opt_str(query_json, "query_json") {
            Ok(Some(s)) if !s.trim().is_empty() => match serde_json::from_str(s) {
                Ok(q) => q,
                Err(e) => return err_json(format!("invalid query JSON: {e}")),
            },
            Ok(_) => QueryFilter::new(),
            Err(e) => return err_json(e),
        };
        match evaluate_player_portrait(&db_guard, player_id, &query) {
            Ok(portrait) => ok_value(serde_json::json!({
                "ok": true,
                "portrait": portrait,
            })),
            Err(e) => err_json(format!("evaluate_player_portrait failed: {e}")),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_compare_players_json(
    db: *mut PdDbHandle,
    player_a_id: u64,
    player_b_id: u64,
    cfg_json: *const c_char,
) -> *mut c_char {
    ffi_guard_json("pd_compare_players_json", || {
        let db_guard = match read_db(db, "pd_compare_players_json") {
            Ok(g) => g,
            Err(e) => return err_json(e),
        };
        let cfg: SimilarityConfig = match cstr_to_opt_str(cfg_json, "cfg_json") {
            Ok(Some(s)) if !s.trim().is_empty() => match serde_json::from_str(s) {
                Ok(c) => c,
                Err(e) => return err_json(format!("invalid similarity config JSON: {e}")),
            },
            Ok(_) => SimilarityConfig::default(),
            Err(e) => return err_json(e),
        };
        match compare_players_in_db(&db_guard, player_a_id, player_b_id, &QueryFilter::new(), &cfg)
        {
            Ok(rep) => ok_value(serde_json::json!({
                "ok": true,
                "similarity": rep,
            })),
            Err(e) => err_json(format!("compare_players_in_db failed: {e}")),
        }
    })
}

fn impl_eval_dynamic_cohort_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
    cancel_tok: *const PdCancelToken,
    fn_name: &str,
) -> *mut c_char {
    let Some(s) = cstr_to_str(req_json) else {
        return err_json(format!("{fn_name}: req_json is null"));
    };
    let req: Value = match serde_json::from_str(s) {
        Ok(v) => v,
        Err(e) => return err_json(format!("invalid cohort request JSON: {e}")),
    };
    let name = req
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("dynamic_cohort");
    let query = match parse_optional_query(&req) {
        Ok(q) => q,
        Err(e) => return err_json(e),
    };
    let save = req.get("save").and_then(|v| v.as_bool()).unwrap_or(false);

    let rule = if let Some(r_val) = req.get("rule").filter(|v| !v.is_null()) {
        match serde_json::from_value::<CohortRule>(r_val.clone()) {
            Ok(r) => r,
            Err(e) => return err_json(format!("invalid cohort rule JSON: {e}")),
        }
    } else if let Some(expr) = req.get("rule_expr").and_then(|v| v.as_str()) {
        match parse_cohort_rule_expr(expr) {
            Ok(r) => r,
            Err(e) => return err_json(e.to_string()),
        }
    } else {
        return err_json("cohort request requires `rule` or `rule_expr`");
    };

    let mut reg = default_registry();
    if let Err(e) = merge_custom_stats_from_config(&mut reg, &req) {
        return err_json(e);
    }

    let cancel_flag = cancel_flag_from_ptr(cancel_tok);
    let is_cancelled = || {
        cancel_flag
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
    };

    let res = if save {
        let mut db_guard = match write_db(db, fn_name) {
            Ok(g) => g,
            Err(e) => return err_json(e),
        };
        evaluate_and_save_dynamic_cohort_cancellable(
            &mut db_guard,
            name,
            &rule,
            &query,
            Some(&reg),
            &is_cancelled,
        )
    } else {
        let db_guard = match read_db(db, fn_name) {
            Ok(g) => g,
            Err(e) => return err_json(e),
        };
        evaluate_dynamic_cohort_cancellable(
            &db_guard,
            name,
            &rule,
            &query,
            Some(&reg),
            &is_cancelled,
        )
    };
    match res {
        Ok(rep) => ok_value(serde_json::json!({
            "ok": true,
            "cohort": rep,
        })),
        Err(e) => err_json(format!("cohort evaluation failed: {e}")),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_eval_dynamic_cohort_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
) -> *mut c_char {
    ffi_guard_json("pd_eval_dynamic_cohort_json", || {
        impl_eval_dynamic_cohort_json(
            db,
            req_json,
            ptr::null(),
            "pd_eval_dynamic_cohort_json",
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_eval_dynamic_cohort_cancellable_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
    cancel_tok: *const PdCancelToken,
) -> *mut c_char {
    ffi_guard_json("pd_eval_dynamic_cohort_cancellable_json", || {
        impl_eval_dynamic_cohort_json(
            db,
            req_json,
            cancel_tok,
            "pd_eval_dynamic_cohort_cancellable_json",
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_detect_behavioral_json(
    db: *mut PdDbHandle,
    detector: *const c_char,
    cfg_json: *const c_char,
) -> *mut c_char {
    ffi_guard_json("pd_detect_behavioral_json", || {
        let db_guard = match read_db(db, "pd_detect_behavioral_json") {
            Ok(g) => g,
            Err(e) => return err_json(e),
        };
        let det = match cstr_to_opt_str(detector, "detector") {
            Ok(Some(d)) => d,
            Ok(None) => return err_json("pd_detect_behavioral_json: detector name is null"),
            Err(e) => return err_json(e),
        };
        let raw_cfg = match cstr_to_opt_str(cfg_json, "cfg_json") {
            Ok(s) => s.unwrap_or("").trim(),
            Err(e) => return err_json(e),
        };

        match det.to_ascii_lowercase().as_str() {
            "coseat" => {
                let cfg: CoseatConfig = if raw_cfg.is_empty() {
                    CoseatConfig::default()
                } else {
                    match serde_json::from_str(raw_cfg) {
                        Ok(c) => c,
                        Err(e) => return err_json(format!("invalid coseat config: {e}")),
                    }
                };
                match detect_coseat(&db_guard, &cfg) {
                    Ok(rep) => ok_value(serde_json::json!({ "ok": true, "report": rep })),
                    Err(e) => err_json(e.to_string()),
                }
            }
            "account_change" => {
                let cfg: AccountChangeConfig = if raw_cfg.is_empty() {
                    AccountChangeConfig::default()
                } else {
                    match serde_json::from_str(raw_cfg) {
                        Ok(c) => c,
                        Err(e) => return err_json(format!("invalid account_change config: {e}")),
                    }
                };
                match detect_account_changes(&db_guard, &cfg) {
                    Ok(rep) => ok_value(serde_json::json!({ "ok": true, "report": rep })),
                    Err(e) => err_json(e.to_string()),
                }
            }
            "chipdump" | "softplay" | "chipdump_softplay" => {
                let cfg: ChipdumpSoftplayConfig = if raw_cfg.is_empty() {
                    ChipdumpSoftplayConfig::default()
                } else {
                    match serde_json::from_str(raw_cfg) {
                        Ok(c) => c,
                        Err(e) => {
                            return err_json(format!("invalid chipdump_softplay config: {e}"))
                        }
                    }
                };
                match detect_chipdump_softplay(&db_guard, &cfg) {
                    Ok(rep) => ok_value(serde_json::json!({ "ok": true, "report": rep })),
                    Err(e) => err_json(e.to_string()),
                }
            }
            other => err_json(format!(
                "unknown behavioral detector '{other}' (expected coseat|account_change|chipdump_softplay)"
            )),
        }
    })
}

/// Build a Spin & Go / 888 BLAST 1-bb profile, Shannon entropy, and reconstructed `cEV/game` report.
#[unsafe(no_mangle)]
pub extern "C" fn pd_spin_blast_report_json(
    db: *mut PdDbHandle,
    player_id: u64,
    cfg_json: *const c_char,
) -> *mut c_char {
    ffi_guard_json("pd_spin_blast_report_json", || {
        let db_guard = match read_db(db, "pd_spin_blast_report_json") {
            Ok(g) => g,
            Err(e) => return err_json(e),
        };
        let cfg: SpinBlastConfig = match cstr_to_opt_str(cfg_json, "cfg_json") {
            Ok(Some(s)) if !s.trim().is_empty() => match serde_json::from_str(s) {
                Ok(c) => c,
                Err(e) => return err_json(format!("invalid spin_blast config JSON: {e}")),
            },
            Ok(_) => SpinBlastConfig::default(),
            Err(e) => return err_json(e),
        };
        match build_spin_blast_profile(&db_guard, player_id, &cfg) {
            Ok(rep) => ok_value(serde_json::json!({
                "ok": true,
                "report": rep,
            })),
            Err(e) => err_json(format!("build_spin_blast_profile failed: {e}")),
        }
    })
}

// ============================================================================
// Offline Catalog, Stat Preview, Custom Stats & Popups CRUD (No HTTP Required)
// ============================================================================

fn parse_optional_json_req(req_json: *const c_char, fn_name: &str) -> Result<Value, String> {
    match cstr_to_opt_str(req_json, fn_name)? {
        Some(s) if !s.trim().is_empty() => {
            serde_json::from_str(s).map_err(|e| format!("{fn_name}: invalid JSON: {e}"))
        }
        _ => Ok(serde_json::json!({})),
    }
}

fn custom_stat_rec_to_json(rec: CustomStatRecord) -> Value {
    let definition: Value =
        serde_json::from_str(&rec.spec_json).unwrap_or_else(|_| serde_json::json!({}));
    let kind = definition
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("plain")
        .to_string();
    serde_json::json!({
        "stat_id": rec.stat_id,
        "name": rec.name,
        "kind": kind,
        "group": rec.category,
        "definition": definition,
        "created_at": rec.created_at,
        "updated_at": rec.updated_at,
    })
}

fn popup_meta_from_layout(layout_json: &str) -> (usize, bool, bool) {
    let Ok(v) = serde_json::from_str::<Value>(layout_json) else {
        return (0, false, false);
    };
    let pages = v
        .get("pages")
        .and_then(|x| x.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let is_hud = v.get("is_hud").and_then(|x| x.as_bool()).unwrap_or(false);
    let was_encrypted = v
        .get("was_encrypted")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    (pages, is_hud, was_encrypted)
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_stats_catalog_json(req_json: *const c_char) -> *mut c_char {
    ffi_guard_json("pd_stats_catalog_json", || {
        let req = match parse_optional_json_req(req_json, "pd_stats_catalog_json") {
            Ok(v) => v,
            Err(e) => return err_json(e),
        };
        let mut reg = default_registry();
        let (popup_bundle, allowed_extra_ids) =
            match merge_custom_stats_from_config_with_extras(&mut reg, &req) {
                Ok(b) => b,
                Err(e) => return err_json(e),
            };

        let mut stats = Vec::with_capacity(CORE_BUILTIN_STAT_IDS.len() + allowed_extra_ids.len());
        let mut push_entry = |id: &str| {
            if let Some(def) = reg.get(id) {
                let mut entry = match def {
                    StatDef::Plain(p) => {
                        let vm = match p.value_mode {
                            StatValueMode::Frequency => "frequency_pct",
                            StatValueMode::Mean { .. } => "mean",
                            StatValueMode::Count => "count",
                        };
                        serde_json::json!({
                            "id": p.id,
                            "group": p.group,
                            "kind": "plain",
                            "scope": format!("{:?}", p.scope),
                            "value_mode": vm,
                            "description": p.description,
                        })
                    }
                    StatDef::Expression(e) => serde_json::json!({
                        "id": e.id,
                        "group": e.group,
                        "kind": "expression",
                        "scope": Value::Null,
                        "value_mode": "expression",
                        "description": e.description,
                    }),
                };
                if let Some(warnings) = popup_bundle
                    .as_ref()
                    .and_then(|b| b.stat_warnings.get(id))
                    .filter(|w| !w.is_empty())
                {
                    if let Some(obj) = entry.as_object_mut() {
                        obj.insert(
                            "warnings".to_string(),
                            Value::Array(warnings.iter().cloned().map(Value::String).collect()),
                        );
                    }
                }
                stats.push(entry);
            }
        };
        for &core_id in CORE_BUILTIN_STAT_IDS {
            push_entry(core_id);
        }
        let mut extra_list: Vec<String> = reg
            .all_ids()
            .into_iter()
            .filter(|id| {
                !is_core_builtin_stat_id(id) && allowed_extra_ids.contains(&id.to_ascii_lowercase())
            })
            .map(String::from)
            .collect();
        extra_list.sort_by_key(|id| id.to_ascii_lowercase());
        for eid in extra_list {
            push_entry(&eid);
        }

        let mut payload = serde_json::json!({
            "ok": true,
            "stats": stats,
            "numeric_fields": CANONICAL_NUMERIC_FIELDS,
        });
        if let Some(ref bundle) = popup_bundle {
            if let Some(obj) = payload.as_object_mut() {
                if let Ok(rep_val) = serde_json::to_value(&bundle.report) {
                    obj.insert("popup_compilation_report".to_string(), rep_val);
                }
            }
        }
        ok_value(payload)
    })
}

fn impl_preview_stat_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
    cancel_tok: *const PdCancelToken,
    fn_name: &str,
) -> *mut c_char {
    let db_guard = match read_db(db, fn_name) {
        Ok(g) => g,
        Err(e) => return err_json(e),
    };
    let Some(raw) = cstr_to_str(req_json) else {
        return err_json(format!("{fn_name}: req_json is null"));
    };
    let req: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return err_json(format!("invalid preview_stat JSON: {e}")),
    };
    let subject = match resolve_subject_from_val(&db_guard, &req) {
        Ok(s) => s,
        Err(e) => return err_json(e),
    };
    let query = match parse_optional_query(&req) {
        Ok(q) => q,
        Err(e) => return err_json(e),
    };
    let sample_limit = req
        .get("sample_limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(10)
        .clamp(1, 100) as usize;
    let mode_str = req
        .get("mode")
        .or_else(|| req.get("kind"))
        .and_then(|v| v.as_str())
        .unwrap_or("plain");
    let is_expr_mode = matches!(
        mode_str.trim().to_ascii_lowercase().as_str(),
        "expression" | "expr"
    );

    let t0 = Instant::now();
    let mut reg = default_registry();
    if let Err(e) = merge_custom_stats_from_config(&mut reg, &req) {
        return err_json(e);
    }

    let (stat_id, metric) = if is_expr_mode {
        let Some(expr_val) = req.get("expression").filter(|v| !v.is_null()) else {
            return err_json(format!(
                "{fn_name}: expression payload required for mode='expression'"
            ));
        };
        let espec: ExpressionBuilderSpec = match serde_json::from_value(expr_val.clone()) {
            Ok(s) => s,
            Err(e) => return err_json(format!("invalid expression payload: {e}")),
        };
        let id = espec
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("CUSTOM_EXPR_PREVIEW")
            .to_string();
        let expr_def = match ExpressionStatDef::parse(&id, &espec.formula) {
            Ok(d) => d,
            Err(e) => return err_json(format!("expression parse failed: {e}")),
        };
        reg.register_expression(expr_def);
        (id, "raw_number")
    } else {
        let Some(plain_val) = req.get("plain").filter(|v| !v.is_null()) else {
            return err_json(format!("{fn_name}: plain payload required for mode='plain'"));
        };
        let pspec: PlainBuilderSpec = match serde_json::from_value(plain_val.clone()) {
            Ok(s) => s,
            Err(e) => return err_json(format!("invalid plain payload: {e}")),
        };
        let def = match build_plain_stat_from_spec(&pspec) {
            Ok(d) => d,
            Err(e) => return err_json(format!("plain stat spec error: {e}")),
        };
        let metric = match def.value_mode {
            StatValueMode::Frequency => "frequency_pct",
            StatValueMode::Mean { .. } => "raw_number",
            StatValueMode::Count => "count",
        };
        let id = def.id.clone();
        reg.register_plain(def);
        (id, metric)
    };

    let cancel_flag = cancel_flag_from_ptr(cancel_tok);
    let is_cancelled = || {
        cancel_flag
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
    };

    let results = match StatEngine::compute_cancellable(
        &db_guard,
        &reg,
        &subject,
        &query,
        &[stat_id.as_str()],
        &is_cancelled,
    ) {
        Ok(r) => r,
        Err(e) => return err_json(format!("StatEngine::compute failed: {e}")),
    };
    let Some(res) = results.get(&stat_id) else {
        return err_json("stat preview produced no result");
    };

    let (action_hands, miss_hands, action_total, miss_total) =
        match query_stat_hands_with_minus_set_cancellable(
            &db_guard,
            &reg,
            &subject,
            &query,
            &stat_id,
            HandSet::Action,
            None,
            &DrilldownFilter::none(),
            sample_limit,
            0,
            &is_cancelled,
        ) {
            Ok(act_dd) => {
                if is_cancelled() {
                    return err_json("preview_stat cancelled");
                }
                let miss_dd = query_stat_hands_with_minus_set_cancellable(
                    &db_guard,
                    &reg,
                    &subject,
                    &query,
                    &stat_id,
                    HandSet::Miss,
                    None,
                    &DrilldownFilter::none(),
                    sample_limit,
                    0,
                    &is_cancelled,
                );
                let (miss_items, miss_dd_total) = match miss_dd {
                    Ok(m) => (m.hands, m.total_count),
                    Err(e) if is_cancelled() => {
                        return err_json(format!("preview_stat cancelled: {e}"))
                    }
                    Err(_) => (Vec::new(), 0),
                };
                let (act_tot, miss_tot) = if is_expr_mode {
                    (act_dd.total_count, miss_dd_total)
                } else {
                    (res.actions, res.opps.saturating_sub(res.actions))
                };
                (act_dd.hands, miss_items, act_tot, miss_tot)
            }
            Err(e) if is_cancelled() => return err_json(format!("preview_stat cancelled: {e}")),
            Err(_) => {
                let (act_tot, miss_tot) = if is_expr_mode {
                    (0, 0)
                } else {
                    (res.actions, res.opps.saturating_sub(res.actions))
                };
                (Vec::new(), Vec::new(), act_tot, miss_tot)
            }
        };

    ok_value(serde_json::json!({
        "ok": true,
        "eval_ms": t0.elapsed().as_secs_f64() * 1000.0,
        "stat_id": stat_id,
        "metric": metric,
        "stat": res,
        "action_hands": action_hands,
        "miss_hands": miss_hands,
        "action_total": action_total,
        "miss_total": miss_total,
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_preview_stat_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
) -> *mut c_char {
    ffi_guard_json("pd_preview_stat_json", || {
        impl_preview_stat_json(db, req_json, ptr::null(), "pd_preview_stat_json")
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_preview_stat_cancellable_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
    cancel_tok: *const PdCancelToken,
) -> *mut c_char {
    ffi_guard_json("pd_preview_stat_cancellable_json", || {
        impl_preview_stat_json(
            db,
            req_json,
            cancel_tok,
            "pd_preview_stat_cancellable_json",
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_list_custom_stats_json(req_json: *const c_char) -> *mut c_char {
    ffi_guard_json("pd_list_custom_stats_json", || {
        let req = match parse_optional_json_req(req_json, "pd_list_custom_stats_json") {
            Ok(v) => v,
            Err(e) => return err_json(e),
        };
        let category = req
            .get("category")
            .or_else(|| req.get("group"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let cfg_path = resolve_config_path_opt(Some(&req));
        let cfg_opt = match GlobalConfigStore::open_readonly_if_exists(&cfg_path) {
            Ok(c) => c,
            Err(e) => return err_json(format!("open_readonly config failed: {e}")),
        };
        let Some(cfg) = cfg_opt else {
            return ok_value(serde_json::json!({ "ok": true, "stats": [] }));
        };
        let recs = match cfg.list_custom_stats(category) {
            Ok(r) => r,
            Err(e) => return err_json(format!("list_custom_stats failed: {e}")),
        };
        let stats: Vec<Value> = recs.into_iter().map(custom_stat_rec_to_json).collect();
        ok_value(serde_json::json!({ "ok": true, "stats": stats }))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_save_custom_stat_json(req_json: *const c_char) -> *mut c_char {
    ffi_guard_json("pd_save_custom_stat_json", || {
        let Some(raw) = cstr_to_str(req_json) else {
            return err_json("pd_save_custom_stat_json: req_json is null");
        };
        let req: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => return err_json(format!("invalid save_custom_stat JSON: {e}")),
        };
        let stat_id = req
            .get("stat_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if stat_id.is_empty() {
            return err_json("pd_save_custom_stat_json: stat_id cannot be empty");
        }
        // A custom stat must never replace one of the public built-in stats (ids are case-insensitive).
        if is_core_builtin_stat_id(stat_id) {
            return err_json(format!(
                "pd_save_custom_stat_json: stat_id '{stat_id}' is a built-in stat id; choose another id"
            ));
        }
        let name = req
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(stat_id)
            .to_string();
        let kind_raw = req
            .get("kind")
            .or_else(|| req.get("mode"))
            .and_then(|v| v.as_str())
            .unwrap_or("plain");
        let kind = match kind_raw.trim().to_ascii_lowercase().as_str() {
            "expression" | "expr" => "expression".to_string(),
            "plain" | "" => "plain".to_string(),
            other => {
                return err_json(format!(
                    "pd_save_custom_stat_json: unknown kind '{other}' (expected 'plain' or 'expression')"
                ));
            }
        };
        let group = req
            .get("group")
            .or_else(|| req.get("category"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Custom")
            .to_string();

        let mut plain_opt: Option<PlainBuilderSpec> =
            match req.get("plain").filter(|v| !v.is_null()) {
                Some(v) => match serde_json::from_value(v.clone()) {
                    Ok(p) => Some(p),
                    Err(e) => return err_json(format!("invalid plain payload: {e}")),
                },
                None => None,
            };
        let expr_opt: Option<ExpressionBuilderSpec> =
            match req.get("expression").filter(|v| !v.is_null()) {
                Some(v) => match serde_json::from_value(v.clone()) {
                    Ok(ex) => Some(ex),
                    Err(e) => return err_json(format!("invalid expression payload: {e}")),
                },
                None => None,
            };
        if kind == "plain" {
            if let Some(ref mut p) = plain_opt {
                if p.description.as_deref().is_none_or(|s| s.trim().is_empty()) {
                    p.description = Some(name.clone());
                }
            }
        }

        let stored_spec = CustomStatStoredSpec {
            kind,
            plain: plain_opt,
            expression: expr_opt,
        };
        let spec_json = match serde_json::to_string(&stored_spec) {
            Ok(s) => s,
            Err(e) => return err_json(format!("serialize spec failed: {e}")),
        };

        // Validate spec compilation before touching SQLite on disk.
        let mut reg = default_registry();
        if let Err(e) = merge_custom_stats_from_config(&mut reg, &req) {
            return err_json(e);
        }
        if let Err(e) =
            compile_custom_stat_spec_into_registry_with_group(&mut reg, stat_id, &group, &spec_json)
        {
            return err_json(format!("custom stat compile error: {e}"));
        }

        let cfg_path = resolve_config_path_opt(Some(&req));
        let mut cfg = match GlobalConfigStore::open_or_create(&cfg_path) {
            Ok(c) => c,
            Err(e) => return err_json(format!("open_or_create config failed: {e}")),
        };
        let rec = match cfg.upsert_custom_stat(stat_id, &name, &group, &spec_json) {
            Ok(r) => r,
            Err(e) => return err_json(format!("upsert_custom_stat failed: {e}")),
        };
        ok_value(serde_json::json!({
            "ok": true,
            "stat": custom_stat_rec_to_json(rec),
        }))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_delete_custom_stat_json(req_json: *const c_char) -> *mut c_char {
    ffi_guard_json("pd_delete_custom_stat_json", || {
        let Some(raw) = cstr_to_str(req_json) else {
            return err_json("pd_delete_custom_stat_json: req_json is null");
        };
        let req: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => return err_json(format!("invalid delete_custom_stat JSON: {e}")),
        };
        let stat_id = req
            .get("stat_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if stat_id.is_empty() {
            return err_json("pd_delete_custom_stat_json: stat_id cannot be empty");
        }
        let cfg_path = resolve_config_path_opt(Some(&req));
        if !cfg_path.is_file() {
            return ok_value(serde_json::json!({
                "ok": true,
                "deleted": false,
                "stat_id": stat_id,
            }));
        }
        let mut cfg = match GlobalConfigStore::open_or_create(&cfg_path) {
            Ok(c) => c,
            Err(e) => return err_json(format!("open_or_create config failed: {e}")),
        };
        let deleted = match cfg.delete_custom_stat(stat_id) {
            Ok(d) => d,
            Err(e) => return err_json(format!("delete_custom_stat failed: {e}")),
        };
        ok_value(serde_json::json!({
            "ok": true,
            "deleted": deleted,
            "stat_id": stat_id,
        }))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_list_popups_json(req_json: *const c_char) -> *mut c_char {
    ffi_guard_json("pd_list_popups_json", || {
        let req = match parse_optional_json_req(req_json, "pd_list_popups_json") {
            Ok(v) => v,
            Err(e) => return err_json(e),
        };
        let cfg_path = resolve_config_path_opt(Some(&req));
        let cfg_opt = match GlobalConfigStore::open_readonly_if_exists(&cfg_path) {
            Ok(c) => c,
            Err(e) => return err_json(format!("open_readonly config failed: {e}")),
        };
        let Some(cfg) = cfg_opt else {
            return ok_value(serde_json::json!({ "ok": true, "popups": [] }));
        };
        let recs = match cfg.list_popups() {
            Ok(r) => r,
            Err(e) => return err_json(format!("list_popups failed: {e}")),
        };
        let popups: Vec<Value> = recs
            .into_iter()
            .map(|rec| {
                let (page_count, is_hud, was_encrypted) = popup_meta_from_layout(&rec.layout_json);
                serde_json::json!({
                    "popup_id": rec.popup_id,
                    "name": strip_nul(&rec.name),
                    "source": rec.source,
                    "page_count": page_count,
                    "is_hud": is_hud,
                    "was_encrypted": was_encrypted,
                    "created_at": rec.created_at,
                    "updated_at": rec.updated_at,
                })
            })
            .collect();
        ok_value(serde_json::json!({ "ok": true, "popups": popups }))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_get_popup_json(req_json: *const c_char) -> *mut c_char {
    ffi_guard_json("pd_get_popup_json", || {
        let Some(raw) = cstr_to_str(req_json) else {
            return err_json("pd_get_popup_json: req_json is null");
        };
        let req: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => return err_json(format!("invalid get_popup JSON: {e}")),
        };
        let cfg_path = resolve_config_path_opt(Some(&req));
        let cfg_opt = match GlobalConfigStore::open_readonly_if_exists(&cfg_path) {
            Ok(c) => c,
            Err(e) => return err_json(format!("open_readonly config failed: {e}")),
        };
        let Some(cfg) = cfg_opt else {
            return err_json(format!("config not found at {}", cfg_path.display()));
        };

        let rec_opt = if let Some(pid) = req.get("popup_id").and_then(|v| v.as_i64()) {
            cfg.get_popup(pid)
        } else if let Some(name) = req
            .get("name")
            .or_else(|| req.get("popup_name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            cfg.get_popup_by_name(name)
        } else {
            return err_json("pd_get_popup_json: provide popup_id or name");
        };
        let rec = match rec_opt {
            Ok(Some(r)) => r,
            Ok(None) => return err_json("popup not found"),
            Err(e) => return err_json(format!("get_popup failed: {e}")),
        };

        let layout_val: Value = match serde_json::from_str::<ImportedPopup>(&rec.layout_json) {
            Ok(mut imported) => {
                sanitize_imported_popup(&mut imported);
                serde_json::to_value(&imported).unwrap_or_else(|_| Value::Null)
            }
            Err(_) => serde_json::from_str(&rec.layout_json).unwrap_or_else(|_| serde_json::json!({})),
        };
        let theme_val: Value =
            serde_json::from_str(&rec.theme_json).unwrap_or_else(|_| serde_json::json!({}));

        ok_value(serde_json::json!({
            "ok": true,
            "popup": {
                "popup_id": rec.popup_id,
                "name": strip_nul(&rec.name),
                "source": rec.source,
                "layout": layout_val,
                "theme": theme_val,
                "created_at": rec.created_at,
                "updated_at": rec.updated_at,
            },
        }))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_save_popup_json(req_json: *const c_char) -> *mut c_char {
    ffi_guard_json("pd_save_popup_json", || {
        let Some(raw) = cstr_to_str(req_json) else {
            return err_json("pd_save_popup_json: req_json is null");
        };
        let req: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => return err_json(format!("invalid save_popup JSON: {e}")),
        };

        let popup_val = req
            .get("popup")
            .or_else(|| req.get("layout"))
            .unwrap_or(&req);
        let mut popup: ImportedPopup = match serde_json::from_value(popup_val.clone()) {
            Ok(p) => p,
            Err(e) => return err_json(format!("invalid ImportedPopup JSON: {e}")),
        };

        let name_override = req.get("name").and_then(|v| v.as_str());
        let popup_id_opt = req.get("popup_id").and_then(|v| v.as_i64());
        let overwrite = req
            .get("overwrite")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let source_override = req
            .get("source")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let theme_val_opt = req.get("theme").filter(|v| !v.is_null());

        // Validate & normalize BEFORE opening/writing config SQLite.
        let cfg_path = resolve_config_path_opt(Some(&req));
        let mut reg = default_registry();
        if let Ok(Some(ro_cfg)) = GlobalConfigStore::open_readonly_if_exists(&cfg_path) {
            reg = match build_registry_with_store(reg, &ro_cfg, None) {
                Ok(r) => r,
                Err(e) => return err_json(e),
            };
        }
        if !popup.filters.is_empty() || !popup.expressions.is_empty() {
            let bundle = compile_h2n_popup(&popup);
            reg.merge_from(&bundle.registry);
        }
        let warnings = match normalize_and_validate_custom_popup(&mut popup, name_override, &reg) {
            Ok(w) => w,
            Err(e) => return err_json(e),
        };
        let mut cfg = match GlobalConfigStore::open_or_create(&cfg_path) {
            Ok(c) => c,
            Err(e) => return err_json(format!("open_or_create config failed: {e}")),
        };
        let page_count = popup.pages.len();
        let is_hud = popup.is_hud;
        let was_encrypted = popup.was_encrypted;
        let layout_json = match serde_json::to_string(&popup) {
            Ok(s) => s,
            Err(e) => return err_json(format!("serialize popup layout failed: {e}")),
        };

        let rec = if let Some(pid) = popup_id_opt {
            let existing = match cfg.get_popup(pid) {
                Ok(Some(r)) => r,
                Ok(None) => return err_json(format!("popup {pid} not found")),
                Err(e) => return err_json(format!("get_popup failed: {e}")),
            };
            let source = source_override
                .unwrap_or_else(|| {
                    if existing.source == "starter" {
                        "custom"
                    } else {
                        existing.source.as_str()
                    }
                })
                .to_string();
            let theme_json = match theme_val_opt {
                Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string()),
                None => existing.theme_json,
            };
            match cfg.update_popup_by_id(pid, &popup.name, &source, &layout_json, &theme_json) {
                Ok(Some(r)) => r,
                Ok(None) => return err_json(format!("popup {pid} not found")),
                Err(e) => return err_json(format!("update_popup_by_id failed: {e}")),
            }
        } else {
            let existing_by_name = match cfg.get_popup_by_name(&popup.name) {
                Ok(o) => o,
                Err(e) => return err_json(format!("get_popup_by_name failed: {e}")),
            };
            if !overwrite && existing_by_name.is_some() {
                return err_json(format!(
                    "popup with name '{}' already exists (pass popup_id or overwrite=true)",
                    popup.name
                ));
            }
            let source = source_override.unwrap_or("custom").to_string();
            let theme_json = match theme_val_opt {
                Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string()),
                None => "{}".to_string(),
            };
            let res = if overwrite {
                cfg.upsert_popup(&popup.name, &source, &layout_json, &theme_json)
            } else {
                cfg.create_popup(&popup.name, &source, &layout_json, &theme_json)
            };
            match res {
                Ok(r) => r,
                Err(e) => return err_json(format!("save_popup failed: {e}")),
            }
        };

        ok_value(serde_json::json!({
            "ok": true,
            "popup_id": rec.popup_id,
            "name": rec.name,
            "source": rec.source,
            "page_count": page_count,
            "is_hud": is_hud,
            "was_encrypted": was_encrypted,
            "warnings": warnings,
        }))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_add_stat_to_popup_json(req_json: *const c_char) -> *mut c_char {
    ffi_guard_json("pd_add_stat_to_popup_json", || {
        let Some(raw) = cstr_to_str(req_json) else {
            return err_json("pd_add_stat_to_popup_json: req_json is null");
        };
        let req: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => return err_json(format!("invalid add_stat_to_popup JSON: {e}")),
        };
        let raw_stat_id = req
            .get("stat_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if raw_stat_id.is_empty() {
            return err_json("pd_add_stat_to_popup_json: stat_id cannot be empty");
        }

        let cfg_path = resolve_config_path_opt(Some(&req));
        let mut cfg = match GlobalConfigStore::open_or_create(&cfg_path) {
            Ok(c) => c,
            Err(e) => return err_json(format!("open_or_create config failed: {e}")),
        };

        let popup_id_opt = req.get("popup_id").and_then(|v| v.as_i64());
        let new_popup_name = req
            .get("new_popup_name")
            .or_else(|| req.get("popup_name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let page_id = req.get("page_id").and_then(|v| v.as_str());
        let new_page_title = req.get("new_page_title").and_then(|v| v.as_str());

        let (mut existing_rec, mut popup) = if let Some(pid) = popup_id_opt {
            let rec = match cfg.get_popup(pid) {
                Ok(Some(r)) => r,
                Ok(None) => return err_json(format!("popup {pid} not found")),
                Err(e) => return err_json(format!("get_popup failed: {e}")),
            };
            let pop: ImportedPopup = match serde_json::from_str(&rec.layout_json) {
                Ok(p) => p,
                Err(e) => return err_json(format!("parse popup layout failed: {e}")),
            };
            (Some(rec), pop)
        } else {
            let pop_name = new_popup_name.unwrap_or("Мои статы");
            match cfg.get_popup_by_name(pop_name) {
                Ok(Some(rec)) => {
                    let pop: ImportedPopup = match serde_json::from_str(&rec.layout_json) {
                        Ok(p) => p,
                        Err(e) => return err_json(format!("parse popup layout failed: {e}")),
                    };
                    (Some(rec), pop)
                }
                Ok(None) => (None, new_empty_custom_popup(pop_name)),
                Err(e) => return err_json(format!("get_popup_by_name failed: {e}")),
            }
        };

        let mut reg = default_registry();
        if existing_rec.is_some() {
            let bundle = compile_h2n_popup(&popup);
            reg.merge_from(&bundle.registry);
        }
        let reg = match build_registry_with_store(reg, &cfg, None) {
            Ok(r) => r,
            Err(e) => return err_json(e),
        };

        let Some(canonical_id) = resolve_stat_id_in_registry(&reg, &raw_stat_id) else {
            return err_json(format!("unknown stat '{raw_stat_id}'"));
        };
        let default_metric = default_metric_for_stat(&reg, &canonical_id);
        let metric_opt: Option<String> = req
            .get("metric")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| default_metric.map(String::from));

        let custom_name = cfg
            .get_custom_stat(&canonical_id)
            .ok()
            .flatten()
            .map(|r| r.name);
        let label = req
            .get("label")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or(custom_name)
            .unwrap_or_else(|| canonical_id.clone());

        let (out_page_id, out_page_title, row, already_present) = match apply_stat_to_popup(
            &mut popup,
            existing_rec.is_none(),
            page_id,
            new_page_title,
            &canonical_id,
            &label,
            metric_opt.as_deref(),
            &reg,
        ) {
            Ok(res) => res,
            Err(e) => return err_json(e),
        };
        let layout_json = match serde_json::to_string(&popup) {
            Ok(s) => s,
            Err(e) => return err_json(format!("serialize popup layout failed: {e}")),
        };

        let saved_rec = if let Some(old_rec) = existing_rec.take() {
            let next_source = if old_rec.source == "starter" {
                "custom"
            } else {
                old_rec.source.as_str()
            };
            match cfg.update_popup_by_id(
                old_rec.popup_id,
                &popup.name,
                next_source,
                &layout_json,
                &old_rec.theme_json,
            ) {
                Ok(Some(r)) => r,
                Ok(None) => return err_json("failed updating popup"),
                Err(e) => return err_json(format!("update_popup_by_id failed: {e}")),
            }
        } else {
            match cfg.create_popup(&popup.name, "custom", &layout_json, "{}") {
                Ok(r) => r,
                Err(e) => return err_json(format!("create_popup failed: {e}")),
            }
        };

        ok_value(serde_json::json!({
            "ok": true,
            "popup_id": saved_rec.popup_id,
            "popup_name": saved_rec.name,
            "page_id": out_page_id,
            "page_title": out_page_title,
            "row": row,
            "stat_id": canonical_id,
            "already_present": already_present,
        }))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_delete_popup_json(req_json: *const c_char) -> *mut c_char {
    ffi_guard_json("pd_delete_popup_json", || {
        let Some(raw) = cstr_to_str(req_json) else {
            return err_json("pd_delete_popup_json: req_json is null");
        };
        let req: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => return err_json(format!("invalid delete_popup JSON: {e}")),
        };
        let cfg_path = resolve_config_path_opt(Some(&req));
        let pid_opt = req.get("popup_id").and_then(|v| v.as_i64());
        let name_opt = req
            .get("name")
            .or_else(|| req.get("popup_name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if pid_opt.is_none() && name_opt.is_none() {
            return err_json("pd_delete_popup_json: provide popup_id or name");
        }
        if !cfg_path.is_file() {
            return ok_value(serde_json::json!({
                "ok": true,
                "deleted": false,
                "popup_id": pid_opt,
            }));
        }
        let mut cfg = match GlobalConfigStore::open_or_create(&cfg_path) {
            Ok(c) => c,
            Err(e) => return err_json(format!("open_or_create config failed: {e}")),
        };
        let pid = if let Some(pid) = pid_opt {
            pid
        } else if let Some(name) = name_opt {
            match cfg.get_popup_by_name(name) {
                Ok(Some(rec)) => rec.popup_id,
                Ok(None) => {
                    return ok_value(serde_json::json!({
                        "ok": true,
                        "deleted": false,
                        "popup_id": Value::Null,
                    }));
                }
                Err(e) => return err_json(format!("get_popup_by_name failed: {e}")),
            }
        } else {
            unreachable!()
        };

        let deleted = match cfg.delete_popup(pid) {
            Ok(d) => d,
            Err(e) => return err_json(format!("delete_popup failed: {e}")),
        };
        ok_value(serde_json::json!({
            "ok": true,
            "deleted": deleted,
            "popup_id": pid,
        }))
    })
}

/// Lists global aliases stored in `config.sqlite` without needing an open `.pddb`.
#[unsafe(no_mangle)]
pub extern "C" fn pd_list_aliases_json(req_json: *const c_char) -> *mut c_char {
    ffi_guard_json("pd_list_aliases_json", || {
        let req = match parse_optional_json_req(req_json, "pd_list_aliases_json") {
            Ok(v) => v,
            Err(e) => return err_json(e),
        };
        let cfg_path = resolve_config_path_opt(Some(&req));
        let cfg_opt = match GlobalConfigStore::open_readonly_if_exists(&cfg_path) {
            Ok(c) => c,
            Err(e) => return err_json(format!("open_readonly config failed: {e}")),
        };
        let Some(cfg) = cfg_opt else {
            return ok_value(serde_json::json!({ "ok": true, "count": 0, "aliases": [] }));
        };
        let recs = match cfg.list_aliases() {
            Ok(r) => r,
            Err(e) => return err_json(format!("list_aliases failed: {e}")),
        };
        let aliases: Vec<Value> = recs
            .into_iter()
            .map(|rec| {
                let members: Value = serde_json::from_str(&rec.members_json)
                    .unwrap_or_else(|_| Value::Array(Vec::new()));
                serde_json::json!({
                    "alias_id": rec.alias_id,
                    "name": strip_nul(&rec.name),
                    "members": members,
                    "created_at": rec.created_at,
                })
            })
            .collect();
        ok_value(serde_json::json!({
            "ok": true,
            "count": aliases.len(),
            "aliases": aliases,
        }))
    })
}

/// Resolves an alias (`alias_name` or `alias_id`, checking `config.sqlite` first and falling back
/// to legacy DB-local aliases) into matching `player_id`s on an open `.pddb`.
#[unsafe(no_mangle)]
pub extern "C" fn pd_resolve_alias_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
) -> *mut c_char {
    ffi_guard_json("pd_resolve_alias_json", || {
        let db_guard = match read_db(db, "pd_resolve_alias_json") {
            Ok(g) => g,
            Err(e) => return err_json(e),
        };
        let req = match parse_optional_json_req(req_json, "pd_resolve_alias_json") {
            Ok(v) => v,
            Err(e) => return err_json(e),
        };
        let alias_name = req
            .get("alias_name")
            .or_else(|| req.get("name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let alias_id = req.get("alias_id").and_then(|v| v.as_i64());
        if alias_name.is_none() && alias_id.is_none() {
            return err_json("pd_resolve_alias_json: provide alias_name or alias_id");
        }
        let (rec, source) = match lookup_alias_global_or_db(&db_guard, &req, alias_name, alias_id) {
            Ok(Some(found)) => found,
            Ok(None) => {
                return err_json(if let Some(n) = alias_name {
                    format!("alias not found: '{n}'")
                } else {
                    format!("alias not found: id={}", alias_id.unwrap_or_default())
                });
            }
            Err(e) => return err_json(e),
        };
        let subject = match Subject::from_alias_record(&db_guard, &rec) {
            Ok(s) => s,
            Err(e) => return err_json(format!("resolve alias members failed: {e}")),
        };
        let raw_members: Value =
            serde_json::from_str(&rec.members_json).unwrap_or_else(|_| Value::Array(Vec::new()));
        let mut resolved_members = Vec::new();
        let mut player_ids_set = std::collections::BTreeSet::new();
        if let Subject::Alias { members, .. } = subject {
            for m in members {
                player_ids_set.insert(m.player_id);
                let (room_id, room_str, pname) = match db_guard.player_name(m.player_id) {
                    Some((r, n)) => (Some(r as u8), Some(r.as_str()), Some(n)),
                    None => (None, None, None),
                };
                resolved_members.push(serde_json::json!({
                    "player_id": m.player_id,
                    "room_id": room_id,
                    "room": room_str,
                    "name": pname,
                    "min_timestamp_utc": m.min_timestamp_utc,
                    "max_timestamp_utc": m.max_timestamp_utc,
                }));
            }
        }
        let player_ids: Vec<u64> = player_ids_set.into_iter().collect();
        ok_value(serde_json::json!({
            "ok": true,
            "alias_id": rec.alias_id,
            "name": strip_nul(&rec.name),
            "source": source,
            "members": raw_members,
            "resolved_members": resolved_members,
            "player_ids": player_ids,
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pd_model::{canonicalize_and_verify, BoardSet, HoleCards, RawEvent, RawParsedHand, RawSeat};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("pd_ffi_{tag}_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_sample_db(db_path: &Path) -> u64 {
        let mut db = Database::open_or_create(db_path).unwrap();
        let bb = 10_000i64;
        let mk = |id: &str| {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(
                0,
                &[
                    Card::parse("7c").unwrap(),
                    Card::parse("6d").unwrap(),
                    Card::parse("2s").unwrap(),
                ],
            );
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: id.into(),
                tournament_id: None,
                table_name: "FfiTable".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_700_000_000,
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
                buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "FfiHero".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ah Kh"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "FfiVillain".into(),
                        starting_stack: 100 * bb,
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
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::Raise,
                        amount: 25_000,
                        is_raise_to: true,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 500,
                        synthesized: false,
                    },
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 15_000),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Bet, 25_000),
                    RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 25_000),
                    RawEvent::simple(1, Street::Flop, ActionKind::Collect, 50_000),
                ],
                boards: bs,
                raw_text: format!("PokerStars Hand #{id}"),
            };
            canonicalize_and_verify(raw, 0, 0).unwrap()
        };
        db.ingest_hands("ffi_seed", vec![mk("h1"), mk("h2")], vec![])
            .unwrap();
        db.resolve_player_id(Room::PokerStars, "FfiHero")
            .unwrap()
            .expect("FfiHero missing")
    }

    unsafe fn take_json(ptr: *mut c_char) -> Value {
        assert!(!ptr.is_null());
        let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
        pd_free_string(ptr);
        serde_json::from_str(&s).unwrap()
    }

    extern "C" fn count_cb(
        items: *const PdPlayerHandBatchItem,
        count: usize,
        user_data: *mut c_void,
    ) -> i32 {
        let acc = unsafe { &mut *(user_data as *mut (usize, u64)) };
        let slice = unsafe { std::slice::from_raw_parts(items, count) };
        for it in slice {
            acc.0 += 1;
            let hand = unsafe { &*it.hand };
            acc.1 += hand.event_count as u64;
        }
        0
    }

    #[test]
    fn ffi_roundtrip_db_stats_inspect_research_and_zero_copy_batch_iter() {
        let dir = temp_dir("roundtrip");
        let db_path = dir.join("db.pddb");
        let _hero = seed_sample_db(&db_path);

        let path_c = CString::new(db_path.to_string_lossy().as_ref()).unwrap();
        let db_ptr = pd_open_db(path_c.as_ptr(), 0);
        assert!(!db_ptr.is_null());

        unsafe {
            let sizes = take_json(pd_struct_sizes_json());
            assert_eq!(sizes["hand_rec"], 136);
            assert_eq!(sizes["player_hand_rec"], 96);
            assert_eq!(sizes["event_v2_rec"], 96);

            let sum = take_json(pd_db_summary_json(db_ptr));
            assert_eq!(sum["ok"], true);
            assert_eq!(sum["summary"]["total_hands"], 2);

            let pl = take_json(pd_list_players_json(db_ptr, -1, ptr::null(), 50, 0));
            assert_eq!(pl["count"], 2);
            let hero_id = pl["players"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["name"] == "FfiHero")
                .unwrap()["player_id"]
                .as_u64()
                .unwrap();

            // Zero-copy batch iterator
            let mut acc = (0usize, 0u64);
            let visited = pd_iter_player_hands(
                db_ptr,
                hero_id,
                16,
                Some(count_cb),
                (&mut acc as *mut (usize, u64)).cast(),
            );
            assert_eq!(visited, 2);
            assert_eq!(acc.0, 2);
            assert!(acc.1 >= 18);

            // Eval stats
            let req = CString::new(
                serde_json::json!({
                    "player_id": hero_id,
                    "stat_ids": ["HANDS", "VPIP", "CBET_FLOP"],
                })
                .to_string(),
            )
            .unwrap();
            let st = take_json(pd_eval_stats_json(db_ptr, req.as_ptr()));
            assert_eq!(st["ok"], true);
            assert_eq!(st["stats"]["VPIP"]["actions"], 2);
            assert_eq!(st["stats"]["CBET_FLOP"]["actions"], 2);

            // Inspect cell
            let ireq = CString::new(
                serde_json::json!({
                    "player_id": hero_id,
                    "stat_id": "CBET_FLOP",
                    "include_hands": true,
                })
                .to_string(),
            )
            .unwrap();
            let insp = take_json(pd_inspect_cell_json(db_ptr, ireq.as_ptr()));
            assert_eq!(insp["ok"], true);
            assert_eq!(insp["drilldown"]["total_count"], 2);

            // Get hand
            let hand = take_json(pd_get_hand_json(db_ptr, 1));
            assert_eq!(hand["ok"], true);
            assert_eq!(hand["hand"]["raw_text"], "PokerStars Hand #h1");

            // Save & list research runs
            let t = CString::new("FFI Smoke Run").unwrap();
            let k = CString::new("table").unwrap();
            let sp = CString::new("test.py").unwrap();
            let sh = CString::new("deadbeef").unwrap();
            let pm = CString::new("{}").unwrap();
            let pl_j = CString::new(r#"{"rows":[{"label":"CBet","pct":100.0}]}"#).unwrap();
            let saved = take_json(pd_save_research_run_json(
                db_ptr,
                t.as_ptr(),
                k.as_ptr(),
                sp.as_ptr(),
                sh.as_ptr(),
                pm.as_ptr(),
                pl_j.as_ptr(),
            ));
            assert_eq!(saved["ok"], true);

            let listed = take_json(pd_list_research_runs_json(db_ptr, ptr::null(), 10, 0));
            assert_eq!(listed["count"], 1);

            // Ephemeral whole-hand iterator (`pd_iter_hands`) with game_type & min_players filters
            extern "C" fn count_whole_hands(
                items: *const PdHandBatchItem,
                count: usize,
                ud: *mut c_void,
            ) -> i32 {
                let acc = unsafe { &mut *(ud as *mut (usize, usize, usize)) };
                for i in 0..count {
                    let it = unsafe { &*items.add(i) };
                    let h = unsafe { &*it.hand };
                    acc.0 += 1;
                    acc.1 += it.player_count as usize;
                    acc.2 += it.event_count as usize;
                    assert_eq!(it.player_count as u8, h.n_players);
                }
                0
            }
            let mut whole_acc: (usize, usize, usize) = (0, 0, 0);
            // Fixture hands are 2-max HU: min_players=3 must strictly exclude them!
            let n_nlh_3max = pd_iter_hands(
                db_ptr,
                0, // NLH
                3, // 3-max+ (excludes HU)
                16,
                Some(count_whole_hands),
                (&mut whole_acc as *mut (usize, usize, usize)).cast(),
            );
            assert_eq!(n_nlh_3max, 0);

        let n_nlh_2max = pd_iter_hands(
            db_ptr,
            0, // NLH
            2, // 2+ players
            16,
            Some(count_whole_hands),
            (&mut whole_acc as *mut (usize, usize, usize)).cast(),
        );
        assert_eq!(n_nlh_2max, 2);
        assert_eq!(whole_acc.0, 2);
        assert_eq!(whole_acc.1, 4);
        assert!(whole_acc.2 > 0);
        let n_plo = pd_iter_hands(db_ptr, 1, 0, 16, Some(count_whole_hands), (&mut whole_acc as *mut (usize, usize, usize)).cast());
        assert_eq!(n_plo, 0);

        // Filtered whole-hand v2 iterator (`pd_iter_hands_filtered`) via CSR player_id filter
        extern "C" fn count_whole_v2_hands(
            items: *const PdHandBatchItemV2,
            count: usize,
            ud: *mut c_void,
        ) -> i32 {
            let acc = unsafe { &mut *(ud as *mut (usize, usize, Vec<u64>)) };
            for i in 0..count {
                let it = unsafe { &*items.add(i) };
                let h = unsafe { &*it.hand };
                acc.0 += 1;
                acc.1 += it.player_count as usize;
                assert_eq!(it.player_count as u8, h.n_players);
                assert!(it.event_count > 0);
                acc.2.push(it.room_hand_id_num);
            }
            0
        }
        let mut v2_hero: (usize, usize, Vec<u64>) = (0, 0, Vec::new());
        let n_hero_v2 = pd_iter_hands_filtered(
            db_ptr,
            hero_id,
            0,
            2,
            16,
            Some(count_whole_v2_hands),
            (&mut v2_hero as *mut (usize, usize, Vec<u64>)).cast(),
        );
        assert_eq!(n_hero_v2, 2);
        assert_eq!(v2_hero.0, 2);
        assert_eq!(v2_hero.1, 4);
        assert_eq!(v2_hero.2.len(), 2);

        let mut v2_miss: (usize, usize, Vec<u64>) = (0, 0, Vec::new());
        let n_miss_v2 = pd_iter_hands_filtered(
            db_ptr,
            999_999_999,
            -1,
            0,
            16,
            Some(count_whole_v2_hands),
            (&mut v2_miss as *mut (usize, usize, Vec<u64>)).cast(),
        );
        assert_eq!(n_miss_v2, 0);
        assert_eq!(v2_miss.0, 0);

        let mut v2_all: (usize, usize, Vec<u64>) = (0, 0, Vec::new());
        let n_all_v2 = pd_iter_hands_filtered(
            db_ptr,
            0,
            -1,
            3,
            16,
            Some(count_whole_v2_hands),
            (&mut v2_all as *mut (usize, usize, Vec<u64>)).cast(),
        );
        assert_eq!(n_all_v2, 0);

            // Custom stats in GlobalConfigStore read-only via FFI `config_path`
            let custom_cfg_path = dir.join("ffi_custom_config.sqlite");
            {
                let mut cfg = GlobalConfigStore::open_or_create(&custom_cfg_path).unwrap();
                cfg.upsert_custom_stat(
                    "FFI_CUSTOM_CBET",
                    "FFI Custom Flop CBet",
                    "Custom",
                    &serde_json::json!({
                        "kind": "plain",
                        "plain": {
                            "scope": "Flop",
                            "is_pfa": true,
                            "line_dsl": "pre:H.r -> pre:O1.c",
                            "line_anchor": "Suffix",
                            "action_kinds": ["bet"]
                        }
                    })
                    .to_string(),
                )
                .unwrap();
                cfg.upsert_custom_stat(
                    "FFI_CUSTOM_EXPR",
                    "FFI Custom CBet Expr",
                    "Custom",
                    &serde_json::json!({
                        "kind": "expression",
                        "expression": { "formula": "Value(FFI_CUSTOM_CBET) / 2" }
                    })
                    .to_string(),
                )
                .unwrap();
            }

            let c_eval_req = CString::new(
                serde_json::json!({
                    "player_id": hero_id,
                    "config_path": custom_cfg_path.display().to_string(),
                    "stat_ids": ["FFI_CUSTOM_CBET", "FFI_CUSTOM_EXPR"],
                })
                .to_string(),
            )
            .unwrap();
            let c_eval = take_json(pd_eval_stats_json(db_ptr, c_eval_req.as_ptr()));
            assert_eq!(c_eval["ok"], true, "ffi custom eval failed: {c_eval}");
            assert_eq!(c_eval["stats"]["FFI_CUSTOM_CBET"]["actions"], 2);
            assert_eq!(c_eval["stats"]["FFI_CUSTOM_CBET"]["opps"], 2);
            assert!((c_eval["stats"]["FFI_CUSTOM_EXPR"]["value"].as_f64().unwrap() - 50.0).abs() < 1e-6);

            let c_insp_req = CString::new(
                serde_json::json!({
                    "player_id": hero_id,
                    "config_path": custom_cfg_path.display().to_string(),
                    "stat_id": "FFI_CUSTOM_CBET",
                    "include_hands": true,
                })
                .to_string(),
            )
            .unwrap();
            let c_insp = take_json(pd_inspect_cell_json(db_ptr, c_insp_req.as_ptr()));
            assert_eq!(c_insp["ok"], true, "ffi custom inspect failed: {c_insp}");
            assert_eq!(c_insp["drilldown"]["total_count"], 2);
        }

        pd_close_db(db_ptr);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffi_offline_custom_stats_preview_and_popup_crud_roundtrip() {
        let dir = temp_dir("offline_crud");
        let db_path = dir.join("db.pddb");
        let cfg_path = dir.join("config.sqlite");
        let hero_id = seed_sample_db(&db_path);

        let c_db = CString::new(db_path.display().to_string()).unwrap();
        let db_ptr = pd_open_db(c_db.as_ptr(), 1);
        assert!(!db_ptr.is_null());

        let req_str = |v: Value| CString::new(v.to_string()).unwrap();
        let cfg_s = cfg_path.display().to_string();

        unsafe {
            // 1. Catalog before any custom stat: ONLY the canonical built-in stats (`CORE_BUILTIN_STAT_IDS`, zero legacy overlaps/slop)
            let cat0 = take_json(pd_stats_catalog_json(
                req_str(serde_json::json!({ "config_path": cfg_s })).as_ptr(),
            ));
            assert_eq!(cat0["ok"], true, "catalog failed: {cat0}");
            assert_eq!(cat0["numeric_fields"].as_array().unwrap().len(), 82);
            let cat0_stats = cat0["stats"].as_array().unwrap();
            assert_eq!(
                cat0_stats.len(),
                CORE_BUILTIN_STAT_IDS.len(),
                "expected {} canonical core stats, got {}",
                CORE_BUILTIN_STAT_IDS.len(),
                cat0_stats.len()
            );
            for expected in [
                "VPIP",
                "RFI_MP",
                "RFI_HU",
                "PROBE_RIVER",
                "FLOAT_RIVER",
                "COLD_CALL",
                "AFQ",
                "OPEN_SHOVE",
                "LIMP_FOLD",
                "LIMP_CALL",
                "LIMP_RAISE",
            ] {
                assert!(
                    cat0_stats.iter().any(|s| s["id"] == expected),
                    "{expected} expected in pd_stats_catalog_json"
                );
            }
            for removed in ["DONK_TURN", "RFI_UTG+2", "RFI_EP", "STEAL", "WTSD_ALL_FLOPS", "WSD_ALL"] {
                assert!(
                    !cat0_stats.iter().any(|s| s["id"] == removed),
                    "{removed} must NOT appear in pd_stats_catalog_json"
                );
            }

            // 2. Preview plain stat (all-in OR-union works + sample hands)
            let prev = take_json(pd_preview_stat_json(
                db_ptr,
                req_str(serde_json::json!({
                    "config_path": cfg_s,
                    "player_id": hero_id,
                    "mode": "plain",
                    "plain": {
                        "id": "PREV_CBET",
                        "scope": "Flop",
                        "is_pfa": true,
                        "line_dsl": "pre:H.r -> pre:O1.c",
                        "line_anchor": "Suffix",
                        "action_kinds": ["bet"]
                    },
                    "sample_limit": 5
                }))
                .as_ptr(),
            ));
            assert_eq!(prev["ok"], true, "preview failed: {prev}");
            assert_eq!(prev["stat"]["actions"], 2);
            assert_eq!(prev["stat"]["opps"], 2);
            assert_eq!(prev["action_total"], 2);
            assert_eq!(prev["action_hands"].as_array().unwrap().len(), 2);

            // 3. Invalid custom stat MUST fail without creating config.sqlite
            let bad_save = take_json(pd_save_custom_stat_json(
                req_str(serde_json::json!({
                    "config_path": cfg_s,
                    "stat_id": "BAD_EXPR",
                    "kind": "expression",
                    "expression": { "formula": "UnknownStat(DOES_NOT_EXIST" }
                }))
                .as_ptr(),
            ));
            assert_eq!(bad_save["ok"], false);
            assert!(!cfg_path.exists(), "invalid save must not write config.sqlite");

            // 4. Save valid custom plain + expression stats & verify catalog + list + eval
            let saved_plain = take_json(pd_save_custom_stat_json(
                req_str(serde_json::json!({
                    "config_path": cfg_s,
                    "stat_id": "OFFLINE_CBET",
                    "name": "Offline Flop CBet",
                    "group": "Postflop",
                    "kind": "plain",
                    "plain": {
                        "scope": "Flop",
                        "is_pfa": true,
                        "line_dsl": "pre:H.r -> pre:O1.c",
                        "line_anchor": "Suffix",
                        "action_kinds": ["bet"]
                    }
                }))
                .as_ptr(),
            ));
            assert_eq!(saved_plain["ok"], true, "save plain failed: {saved_plain}");
            assert_eq!(saved_plain["stat"]["stat_id"], "OFFLINE_CBET");

            let saved_expr = take_json(pd_save_custom_stat_json(
                req_str(serde_json::json!({
                    "config_path": cfg_s,
                    "stat_id": "OFFLINE_HALF_CBET",
                    "name": "Half CBet",
                    "kind": "expression",
                    "expression": { "formula": "Value(OFFLINE_CBET) / 2" }
                }))
                .as_ptr(),
            ));
            assert_eq!(saved_expr["ok"], true, "save expr failed: {saved_expr}");

            let list_c = take_json(pd_list_custom_stats_json(
                req_str(serde_json::json!({ "config_path": cfg_s })).as_ptr(),
            ));
            assert_eq!(list_c["stats"].as_array().unwrap().len(), 2);

            let eval_res = take_json(pd_eval_stats_json(
                db_ptr,
                req_str(serde_json::json!({
                    "config_path": cfg_s,
                    "player_id": hero_id,
                    "stat_ids": ["vpip", "OFFLINE_CBET", "OFFLINE_HALF_CBET"]
                }))
                .as_ptr(),
            ));
            assert_eq!(eval_res["ok"], true, "eval failed: {eval_res}");
            assert!(eval_res["stats"]["vpip"]["opps"].as_u64().unwrap() >= 2);
            assert!((eval_res["stats"]["OFFLINE_HALF_CBET"]["value"].as_f64().unwrap() - 50.0).abs() < 1e-6);

            // 5. Add stat to new popup + add another stat + overwrite conflict/update + get + list
            let added1 = take_json(pd_add_stat_to_popup_json(
                req_str(serde_json::json!({
                    "config_path": cfg_s,
                    "stat_id": "offline_cbet",
                    "new_popup_name": "Agent Offline Popup",
                    "new_page_title": "Flop",
                    "label": "Custom Flop CBet"
                }))
                .as_ptr(),
            ));
            assert_eq!(added1["ok"], true, "add_stat 1 failed: {added1}");
            assert_eq!(added1["stat_id"], "OFFLINE_CBET");
            assert_eq!(added1["already_present"], false);
            let pid = added1["popup_id"].as_i64().unwrap();

            let added_dup = take_json(pd_add_stat_to_popup_json(
                req_str(serde_json::json!({
                    "config_path": cfg_s,
                    "popup_id": pid,
                    "stat_id": "OFFLINE_CBET",
                    "page_id": added1["page_id"],
                    "label": "Custom Flop CBet Renamed"
                }))
                .as_ptr(),
            ));
            assert_eq!(added_dup["ok"], true);
            assert_eq!(added_dup["already_present"], true);

            let pops = take_json(pd_list_popups_json(
                req_str(serde_json::json!({ "config_path": cfg_s })).as_ptr(),
            ));
            assert_eq!(pops["popups"].as_array().unwrap().len(), 1);
            assert_eq!(pops["popups"][0]["popup_id"], pid);

            let got = take_json(pd_get_popup_json(
                req_str(serde_json::json!({ "config_path": cfg_s, "popup_id": pid })).as_ptr(),
            ));
            assert_eq!(got["ok"], true, "get_popup failed: {got}");
            assert_eq!(got["popup"]["name"], "Agent Offline Popup");

            // Conflict when saving duplicate name without overwrite
            let conflict = take_json(pd_save_popup_json(
                req_str(serde_json::json!({
                    "config_path": cfg_s,
                    "popup": got["popup"]["layout"]
                }))
                .as_ptr(),
            ));
            assert_eq!(conflict["ok"], false);

            // Save by popup_id updates cleanly
            let updated = take_json(pd_save_popup_json(
                req_str(serde_json::json!({
                    "config_path": cfg_s,
                    "popup_id": pid,
                    "name": "Agent Offline Popup v2",
                    "popup": got["popup"]["layout"]
                }))
                .as_ptr(),
            ));
            assert_eq!(updated["ok"], true, "save update failed: {updated}");
            assert_eq!(updated["name"], "Agent Offline Popup v2");

            // 6. Delete popup and custom stat
            let del_p = take_json(pd_delete_popup_json(
                req_str(serde_json::json!({ "config_path": cfg_s, "popup_id": pid })).as_ptr(),
            ));
            assert_eq!(del_p["ok"], true);
            assert_eq!(del_p["deleted"], true);

            let del_s = take_json(pd_delete_custom_stat_json(
                req_str(serde_json::json!({ "config_path": cfg_s, "stat_id": "OFFLINE_CBET" })).as_ptr(),
            ));
            assert_eq!(del_s["ok"], true);
            assert_eq!(del_s["deleted"], true);
        }

        pd_close_db(db_ptr);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave4_ffi_cancel_token_rwlock_concurrency_and_panic_guard() {
        let dir = temp_dir("wave4_ffi");
        let db_path = dir.join("db.pddb");
        let hero_id = seed_sample_db(&db_path);

        let c_db = CString::new(db_path.display().to_string()).unwrap();
        let db_ptr = pd_open_db(c_db.as_ptr(), 0);
        assert!(!db_ptr.is_null());

        unsafe {
            let tok = pd_cancel_token_new();
            assert!(!tok.is_null());
            assert_eq!(pd_cancel_token_is_cancelled(tok), 0);
            pd_cancel_token_cancel(tok);
            assert_eq!(pd_cancel_token_is_cancelled(tok), 1);

            let eval_req = CString::new(
                serde_json::json!({
                    "player_id": hero_id,
                    "stat_ids": ["HANDS", "VPIP"],
                })
                .to_string(),
            )
            .unwrap();
            let eval_cancelled = take_json(pd_eval_stats_cancellable_json(
                db_ptr,
                eval_req.as_ptr(),
                tok,
            ));
            assert_eq!(eval_cancelled["ok"], false, "expected cancel error: {eval_cancelled}");
            assert!(
                eval_cancelled["error"]
                    .as_str()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains("cancel"),
                "unexpected eval cancel error: {eval_cancelled}"
            );

            let imp_dir = CString::new(dir.display().to_string()).unwrap();
            let imp_cancelled = take_json(pd_import_path_cancellable_json(
                db_ptr,
                imp_dir.as_ptr(),
                0,
                1,
                tok,
            ));
            assert_eq!(imp_cancelled["ok"], false, "expected import cancel error: {imp_cancelled}");
            assert!(
                imp_cancelled["error"]
                    .as_str()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains("cancel"),
                "unexpected import cancel error: {imp_cancelled}"
            );

            pd_cancel_token_free(tok);

            let db_addr = db_ptr as usize;
            let mut handles = Vec::new();
            for _ in 0..4 {
                handles.push(std::thread::spawn(move || {
                    let h = db_addr as *mut PdDbHandle;
                    let req = CString::new(
                        serde_json::json!({
                            "player_id": hero_id,
                            "stat_ids": ["HANDS", "VPIP"],
                        })
                        .to_string(),
                    )
                    .unwrap();
                    for _ in 0..5 {
                        let sum = take_json(pd_db_summary_json(h));
                        assert_eq!(sum["ok"], true, "concurrent summary failed: {sum}");
                        let ev = take_json(pd_eval_stats_json(h, req.as_ptr()));
                        assert_eq!(ev["ok"], true, "concurrent eval failed: {ev}");
                    }
                }));
            }
            for jh in handles {
                jh.join().expect("reader thread must finish cleanly");
            }

            let panic_json = take_json(ffi_guard_json("test_panic", || -> *mut c_char {
                panic!("synthetic boom");
            }));
            assert_eq!(panic_json["ok"], false);
            assert!(
                panic_json["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("synthetic boom"),
                "unexpected panic guard json: {panic_json}"
            );

            let bad_utf8: [u8; 3] = [0xff, 0xfe, 0x00];
            let bad_ptr = bad_utf8.as_ptr() as *const c_char;
            let coseat_det = CString::new("coseat").unwrap();
            for (label, resp) in [
                ("catalog", take_json(pd_stats_catalog_json(bad_ptr))),
                ("eval_stats", take_json(pd_eval_stats_json(db_ptr, bad_ptr))),
                ("run_antifraud", take_json(pd_run_antifraud_json(db_ptr, bad_ptr))),
                (
                    "portrait",
                    take_json(pd_player_portrait_json(db_ptr, hero_id, bad_ptr)),
                ),
                (
                    "compare_players",
                    take_json(pd_compare_players_json(db_ptr, hero_id, hero_id, bad_ptr)),
                ),
                (
                    "detect_behavioral",
                    take_json(pd_detect_behavioral_json(db_ptr, coseat_det.as_ptr(), bad_ptr)),
                ),
            ] {
                assert_eq!(resp["ok"], false, "{label} should fail on non-UTF-8 C string: {resp}");
                assert!(
                    resp["error"].as_str().unwrap_or("").contains("UTF-8"),
                    "{label} expected UTF-8 error message, got: {resp}"
                );
            }
        }

        pd_close_db(db_ptr);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_optional_query_rejects_unknown_fields() {
        let bad = parse_optional_query(&serde_json::json!({
            "query": { "game_type": 0 }
        }));
        let err = bad.expect_err("unknown query field 'game_type' must be rejected");
        assert!(
            err.contains("game_type") && err.contains("allowed keys"),
            "unexpected parse_optional_query error: {err}"
        );

        let ok = parse_optional_query(&serde_json::json!({
            "query": { "game_types": ["Nlh"] }
        }))
        .expect("valid game_types query must parse");
        assert_eq!(ok.game_types, vec![GameType::Nlh]);
    }

    #[test]
    fn ffi_global_alias_resolution_list_and_legacy_fallback() {
        let dir = temp_dir("global_alias");
        let db_path = dir.join("db.pddb");
        let cfg_path = dir.join("config.sqlite");
        let hero_id = seed_sample_db(&db_path);

        // Save portable alias ONLY in GlobalConfigStore (nothing in meta.sqlite::aliases).
        let global_id = {
            let mut cfg = GlobalConfigStore::open_or_create(&cfg_path).unwrap();
            let members = serde_json::json!([{
                "room_id": Room::PokerStars as u8,
                "room": Room::PokerStars.as_str(),
                "name": "FfiHero",
                "player_name": "FfiHero"
            }])
            .to_string();
            cfg.upsert_alias("Global Hero Alias", &members).unwrap().alias_id
        };

        let c_db = CString::new(db_path.display().to_string()).unwrap();
        let db_ptr = pd_open_db(c_db.as_ptr(), 1);
        assert!(!db_ptr.is_null());
        let cfg_s = cfg_path.display().to_string();
        let req_str = |v: Value| CString::new(v.to_string()).unwrap();

        unsafe {
            let listed = take_json(pd_list_aliases_json(
                req_str(serde_json::json!({ "config_path": cfg_s })).as_ptr(),
            ));
            assert_eq!(listed["ok"], true, "list aliases failed: {listed}");
            assert_eq!(listed["count"], 1);
            assert_eq!(listed["aliases"][0]["alias_id"], global_id);
            assert_eq!(listed["aliases"][0]["name"], "Global Hero Alias");

            let resolved = take_json(pd_resolve_alias_json(
                db_ptr,
                req_str(serde_json::json!({
                    "config_path": cfg_s,
                    "alias_name": "global hero alias"
                }))
                .as_ptr(),
            ));
            assert_eq!(resolved["ok"], true, "resolve alias failed: {resolved}");
            assert_eq!(resolved["source"], "global");
            assert_eq!(resolved["player_ids"], serde_json::json!([hero_id]));

            let by_pid = take_json(pd_eval_stats_json(
                db_ptr,
                req_str(serde_json::json!({
                    "player_id": hero_id,
                    "stat_ids": ["HANDS", "VPIP"]
                }))
                .as_ptr(),
            ));
            assert_eq!(by_pid["ok"], true);

            for (label, eval_req) in [
                (
                    "alias_name",
                    serde_json::json!({
                        "config_path": cfg_s,
                        "alias_name": "global hero alias",
                        "stat_ids": ["HANDS", "VPIP"]
                    }),
                ),
                (
                    "alias_id",
                    serde_json::json!({
                        "config_path": cfg_s,
                        "alias_id": global_id,
                        "stat_ids": ["HANDS", "VPIP"]
                    }),
                ),
                (
                    "subject_alias",
                    serde_json::json!({
                        "config_path": cfg_s,
                        "subject": { "kind": "alias", "alias_id": global_id },
                        "stat_ids": ["HANDS", "VPIP"]
                    }),
                ),
            ] {
                let got = take_json(pd_eval_stats_json(db_ptr, req_str(eval_req).as_ptr()));
                assert_eq!(got["ok"], true, "{label} eval failed: {got}");
                assert_eq!(got["stats"]["HANDS"]["value"], by_pid["stats"]["HANDS"]["value"]);
                assert_eq!(got["stats"]["VPIP"]["actions"], by_pid["stats"]["VPIP"]["actions"]);
            }

            let insp = take_json(pd_inspect_cell_json(
                db_ptr,
                req_str(serde_json::json!({
                    "config_path": cfg_s,
                    "alias_name": "Global Hero Alias",
                    "stat_id": "VPIP",
                    "include_hands": true
                }))
                .as_ptr(),
            ));
            assert_eq!(insp["ok"], true, "inspect_cell alias_name failed: {insp}");
            assert_eq!(insp["distribution"]["stat"]["actions"], by_pid["stats"]["VPIP"]["actions"]);
            assert_eq!(insp["drilldown"]["total_count"], by_pid["stats"]["VPIP"]["actions"]);

            let prev = take_json(pd_preview_stat_json(
                db_ptr,
                req_str(serde_json::json!({
                    "config_path": cfg_s,
                    "alias_name": "Global Hero Alias",
                    "mode": "plain",
                    "plain": {
                        "scope": "Preflop",
                        "action_kinds": ["raise"]
                    }
                }))
                .as_ptr(),
            ));
            assert_eq!(prev["ok"], true, "preview_stat alias_name failed: {prev}");
            assert_eq!(prev["stat"]["opps"], 2);
        }
        pd_close_db(db_ptr);

        // Also verify DB-local legacy alias fallback in meta.sqlite still works cleanly.
        {
            let mut db = Database::open_or_create(&db_path).unwrap();
            db.create_alias("Legacy Local Alias", &serde_json::json!([hero_id]).to_string())
                .unwrap();
        }
        let db_ptr2 = pd_open_db(c_db.as_ptr(), 1);
        assert!(!db_ptr2.is_null());
        unsafe {
            let legacy_res = take_json(pd_resolve_alias_json(
                db_ptr2,
                req_str(serde_json::json!({
                    "config_path": cfg_s,
                    "alias_name": "legacy local alias"
                }))
                .as_ptr(),
            ));
            assert_eq!(legacy_res["ok"], true, "legacy fallback failed: {legacy_res}");
            assert_eq!(legacy_res["source"], "db");
            assert_eq!(legacy_res["player_ids"], serde_json::json!([hero_id]));
        }
        pd_close_db(db_ptr2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffi_popup_catalog_handles_legacy_null_param_and_surfaces_parse_errors() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pd_ffi_popup_null_warn_{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.sqlite");
        let cfg_s = cfg_path.to_string_lossy().to_string();

        let legacy_json = r#"{
            "source_format": "h2n3",
            "id": "goat_legacy",
            "source_id": 9999,
            "name": "LegacyNullPopup",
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

        let mut store = GlobalConfigStore::open_or_create(&cfg_path).unwrap();
        let ok_rec = store
            .upsert_popup("LegacyNullPopup", "h2n3", legacy_json, "{}")
            .unwrap();
        let bad_rec = store
            .upsert_popup("CorruptJsonPopup", "h2n3", "{not_valid_json", "{}")
            .unwrap();
        drop(store);

        let req_str = |v: Value| CString::new(v.to_string()).unwrap();
        let take_json = |ptr: *mut c_char| -> Value {
            assert!(!ptr.is_null());
            let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
            pd_free_string(ptr);
            serde_json::from_str(&s).unwrap()
        };

        let cat_ok = take_json(pd_stats_catalog_json(
            req_str(serde_json::json!({
                "config_path": cfg_s,
                "popup_id": ok_rec.popup_id,
            }))
            .as_ptr(),
        ));
        assert_eq!(cat_ok["ok"], true, "legacy null popup must load: {cat_ok}");
        assert_eq!(cat_ok["popup_compilation_report"]["filters_compiled"], 2);
        assert_eq!(cat_ok["popup_compilation_report"]["filters_with_warnings"], 1);
        let stats = cat_ok["stats"].as_array().unwrap();
        let broken = stats
            .iter()
            .find(|s| s["id"] == "h2n_f_-83616610")
            .expect("broken stat must still compile and appear in catalog");
        let w_arr = broken["warnings"].as_array().unwrap();
        assert!(w_arr
            .iter()
            .any(|v| v.as_str().unwrap_or("").contains("p77(BetSizeToEffStackRight)")));
        let healthy = stats
            .iter()
            .find(|s| s["id"] == "h2n_f_100")
            .expect("healthy stat must also appear in catalog");
        assert!(healthy.get("warnings").is_none());

        let cat_bad = take_json(pd_stats_catalog_json(
            req_str(serde_json::json!({
                "config_path": cfg_s,
                "popup_id": bad_rec.popup_id,
            }))
            .as_ptr(),
        ));
        assert_eq!(cat_bad["ok"], false, "malformed JSON must return error, not silent 0 stats");
        assert!(cat_bad["error"]
            .as_str()
            .unwrap_or("")
            .contains("failed to parse popup"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    extern "C" fn collect_v2_cb(
        items: *const PdHandBatchItemV2,
        count: usize,
        user_data: *mut c_void,
    ) -> i32 {
        let out = unsafe { &mut *(user_data as *mut Vec<(u64, u32)>) };
        let slice = unsafe { std::slice::from_raw_parts(items, count) };
        for it in slice {
            let hand = unsafe { &*it.hand };
            out.push((hand.hand_uid, it.segment_id));
        }
        0
    }

    #[test]
    fn v5098_pd_iter_hands_sharded_partition_and_validation() {
        use pd_model::{canonicalize_and_verify, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street};

        let dir = temp_dir("sharded");
        let db_path = dir.join("sharded.pddb");
        let mut db = Database::open_or_create(&db_path).unwrap();
        let bb = 10_000;
        let mk = |idx: i64| {
            let bs = BoardSet::EMPTY;
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: format!("sh_{idx}"),
                tournament_id: None,
                table_name: "T".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_700_000_000 + idx,
                sb_units: 5_000,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 0,
                bounty_pool_cents: 0,
                buyin_currency: Currency::Chips,
                buyin_known: false,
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
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "ShardHero".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ah Kh"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "ShardVill".into(),
                        starting_stack: 100 * bb,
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
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 5_000),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, bb),
                ],
                boards: bs,
                raw_text: format!("PS #{idx}"),
            };
            canonicalize_and_verify(raw, 0, 0).unwrap()
        };
        for seg_idx in 0..4 {
            db.ingest_hands(
                &format!("seg_{seg_idx}.txt"),
                vec![mk(seg_idx * 2), mk(seg_idx * 2 + 1)],
                vec![],
            )
            .unwrap();
        }
        let hero_pid = db.resolve_player_id(Room::PokerStars, "ShardHero").unwrap().unwrap();
        drop(db);

        let path_c = CString::new(db_path.to_string_lossy().as_ref()).unwrap();
        let db_ptr = pd_open_db(path_c.as_ptr(), 1);
        assert!(!db_ptr.is_null());

        for target_pid in [0u64, hero_pid] {
            let mut full: Vec<(u64, u32)> = Vec::new();
            let rc_full = pd_iter_hands_filtered(
                db_ptr,
                target_pid,
                -1,
                0,
                4,
                Some(collect_v2_cb),
                (&mut full as *mut Vec<(u64, u32)>).cast(),
            );
            assert_eq!(rc_full, 8);
            full.sort_unstable();

            // 1. shard_count = 3 over 4 segments -> disjoint exact partition
            let mut shard_union: Vec<(u64, u32)> = Vec::new();
            let mut per_shard_sets: Vec<Vec<(u64, u32)>> = Vec::new();
            for s in 0..3u32 {
                let mut part: Vec<(u64, u32)> = Vec::new();
                let rc = pd_iter_hands_sharded(
                    db_ptr,
                    target_pid,
                    -1,
                    0,
                    4,
                    s,
                    3,
                    Some(collect_v2_cb),
                    (&mut part as *mut Vec<(u64, u32)>).cast(),
                );
                assert!(rc >= 0);
                assert_eq!(rc as usize, part.len());
                shard_union.extend_from_slice(&part);
                per_shard_sets.push(part);
            }
            assert_eq!(shard_union.len(), full.len());
            shard_union.sort_unstable();
            assert_eq!(shard_union, full);
            for a in 0..per_shard_sets.len() {
                for b in (a + 1)..per_shard_sets.len() {
                    for item in &per_shard_sets[a] {
                        assert!(!per_shard_sets[b].contains(item), "duplicate across shards");
                    }
                }
            }

            // 2. shard_count = 10 > 4 segments -> trailing shards visit 0 cleanly
            let mut many_union: Vec<(u64, u32)> = Vec::new();
            let mut non_empty = 0usize;
            for s in 0..10u32 {
                let mut part: Vec<(u64, u32)> = Vec::new();
                let rc = pd_iter_hands_sharded(
                    db_ptr,
                    target_pid,
                    -1,
                    0,
                    4,
                    s,
                    10,
                    Some(collect_v2_cb),
                    (&mut part as *mut Vec<(u64, u32)>).cast(),
                );
                assert!(rc >= 0);
                if rc > 0 {
                    non_empty += 1;
                }
                many_union.extend_from_slice(&part);
            }
            assert_eq!(non_empty, 4);
            many_union.sort_unstable();
            assert_eq!(many_union, full);
        }

        // 3. Invalid shard arguments -> -1 with last_error mentioning `pd_iter_hands_sharded`
        let mut dummy: Vec<(u64, u32)> = Vec::new();
        assert_eq!(
            pd_iter_hands_sharded(
                db_ptr,
                0,
                -1,
                0,
                4,
                0,
                0,
                Some(collect_v2_cb),
                (&mut dummy as *mut Vec<(u64, u32)>).cast(),
            ),
            -1
        );
        let err0 = unsafe { CStr::from_ptr(pd_last_error()) }.to_string_lossy().into_owned();
        assert!(err0.contains("pd_iter_hands_sharded"), "err0={err0}");

        assert_eq!(
            pd_iter_hands_sharded(
                db_ptr,
                0,
                -1,
                0,
                4,
                3,
                3,
                Some(collect_v2_cb),
                (&mut dummy as *mut Vec<(u64, u32)>).cast(),
            ),
            -1
        );
        let err1 = unsafe { CStr::from_ptr(pd_last_error()) }.to_string_lossy().into_owned();
        assert!(err1.contains("pd_iter_hands_sharded"), "err1={err1}");

        pd_close_db(db_ptr);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
