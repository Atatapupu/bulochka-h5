use pd_model::canonicalize_and_verify;
use pd_parsers::parse_hand_auto;
use pd_stats::CORE_BUILTIN_STAT_IDS;
use pd_storage::Database;
use pokerdesk::{
    pd_add_stat_to_popup_json, pd_close_db, pd_eval_dynamic_cohort_json, pd_eval_stats_json,
    pd_free_string, pd_get_popup_json, pd_import_h2n_popup_with_config_json, pd_open_db,
    pd_save_custom_stat_json, pd_save_popup_json, pd_stats_catalog_json, PdDbHandle,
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

fn call_stateless(f: extern "C" fn(*const c_char) -> *mut c_char, req: Value) -> Value {
    let c = CString::new(req.to_string()).unwrap();
    let ptr = f(c.as_ptr());
    assert!(!ptr.is_null());
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
    pd_free_string(ptr);
    serde_json::from_str(&s).unwrap()
}

fn call_db(f: extern "C" fn(*mut PdDbHandle, *const c_char) -> *mut c_char, db: *mut PdDbHandle, req: Value) -> Value {
    let c = CString::new(req.to_string()).unwrap();
    let ptr = f(db, c.as_ptr());
    assert!(!ptr.is_null());
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
    pd_free_string(ptr);
    serde_json::from_str(&s).unwrap()
}

#[test]
fn ffi_unknown_pack_rejected_catalog_ordered_cohort_uses_custom_stats_and_starter_transitions() {
    let dir = std::env::temp_dir().join(format!("pd_ffi_regress_wave1_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = TempDir(dir.clone());

    let db_path = dir.join("test.pddb");
    let cfg_path = dir.join("config.sqlite").to_string_lossy().to_string();

    let hh = "\
PokerStars Hand #3001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:00 UTC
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
    let db_handle = pd_open_db(c_db_path.as_ptr(), 1);
    assert!(!db_handle.is_null());

    // 1. Unknown pack must return an explicit error (not silently fall back).
    for bad_pack in ["888", "canonical", "bogus"] {
        let res = call_db(pd_eval_stats_json, db_handle, json!({ "pack": bad_pack }));
        assert_eq!(res["ok"], false, "pack '{bad_pack}' must fail: {res}");
    }

    // 2. Custom stats save + canonical catalog ordering (17 core first in exact order, custom sorted after).
    for sid in ["ZZ_CUSTOM", "AA_CUSTOM"] {
        let save = call_stateless(
            pd_save_custom_stat_json,
            json!({
                "config_path": cfg_path,
                "stat_id": sid,
                "name": sid,
                "kind": "plain",
                "plain": {
                    "scope": "Preflop",
                    "positions": ["SB"],
                    "unopened": true,
                    "action_kinds": ["raise"]
                }
            }),
        );
        assert_eq!(save["ok"], true, "{save}");
    }

    let cat = call_stateless(pd_stats_catalog_json, json!({ "config_path": cfg_path }));
    let ids: Vec<String> = cat["stats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        &ids[..CORE_BUILTIN_STAT_IDS.len()],
        CORE_BUILTIN_STAT_IDS,
        "core stats must come first in canonical order"
    );
    assert_eq!(&ids[CORE_BUILTIN_STAT_IDS.len()..], &["AA_CUSTOM", "ZZ_CUSTOM"]);

    // 3. Dynamic cohort via FFI resolves custom stat from config_path.
    let coh = call_db(
        pd_eval_dynamic_cohort_json,
        db_handle,
        json!({
            "config_path": cfg_path,
            "name": "CustomSb",
            "rule_expr": "hands >= 1 AND AA_CUSTOM >= 90"
        }),
    );
    assert_eq!(coh["ok"], true, "{coh}");
    assert_eq!(coh["cohort"]["players_matched"], 1);
    assert_eq!(coh["cohort"]["members"][0]["player_name"], "Alpha");

    // 4. Editing or adding a stat to a `source == "starter"` popup via FFI transitions `source` to `"custom"`.
    let created = call_stateless(
        pd_save_popup_json,
        json!({
            "config_path": cfg_path,
            "source": "starter",
            "popup": {
                "source_format": "starter_oss",
                "id": "starter-nlh",
                "name": "Starter FFI Test",
                "pages": [{ "id": "p1", "title": "P1", "path": "P1", "tab_id": 1, "rows": 2, "cols": 2, "cells": [] }]
            }
        }),
    );
    assert_eq!(created["ok"], true, "{created}");
    let pid = created["popup_id"].as_i64().unwrap();
    assert_eq!(created["source"], "starter");

    let added = call_stateless(
        pd_add_stat_to_popup_json,
        json!({
            "config_path": cfg_path,
            "popup_id": pid,
            "page_id": "p1",
            "stat_id": "AA_CUSTOM"
        }),
    );
    assert_eq!(added["ok"], true, "{added}");

    let fetched = call_stateless(
        pd_get_popup_json,
        json!({ "config_path": cfg_path, "popup_id": pid }),
    );
    assert_eq!(fetched["popup"]["source"], "custom");

    // 5. FFI-1: pd_import_h2n_popup_with_config_json respects explicit isolated config_path.
    let h2n_cfg_dir = dir.join("empty_h2n_cfg");
    std::fs::create_dir_all(&h2n_cfg_dir).unwrap();
    let iso_cfg = dir.join("isolated_h2n_import.sqlite");
    assert!(!iso_cfg.exists());
    let c_h2n_dir = CString::new(h2n_cfg_dir.to_string_lossy().as_bytes()).unwrap();
    let c_target = CString::new("NonExistentPopup").unwrap();
    let c_iso_cfg = CString::new(iso_cfg.to_string_lossy().as_bytes()).unwrap();
    let imp_ptr = pd_import_h2n_popup_with_config_json(
        db_handle,
        c_h2n_dir.as_ptr(),
        c_target.as_ptr(),
        c_iso_cfg.as_ptr(),
    );
    assert!(!imp_ptr.is_null());
    let imp_str = unsafe { CStr::from_ptr(imp_ptr) }.to_str().unwrap().to_string();
    pd_free_string(imp_ptr);
    let imp_val: Value = serde_json::from_str(&imp_str).unwrap();
    assert_eq!(imp_val["ok"], false, "expected error for missing popup: {imp_val}");
    assert!(
        iso_cfg.exists(),
        "pd_import_h2n_popup_with_config_json must initialize/open specified config_path instead of global config"
    );

    pd_close_db(db_handle);
}
