//! Wave v5.0.103 regression tests for `pd-ffi` (`F`: strict validation & `folder` persistence).

use pd_model::canonicalize_and_verify;
use pd_parsers::parse_hand_auto;
use pd_storage::Database;
use pokerdesk::{
    pd_close_db, pd_eval_stats_json, pd_free_string, pd_inspect_cell_json,
    pd_list_players_json, pd_list_research_runs_json, pd_open_db, pd_save_research_run_in_folder_json,
    PdDbHandle,
};
use serde_json::{json, Value};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::PathBuf;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn call_db_raw(
    f: extern "C" fn(*mut PdDbHandle, *const c_char) -> *mut c_char,
    db: *mut PdDbHandle,
    raw: &[u8],
) -> Value {
    let c = CString::new(raw).unwrap();
    let ptr = f(db, c.as_ptr());
    assert!(!ptr.is_null());
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
    pd_free_string(ptr);
    serde_json::from_str(&s).unwrap()
}

#[test]
fn f_strict_hand_set_stat_ids_utf8_and_research_folder_persisted() {
    let dir = std::env::temp_dir().join(format!("pd_ffi_v5103_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = TempDir(dir.clone());

    let db_path = dir.join("ffi_v5103.pddb");
    let hh = "\
PokerStars Hand #4001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:00 UTC
Table 'T1' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Kd]
Alpha: raises $2.00 to $2.50
Bravo: folds
Uncalled bet ($1.50) returned to Alpha
Alpha collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
    {
        let mut db = Database::open_or_create(&db_path).unwrap();
        let hand = canonicalize_and_verify(parse_hand_auto(hh).unwrap(), 1, 1).unwrap();
        db.ingest_hands("s.txt", vec![hand], vec![]).unwrap();
    }

    let c_db_path = CString::new(db_path.to_string_lossy().as_bytes()).unwrap();
    let db_handle = pd_open_db(c_db_path.as_ptr(), 0);
    assert!(!db_handle.is_null());

    // 1. Typo in `hand_set` ("mis") must fail closed (never silently become Action).
    let bad_set = call_db_raw(
        pd_inspect_cell_json,
        db_handle,
        json!({ "stat_id": "VPIP", "hand_set": "mis" })
            .to_string()
            .as_bytes(),
    );
    assert_eq!(bad_set["ok"], false, "hand_set='mis' must error: {bad_set}");

    // 2. Non-array / mixed non-string `stat_ids` must fail closed instead of dropping or defaulting.
    for req in [
        json!({ "stat_ids": "HANDS" }),
        json!({ "stat_ids": [42] }),
        json!({ "stat_ids": ["HANDS", 42] }),
    ] {
        let res = call_db_raw(pd_eval_stats_json, db_handle, req.to_string().as_bytes());
        assert_eq!(res["ok"], false, "invalid stat_ids {req} must error: {res}");
    }

    // 3. Invalid UTF-8 payload byte (`0xFF`) must error instead of falling back to `{}`.
    let bad_title = CString::new("utf8_bad").unwrap();
    let kind = CString::new("table").unwrap();
    let empty = CString::new("").unwrap();
    let params_ok = CString::new("{}").unwrap();
    let bad_utf8_payload = CString::new(vec![0xFFu8]).unwrap();
    let folder = CString::new("expected-folder").unwrap();

    let ptr_err = pd_save_research_run_in_folder_json(
        db_handle,
        bad_title.as_ptr(),
        kind.as_ptr(),
        empty.as_ptr(),
        empty.as_ptr(),
        params_ok.as_ptr(),
        bad_utf8_payload.as_ptr(),
        folder.as_ptr(),
    );
    let resp_err: Value = {
        let s = unsafe { CStr::from_ptr(ptr_err) }.to_str().unwrap().to_string();
        pd_free_string(ptr_err);
        serde_json::from_str(&s).unwrap()
    };
    assert_eq!(resp_err["ok"], false, "0xFF non-UTF8 payload must fail: {resp_err}");

    // 4. Valid `pd_save_research_run_in_folder_json` persists exact folder.
    let ok_title = CString::new("SavedWithFolder").unwrap();
    let ok_payload = CString::new(r#"{"rows":[1,2]}"#).unwrap();
    let ptr_ok = pd_save_research_run_in_folder_json(
        db_handle,
        ok_title.as_ptr(),
        kind.as_ptr(),
        empty.as_ptr(),
        empty.as_ptr(),
        params_ok.as_ptr(),
        ok_payload.as_ptr(),
        folder.as_ptr(),
    );
    let resp_ok: Value = {
        let s = unsafe { CStr::from_ptr(ptr_ok) }.to_str().unwrap().to_string();
        pd_free_string(ptr_ok);
        serde_json::from_str(&s).unwrap()
    };
    assert_eq!(resp_ok["ok"], true, "{resp_ok}");
    assert_eq!(resp_ok["run"]["folder"].as_str(), Some("expected-folder"));

    let ptr_list = pd_list_research_runs_json(db_handle, std::ptr::null(), 50, 0);
    let listed: Value = {
        let s = unsafe { CStr::from_ptr(ptr_list) }.to_str().unwrap().to_string();
        pd_free_string(ptr_list);
        serde_json::from_str(&s).unwrap()
    };
    assert_eq!(listed["ok"], true);
    let runs = listed["runs"].as_array().unwrap();
    assert!(
        runs.iter()
            .any(|r| r["title"] == "SavedWithFolder" && r["folder"] == "expected-folder"),
        "saved folder must survive roundtrip in research_runs: {runs:?}"
    );

    // P2#3: Invalid UTF-8 in optional `query` (`pd_list_players_json`) and `kind` (`pd_list_research_runs_json`)
    // MUST fail closed with an error instead of returning an unfiltered list!
    let bad_opt = CString::new(vec![0xFFu8]).unwrap();
    let ptr_bad_pl = pd_list_players_json(db_handle, -1, bad_opt.as_ptr(), 10, 0);
    let resp_bad_pl: Value = {
        let s = unsafe { CStr::from_ptr(ptr_bad_pl) }.to_str().unwrap().to_string();
        pd_free_string(ptr_bad_pl);
        serde_json::from_str(&s).unwrap()
    };
    assert_eq!(
        resp_bad_pl["ok"], false,
        "P2#3 pd_list_players_json with 0xFF query must error: {resp_bad_pl}"
    );

    let ptr_bad_runs = pd_list_research_runs_json(db_handle, bad_opt.as_ptr(), 10, 0);
    let resp_bad_runs: Value = {
        let s = unsafe { CStr::from_ptr(ptr_bad_runs) }.to_str().unwrap().to_string();
        pd_free_string(ptr_bad_runs);
        serde_json::from_str(&s).unwrap()
    };
    assert_eq!(
        resp_bad_runs["ok"], false,
        "P2#3 pd_list_research_runs_json with 0xFF kind must error: {resp_bad_runs}"
    );

    pd_close_db(db_handle);
}
