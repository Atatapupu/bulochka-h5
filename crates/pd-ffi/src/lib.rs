//! C ABI shared library (`pokerdesk.dll` / `libpokerdesk.so`) for Python SDK (`ctypes`)
//! and custom analytical scripts reading `.pddb` directly at native Rust/mmap speed.
//!
//! All returned `*mut c_char` JSON strings MUST be freed via [`pd_free_string`].
//! On error, functions returning `*mut c_char` return JSON `{"ok": false, "error": "..."}`
//! (and set the thread-local error buffer readable via [`pd_last_error`]), while functions
//! returning a handle return `NULL`.

mod ingest;

use pd_antifraud::{
    compare_players_in_db, detect_account_changes, detect_chipdump_softplay, detect_coseat,
    evaluate_and_save_dynamic_cohort, evaluate_dynamic_cohort, evaluate_player_portrait,
    load_or_builtin_profile, parse_cohort_rule_expr, run_profile, AccountChangeConfig,
    AntiFraudProfile, ChipdumpSoftplayConfig, CohortRule, CoseatConfig, RunProfileOptions,
    SimilarityConfig,
};
use pd_h2n::{import_popup_from_config, scan_h2n3_config};
use pd_model::{
    ActionKind, Card, Currency, EventV2Rec, GameFormat, GameType, HandRec, PlayerHandRec, Position,
    Room, Street, UNIT_SCALE,
};
use pd_stats::{
    canonical_pack, compile_custom_stats_two_pass, compute_cell_distribution,
    compute_cell_distribution_with_hands, default_registry, portrait_cubes_pack,
    query_stat_hands, CellDistributionRequest, DrilldownFilter, HandSet, InlineDrilldownSpec,
    QueryFilter, SizingBasis, StatDef, StatEngine, StatRegistry, Subject,
};
use pd_storage::{default_global_config_path, Database, GlobalConfigStore};
use serde_json::Value;
use std::cell::RefCell;
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::Path;
use std::ptr;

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

/// Opaque C handle wrapping a live `pd_storage::Database`.
pub struct PdDbHandle {
    db: Database,
}

/// Zero-copy `#[repr(C)]` item delivered in batches to [`pd_iter_player_hands`] callbacks.
/// `hand` and `events` point directly into the `mmap`-mapped segment files with zero copies.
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
/// and `events[0..event_count]` in bounded ~30 MB ephemeral RAM (ideal for multi-player / cluster researches).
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

fn cstr_to_str<'a>(ptr: *const c_char) -> Option<&'a str> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Caller passes valid NUL-terminated UTF-8 C string.
    unsafe { CStr::from_ptr(ptr) }.to_str().ok()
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
        _ => None,
    }
}

fn resolve_subject_from_val(db: &Database, obj: &Value) -> Result<Subject, String> {
    if let Some(sub_val) = obj.get("subject").filter(|v| !v.is_null()) {
        return serde_json::from_value(sub_val.clone())
            .map_err(|e| format!("invalid subject JSON: {e}"));
    }
    if let Some(pid) = obj.get("player_id").and_then(|v| v.as_u64()) {
        return Ok(Subject::player(pid));
    }
    if let Some(alias) = obj.get("alias_name").and_then(|v| v.as_str()) {
        let rec = db
            .get_alias_by_name(alias)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("alias not found: '{alias}'"))?;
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
    match obj.get("query").filter(|v| !v.is_null()) {
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| format!("invalid query JSON: {e}")),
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
    LAST_ERROR.with(|cell| {
        cell.borrow()
            .as_ref()
            .map_or(ptr::null(), |cs| cs.as_ptr())
    })
}

/// Free a UTF-8 JSON string returned by any `pd_*_json` function. Safe to call with `NULL`.
#[unsafe(no_mangle)]
pub extern "C" fn pd_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        // SAFETY: Pointer was allocated by `CString::into_raw` inside this DLL.
        unsafe {
            let _ = CString::from_raw(ptr);
        }
    }
}

/// Open (or create when `read_only == 0`) a `.pddb` directory. Returns `NULL` on failure.
#[unsafe(no_mangle)]
pub extern "C" fn pd_open_db(path: *const c_char, read_only: i32) -> *mut PdDbHandle {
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
        Ok(db) => Box::into_raw(Box::new(PdDbHandle { db })),
        Err(e) => {
            set_last_error(format!("pd_open_db failed for '{path_str}': {e}"));
            ptr::null_mut()
        }
    }
}

/// Close a `.pddb` handle and release all `mmap` and SQLite resources. Safe to call with `NULL`.
#[unsafe(no_mangle)]
pub extern "C" fn pd_close_db(db: *mut PdDbHandle) {
    if !db.is_null() {
        // SAFETY: Allocated via `Box::into_raw` in `pd_open_db`.
        unsafe {
            let _ = Box::from_raw(db);
        }
    }
}

/// Return struct sizes in bytes (`HandRec`, `PlayerHandRec`, `EventV2Rec`, `PdPlayerHandBatchItem`)
/// so Python `ctypes` bindings self-verify exact ABI layout at load time.
#[unsafe(no_mangle)]
pub extern "C" fn pd_struct_sizes_json() -> *mut c_char {
    ok_value(serde_json::json!({
        "abi_version": PD_ABI_VERSION,
        "hand_rec": std::mem::size_of::<HandRec>(),
        "player_hand_rec": std::mem::size_of::<PlayerHandRec>(),
        "event_v2_rec": std::mem::size_of::<EventV2Rec>(),
        "batch_item": std::mem::size_of::<PdPlayerHandBatchItem>(),
        "hand_batch_item": std::mem::size_of::<PdHandBatchItem>(),
    }))
}

// ============================================================================
// Database Summary, Players, Import, Rollback, Compaction
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn pd_db_summary_json(db: *mut PdDbHandle) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_ref() }) else {
        return err_json("pd_db_summary_json: null db handle");
    };
    match handle.db.stats_summary() {
        Ok(summary) => ok_value(serde_json::json!({
            "ok": true,
            "summary": summary,
            "db_snapshot_sig": handle.db.db_snapshot_sig(),
            "read_only": handle.db.is_read_only(),
        })),
        Err(e) => err_json(format!("stats_summary failed: {e}")),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_list_players_json(
    db: *mut PdDbHandle,
    room_id: i32,
    query: *const c_char,
    limit: u32,
    offset: u32,
) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_ref() }) else {
        return err_json("pd_list_players_json: null db handle");
    };
    let room_filter = if room_id >= 0 {
        Some(Room::from_u8(room_id as u8))
    } else {
        None
    };
    let q = cstr_to_str(query).filter(|s| !s.is_empty());
    let lim = if limit == 0 { 100 } else { limit as usize };
    match handle.db.list_players(room_filter, q, lim, offset as usize) {
        Ok(list) => {
            let players: Vec<Value> = list
                .into_iter()
                .map(|p| {
                    let hands = handle.db.player_hand_count(p.player_id);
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
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_import_path_json(
    db: *mut PdDbHandle,
    path: *const c_char,
    compute_allin_ev_flag: i32,
    threads: u32,
) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_mut() }) else {
        return err_json("pd_import_path_json: null db handle");
    };
    let Some(path_str) = cstr_to_str(path) else {
        return err_json("pd_import_path_json: path is null or invalid UTF-8");
    };
    let n_threads = if threads == 0 { 4 } else { threads as usize };
    match ingest::import_path_into_db(
        &mut handle.db,
        Path::new(path_str),
        compute_allin_ev_flag != 0,
        n_threads,
    ) {
        Ok(rep) => ok_value(serde_json::json!({
            "ok": true,
            "report": rep,
        })),
        Err(e) => err_json(e),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_rollback_upload(db: *mut PdDbHandle, upload_id: u32) -> i32 {
    clear_last_error();
    let Some(handle) = (unsafe { db.as_mut() }) else {
        set_last_error("pd_rollback_upload: null db handle");
        return -1;
    };
    match handle.db.rollback_upload(upload_id) {
        Ok(true) => 1,
        Ok(false) => 0,
        Err(e) => {
            set_last_error(format!("rollback_upload failed: {e}"));
            -1
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_compact_db_json(db: *mut PdDbHandle) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_mut() }) else {
        return err_json("pd_compact_db_json: null db handle");
    };
    match handle.db.compact_segments() {
        Ok(rep) => ok_value(serde_json::json!({
            "ok": true,
            "report": rep,
        })),
        Err(e) => err_json(format!("compact_segments failed: {e}")),
    }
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
    clear_last_error();
    let Some(handle) = (unsafe { db.as_ref() }) else {
        set_last_error("pd_iter_player_hands: null db handle");
        return -1;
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
        for seg in handle.db.segments() {
            let hdr = seg.header();
            if hdr.upload_id != 0 && handle.db.is_upload_tombstoned(hdr.upload_id) {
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
                if handle.db.is_upload_tombstoned(raw_rec.upload_id) {
                    continue;
                }
                let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                    continue;
                };
                if handle.db.is_upload_tombstoned(hand.upload_id) {
                    continue;
                }
                let mut rec = raw_rec;
                handle.db.apply_card_overlay(&mut rec);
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
                    events: ev_slice.as_ptr(),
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
        for seg in handle.db.segments() {
            let hdr = seg.header();
            if hdr.upload_id != 0 && handle.db.is_upload_tombstoned(hdr.upload_id) {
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
                        let hand = &hands[h_idx];
                        if handle.db.is_upload_tombstoned(hand.upload_id) {
                            continue;
                        }
                        let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                            &[]
                        } else {
                            let rs = hand.event_offset.saturating_sub(base_ev_off) as usize;
                            let re = rs.saturating_add(hand.event_count as usize);
                            ev_buf.get(rs..re).unwrap_or(&[])
                        };
                        let p_start = hp_offsets[h_idx] as usize;
                        let p_end = hp_offsets[h_idx + 1] as usize;
                        for &pos in hp_positions.get(p_start..p_end).unwrap_or(&[]) {
                            let Some(&raw_rec) = players_buf.get(pos as usize) else {
                                continue;
                            };
                            if handle.db.is_upload_tombstoned(raw_rec.upload_id) {
                                continue;
                            }
                            let mut rec = raw_rec;
                            handle.db.apply_card_overlay(&mut rec);
                            batch.push(PdPlayerHandBatchItem {
                                hand: hand as *const HandRec,
                                events: ev_slice.as_ptr(),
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
                let _ = seg.for_each_player_block_serial(|blk| {
                    if stopped || err_msg.is_some() {
                        return;
                    }
                    for &raw_rec in blk {
                        if handle.db.is_upload_tombstoned(raw_rec.upload_id) {
                            continue;
                        }
                        let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                            continue;
                        };
                        if handle.db.is_upload_tombstoned(hand.upload_id) {
                            continue;
                        }
                        let mut rec = raw_rec;
                        handle.db.apply_card_overlay(&mut rec);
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
                            events: ev_slice.as_ptr(),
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
                });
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
    clear_last_error();
    let Some(handle) = (unsafe { db.as_ref() }) else {
        set_last_error("pd_iter_hands: null db handle");
        return -1;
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

    for seg in handle.db.segments() {
        let hdr = seg.header();
        if hdr.upload_id != 0 && handle.db.is_upload_tombstoned(hdr.upload_id) {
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
        let fallback_hp: Option<(Vec<u64>, Vec<u32>)> = if seg.hand_players_index().is_none() {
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
            if let Some((ref o, ref p)) = fallback_hp {
                (o.as_slice(), p.as_slice())
            } else {
                seg.hand_players_index().unwrap()
            };

        let n_blocks = seg.event_block_count();
        for blk_idx in 0..n_blocks {
            // Fast pre-check: skip decompressing the Zstd event block if zero hands pass filters!
            let h_start_est = blk_idx.saturating_mul(256);
            let h_end_est = (h_start_est + 256).min(hands.len());
            let mut any_match = false;
            for h_idx in h_start_est..h_end_est {
                let h = &hands[h_idx];
                if handle.db.is_upload_tombstoned(h.upload_id) {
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
                let h = &hands[h_idx];
                if handle.db.is_upload_tombstoned(h.upload_id) {
                    continue;
                }
                if game_type_filter >= 0 && (h.game_type as i32) != game_type_filter {
                    continue;
                }
                if min_players > 0 && (h.n_players as u32) < min_players {
                    continue;
                }
                let bp_start = block_players.len();
                let p_start = hp_offsets[h_idx] as usize;
                let p_end = hp_offsets[h_idx + 1] as usize;
                for &pos in hp_positions.get(p_start..p_end).unwrap_or(&[]) {
                    let Some(&raw_rec) = players_buf.get(pos as usize) else {
                        continue;
                    };
                    if handle.db.is_upload_tombstoned(raw_rec.upload_id) {
                        continue;
                    }
                    let mut rec = raw_rec;
                    handle.db.apply_card_overlay(&mut rec);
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
                batch.push(PdHandBatchItem {
                    hand: &hands[h_idx] as *const HandRec,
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
}

// ============================================================================
// Stats Evaluation, Cell Inspector, and Hand Fetch
// ============================================================================

fn merge_custom_stats_from_config(reg: &mut StatRegistry, req: &Value) {
    let cfg_path = req
        .get("config_path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(default_global_config_path);
    let Ok(Some(cfg)) = GlobalConfigStore::open_readonly_if_exists(&cfg_path) else {
        return;
    };
    if let Ok(customs) = cfg.list_custom_stats(None) {
        let pairs: Vec<(&str, &str)> = customs
            .iter()
            .map(|r| (r.stat_id.as_str(), r.spec_json.as_str()))
            .collect();
        compile_custom_stats_two_pass(reg, &pairs);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_eval_stats_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_ref() }) else {
        return err_json("pd_eval_stats_json: null db handle");
    };
    let req: Value = match cstr_to_str(req_json) {
        Some(s) if !s.trim().is_empty() => match serde_json::from_str(s) {
            Ok(v) => v,
            Err(e) => return err_json(format!("invalid eval_stats JSON: {e}")),
        },
        _ => serde_json::json!({}),
    };

    let subject = match resolve_subject_from_val(&handle.db, &req) {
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
    let pack = req
        .get("pack")
        .and_then(|v| v.as_str())
        .map(|s| s.to_ascii_lowercase());

    let (mut reg, owned_ids): (pd_stats::StatRegistry, Vec<String>) = match pack.as_deref() {
        Some("888") | Some("canonical") => {
            let r = canonical_pack();
            let ids = if req_stat_ids.is_empty() {
                r.all_ids().into_iter().map(String::from).collect()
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
        _ => {
            let r = default_registry();
            let ids = if req_stat_ids.is_empty() {
                vec![
                    "HANDS".into(),
                    "VPIP".into(),
                    "PFR".into(),
                    "RFI".into(),
                    "THREEBET".into(),
                    "CBET_FLOP".into(),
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
    };
    merge_custom_stats_from_config(&mut reg, &req);

    let id_refs: Vec<&str> = owned_ids.iter().map(String::as_str).collect();
    match StatEngine::compute(&handle.db, &reg, &subject, &query, &id_refs) {
        Ok(stats) => ok_value(serde_json::json!({
            "ok": true,
            "stats": stats,
        })),
        Err(e) => err_json(format!("StatEngine::compute failed: {e}")),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_inspect_cell_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_ref() }) else {
        return err_json("pd_inspect_cell_json: null db handle");
    };
    let Some(s) = cstr_to_str(req_json) else {
        return err_json("pd_inspect_cell_json: req_json is null");
    };
    let req: Value = match serde_json::from_str(s) {
        Ok(v) => v,
        Err(e) => return err_json(format!("invalid inspect_cell JSON: {e}")),
    };
    let Some(stat_id) = req.get("stat_id").and_then(|v| v.as_str()) else {
        return err_json("pd_inspect_cell_json: missing `stat_id`");
    };
    let subject = match resolve_subject_from_val(&handle.db, &req) {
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
    merge_custom_stats_from_config(&mut reg, &req);
    let can_inline = include_hands
        && minus_stat_id.is_none()
        && dd_filter.bucket_index.is_none()
        && !dd_filter.has_combo_filter()
        && dd_filter.postflop_category.is_none()
        && dd_filter.hand_class_slot.is_none()
        && matches!(reg.get(stat_id), Some(StatDef::Plain(_)));

    let (dist, hands) = if can_inline {
        let inline_spec = InlineDrilldownSpec {
            set: hand_set,
            only_with_hole_cards: dd_filter.only_with_hole_cards,
            sizing_basis: dd_filter.sizing_basis.unwrap_or(SizingBasis::AmountToPot),
            is_facing_bet: dd_filter.is_facing_bet,
            limit,
            offset,
        };
        match compute_cell_distribution_with_hands(
            &handle.db,
            &reg,
            &subject,
            &query,
            stat_id,
            &dist_req,
            Some(&inline_spec),
        ) {
            Ok((d, h_opt)) => (d, h_opt),
            Err(e) => return err_json(format!("compute_cell_distribution failed: {e}")),
        }
    } else {
        let dist = match compute_cell_distribution(&handle.db, &reg, &subject, &query, stat_id, &dist_req) {
            Ok(d) => d,
            Err(e) => return err_json(format!("compute_cell_distribution failed: {e}")),
        };
        let hands = if include_hands {
            match query_stat_hands(
                &handle.db,
                &reg,
                &subject,
                &query,
                stat_id,
                hand_set,
                minus_stat_id,
                &dd_filter,
                limit,
                offset,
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
pub extern "C" fn pd_get_hand_json(db: *mut PdDbHandle, hand_uid: u64) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_ref() }) else {
        return err_json("pd_get_hand_json: null db handle");
    };
    let stored = match handle.db.get_hand_by_uid(hand_uid) {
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
            let name = handle
                .db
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
                "position": Position::from_u8(p.position).as_str(),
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
    let Some(handle) = (unsafe { db.as_mut() }) else {
        return err_json("pd_save_research_run_json: null db handle");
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
            .or_insert_with(|| Value::String(handle.db.db_snapshot_sig()));
    }
    let normalized_params = params_val.to_string();

    match handle.db.create_research_run(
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
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_list_research_runs_json(
    db: *mut PdDbHandle,
    kind: *const c_char,
    limit: u32,
    offset: u32,
) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_ref() }) else {
        return err_json("pd_list_research_runs_json: null db handle");
    };
    let kind_opt = cstr_to_str(kind).filter(|s| !s.is_empty());
    let lim = if limit == 0 { 50 } else { limit as usize };
    match handle.db.list_research_runs(kind_opt, lim, offset as usize) {
        Ok(runs) => ok_value(serde_json::json!({
            "ok": true,
            "count": runs.len(),
            "runs": runs,
        })),
        Err(e) => err_json(format!("list_research_runs failed: {e}")),
    }
}

// ============================================================================
// Hand2Note 3 Config Scanner & Popup Importer
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn pd_scan_h2n_config_json(config_dir: *const c_char) -> *mut c_char {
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
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_import_h2n_popup_json(
    db: *mut PdDbHandle,
    config_dir: *const c_char,
    popup_name_or_all: *const c_char,
) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_mut() }) else {
        return err_json("pd_import_h2n_popup_json: null db handle");
    };
    let Some(dir) = cstr_to_str(config_dir) else {
        return err_json("pd_import_h2n_popup_json: config_dir is null");
    };
    let Some(target) = cstr_to_str(popup_name_or_all) else {
        return err_json("pd_import_h2n_popup_json: popup_name_or_all is null");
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

    let mut imported_summaries = Vec::new();
    let mut errors = Vec::new();
    for q in targets {
        match import_popup_from_config(&cat, &q) {
            Ok(popup) => {
                let layout_json = match serde_json::to_string(&popup) {
                    Ok(j) => j,
                    Err(e) => {
                        errors.push(format!("{q}: serialize failed: {e}"));
                        continue;
                    }
                };
                match handle
                    .db
                    .upsert_popup(&popup.name, "h2n3", &layout_json, "{}")
                {
                    Ok(rec) => imported_summaries.push(serde_json::json!({
                        "popup_id": rec.popup_id,
                        "name": rec.name,
                        "pages": popup.pages.len(),
                        "filters": popup.filters.len(),
                        "expressions": popup.expressions.len(),
                        "was_encrypted": popup.was_encrypted,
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

// ============================================================================
// AntiFraud, Similarity, Behavioral & Dynamic Cohorts FFI Helpers
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn pd_run_antifraud_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_ref() }) else {
        return err_json("pd_run_antifraud_json: null db handle");
    };
    let req: Value = match cstr_to_str(req_json) {
        Some(s) if !s.trim().is_empty() => match serde_json::from_str(s) {
            Ok(v) => v,
            Err(e) => return err_json(format!("invalid antifraud request JSON: {e}")),
        },
        _ => serde_json::json!({}),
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
            .unwrap_or("pd-core-screen");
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

    match run_profile(&handle.db, &profile, None, &options) {
        Ok(rep) => ok_value(serde_json::json!({
            "ok": true,
            "report": rep,
        })),
        Err(e) => err_json(format!("run_profile failed: {e}")),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_player_portrait_json(
    db: *mut PdDbHandle,
    player_id: u64,
    query_json: *const c_char,
) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_ref() }) else {
        return err_json("pd_player_portrait_json: null db handle");
    };
    let query: QueryFilter = match cstr_to_str(query_json) {
        Some(s) if !s.trim().is_empty() => match serde_json::from_str(s) {
            Ok(q) => q,
            Err(e) => return err_json(format!("invalid query JSON: {e}")),
        },
        _ => QueryFilter::new(),
    };
    match evaluate_player_portrait(&handle.db, player_id, &query) {
        Ok(portrait) => ok_value(serde_json::json!({
            "ok": true,
            "portrait": portrait,
        })),
        Err(e) => err_json(format!("evaluate_player_portrait failed: {e}")),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_compare_players_json(
    db: *mut PdDbHandle,
    player_a_id: u64,
    player_b_id: u64,
    cfg_json: *const c_char,
) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_ref() }) else {
        return err_json("pd_compare_players_json: null db handle");
    };
    let cfg: SimilarityConfig = match cstr_to_str(cfg_json) {
        Some(s) if !s.trim().is_empty() => match serde_json::from_str(s) {
            Ok(c) => c,
            Err(e) => return err_json(format!("invalid similarity config JSON: {e}")),
        },
        _ => SimilarityConfig::default(),
    };
    match compare_players_in_db(&handle.db, player_a_id, player_b_id, &QueryFilter::new(), &cfg) {
        Ok(rep) => ok_value(serde_json::json!({
            "ok": true,
            "similarity": rep,
        })),
        Err(e) => err_json(format!("compare_players_in_db failed: {e}")),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_eval_dynamic_cohort_json(
    db: *mut PdDbHandle,
    req_json: *const c_char,
) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_mut() }) else {
        return err_json("pd_eval_dynamic_cohort_json: null db handle");
    };
    let Some(s) = cstr_to_str(req_json) else {
        return err_json("pd_eval_dynamic_cohort_json: req_json is null");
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

    let res = if save {
        evaluate_and_save_dynamic_cohort(&mut handle.db, name, &rule, &query, None)
    } else {
        evaluate_dynamic_cohort(&handle.db, name, &rule, &query, None)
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
pub extern "C" fn pd_detect_behavioral_json(
    db: *mut PdDbHandle,
    detector: *const c_char,
    cfg_json: *const c_char,
) -> *mut c_char {
    let Some(handle) = (unsafe { db.as_ref() }) else {
        return err_json("pd_detect_behavioral_json: null db handle");
    };
    let Some(det) = cstr_to_str(detector) else {
        return err_json("pd_detect_behavioral_json: detector name is null");
    };
    let raw_cfg = cstr_to_str(cfg_json).unwrap_or("").trim();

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
            match detect_coseat(&handle.db, &cfg) {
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
            match detect_account_changes(&handle.db, &cfg) {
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
                    Err(e) => return err_json(format!("invalid chipdump_softplay config: {e}")),
                }
            };
            match detect_chipdump_softplay(&handle.db, &cfg) {
                Ok(rep) => ok_value(serde_json::json!({ "ok": true, "report": rep })),
                Err(e) => err_json(e.to_string()),
            }
        }
        other => err_json(format!(
            "unknown behavioral detector '{other}' (expected coseat|account_change|chipdump_softplay)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pd_model::{canonicalize_and_verify, BoardSet, HoleCards, RawEvent, RawParsedHand, RawSeat};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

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
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("pd_ffi_test_{}_{n}.pddb", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        {
            let mut db = Database::open_or_create(&dir).unwrap();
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
        }

        let path_c = CString::new(dir.to_string_lossy().as_ref()).unwrap();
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
}
