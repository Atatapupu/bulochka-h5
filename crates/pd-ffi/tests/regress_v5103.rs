//! Wave v5.0.103 regression tests for `pd-ffi` (`F`: strict validation & `folder` persistence).

use pd_model::{canonicalize_and_verify, pf_flags, PlayerHandRec, EV_NET_UNITS_PENDING};
use pd_parsers::parse_hand_auto;
use pd_storage::{Database, GlobalConfigStore};
use pokerdesk::{
    pd_close_db, pd_compact_db_json, pd_db_summary_json, pd_eval_dynamic_cohort_json,
    pd_eval_stats_json, pd_free_string, pd_get_hand_json, pd_inspect_cell_json, pd_iter_hands,
    pd_iter_hands_filtered, pd_iter_player_hands, pd_list_aliases_json, pd_list_players_json,
    pd_list_research_runs_json, pd_open_db, pd_preview_stat_json, pd_resolve_alias_json,
    pd_save_research_run_in_folder_json, PdDbHandle, PdHandBatchItem, PdHandBatchItemV2,
    PdPlayerHandBatchItem,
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

#[test]
fn r14_ffi_ev_pending_and_dynamic_cohort_checked_csr() {
    let dir = std::env::temp_dir().join(format!("pd_ffi_r14_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = TempDir(dir.clone());

    let db_path = dir.join("ffi_r14.pddb");
    let hidden = "\
PokerStars Hand #6001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:00 UTC
Table 'T1' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Ah]
Alpha: raises $99.50 to $100.00 and is all-in
Bravo: calls $99.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [Kd]
*** SHOW DOWN ***
Alpha: shows [As Ah] (a pair of Aces)
Bravo: mucks hand
Bravo collected $198.00 from pot
*** SUMMARY ***
Total pot $200.00 | Rake $2.00
";
    let revealed = hidden.replace("Bravo: mucks hand", "Bravo: shows [Ks Kh] (a pair of Kings)");
    let alpha_pid;
    {
        let mut db = Database::open_or_create(&db_path).unwrap();
        let h1 = canonicalize_and_verify(parse_hand_auto(hidden).unwrap(), 1, 1).unwrap();
        let h2 = canonicalize_and_verify(parse_hand_auto(&revealed).unwrap(), 2, 1).unwrap();
        db.ingest_hands("h1.txt", vec![h1], vec![]).unwrap();
        db.ingest_hands("h2.txt", vec![h2], vec![]).unwrap();
        alpha_pid = db
            .resolve_player_id(pd_model::Room::PokerStars, "Alpha")
            .unwrap()
            .unwrap();
    }

    // Legacy manifest without ev_overlay_committed_count opened RO must signal pending EV cleanly.
    let manifest_p = db_path.join("manifest.json");
    let mut mf: Value = serde_json::from_slice(&std::fs::read(&manifest_p).unwrap()).unwrap();
    if let Some(obj) = mf.as_object_mut() {
        obj.remove("ev_overlay_committed_count");
        obj.remove("ev_overlay_backfill_pending");
    }
    std::fs::write(&manifest_p, serde_json::to_vec_pretty(&mf).unwrap()).unwrap();

    let cfg_path = dir.join("cfg.sqlite");
    {
        let mut cfg = GlobalConfigStore::open_or_create(&cfg_path).unwrap();
        cfg.upsert_custom_stat(
            "CUST_EV_NODE",
            "Custom EV Node",
            "EV",
            &json!({ "kind": "expression", "expression": { "formula": "EVFromNodeBB(VPIP)" } }).to_string(),
        )
        .unwrap();
    }

    let c_db_path = CString::new(db_path.to_string_lossy().as_bytes()).unwrap();
    let ro_handle = pd_open_db(c_db_path.as_ptr(), 1);
    assert!(!ro_handle.is_null());

    // 1. R13-P2-04 (FFI): Pending EV redacts EV_BB_PER_100, EV_BB_PER_100_NO_WALK, custom EV expr & preview.
    let stats_pending = call_db_raw(
        pd_eval_stats_json,
        ro_handle,
        json!({
            "player_id": alpha_pid,
            "config_path": cfg_path.to_string_lossy(),
            "stat_ids": ["HANDS", "EV_BB_PER_100", "EV_BB_PER_100_NO_WALK", "CUST_EV_NODE"],
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(stats_pending["ok"], true, "{stats_pending}");
    assert_eq!(stats_pending["ev_backfill_pending"], true, "{stats_pending}");
    assert_eq!(stats_pending["stats"]["HANDS"]["value"], 1.0);
    assert_eq!(stats_pending["stats"]["HANDS"]["ev_pending"], true);
    assert!(stats_pending["stats"]["HANDS"]["ev_net_bb_total"].is_null());
    for k in ["EV_BB_PER_100", "EV_BB_PER_100_NO_WALK", "CUST_EV_NODE"] {
        let cell = &stats_pending["stats"][k];
        assert_eq!(cell["ev_pending"], true, "{k} must mark ev_pending: {cell}");
        assert!(cell["value"].is_null(), "{k} pending value must be null: {cell}");
        assert!(cell["ev_net_bb_total"].is_null(), "{k} pending ev_net_bb_total must be null: {cell}");
        assert!(cell["ev_from_node_bb_total"].is_null(), "{k} pending ev_from_node_bb_total must be null: {cell}");
    }

    let prev_pending = call_db_raw(
        pd_preview_stat_json,
        ro_handle,
        json!({
            "player_id": alpha_pid,
            "mode": "expression",
            "expression": { "formula": "EVFromNodeBB(VPIP)" }
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(prev_pending["ok"], true, "{prev_pending}");
    assert_eq!(prev_pending["ev_backfill_pending"], true, "{prev_pending}");
    assert_eq!(prev_pending["stat"]["ev_pending"], true, "{prev_pending}");
    assert!(prev_pending["stat"]["value"].is_null(), "{prev_pending}");
    assert!(prev_pending["stat"]["ev_from_node_bb_total"].is_null(), "{prev_pending}");
    pd_close_db(ro_handle);

    // Compact via RW handle -> verify EV restored and dynamic cohort succeeds on clean CSR.
    let rw_handle = pd_open_db(c_db_path.as_ptr(), 0);
    assert!(!rw_handle.is_null());
    let cmp_ptr = pd_compact_db_json(rw_handle);
    let cmp_s = unsafe { CStr::from_ptr(cmp_ptr) }.to_str().unwrap().to_string();
    pd_free_string(cmp_ptr);
    let cmp_v: Value = serde_json::from_str(&cmp_s).unwrap();
    assert_eq!(cmp_v["ok"], true, "{cmp_v}");

    let stats_clean = call_db_raw(
        pd_eval_stats_json,
        rw_handle,
        json!({
            "player_id": alpha_pid,
            "config_path": cfg_path.to_string_lossy(),
            "stat_ids": ["EV_BB_PER_100", "EV_BB_PER_100_NO_WALK", "CUST_EV_NODE"],
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(stats_clean["ev_backfill_pending"], false, "{stats_clean}");
    for k in ["EV_BB_PER_100", "EV_BB_PER_100_NO_WALK", "CUST_EV_NODE"] {
        assert!(
            stats_clean["stats"][k]["value"].is_f64(),
            "{k} post-compact value must be populated: {stats_clean}"
        );
        assert!(
            stats_clean["stats"][k].get("ev_pending").is_none(),
            "{k} clean result must omit ev_pending: {stats_clean}"
        );
    }

    // 2. R13-P2-05 (FFI): Dynamic hands-only cohort succeeds cleanly on valid CSR,
    //    then fails closed without saving on corrupted player_csr.idx.
    let cohort_ok = call_db_raw(
        pd_eval_dynamic_cohort_json,
        rw_handle,
        json!({
            "name": "CleanHandsCohort",
            "rule": { "type": "hands", "op": ">=", "value": 1 },
            "save": true
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(cohort_ok["ok"], true, "{cohort_ok}");
    assert!(
        cohort_ok["cohort"]["players_matched"].as_u64().unwrap_or(0) >= 2,
        "{cohort_ok}"
    );
    pd_close_db(rw_handle);

    let mut segs: Vec<PathBuf> = std::fs::read_dir(db_path.join("segments"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("player_csr.idx").is_file())
        .collect();
    segs.sort();
    let idx_p = segs[0].join("player_csr.idx");
    let mut bytes = std::fs::read(&idx_p).unwrap();
    let pid_le = alpha_pid.to_le_bytes();
    for chunk in bytes.chunks_exact_mut(24) {
        if chunk[..8] == pid_le {
            chunk[16..20].fill(0);
        }
    }
    std::fs::write(&idx_p, bytes).unwrap();

    let rw_corrupt = pd_open_db(c_db_path.as_ptr(), 0);
    assert!(!rw_corrupt.is_null());
    let cohort_bad = call_db_raw(
        pd_eval_dynamic_cohort_json,
        rw_corrupt,
        json!({
            "name": "MustNotPersistCorruptCohort",
            "rule": { "type": "hands", "op": ">=", "value": 1 },
            "save": true
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(
        cohort_bad["ok"], false,
        "R13-P2-05 dynamic hands-only cohort must fail on corrupt CSR: {cohort_bad}"
    );
    pd_close_db(rw_corrupt);

    let ro_check = Database::open_read_only(&db_path).unwrap();
    assert!(
        !ro_check
            .list_cohorts()
            .unwrap()
            .iter()
            .any(|c| c.name == "MustNotPersistCorruptCohort"),
        "R13-P2-05 failed cohort evaluation must not persist cohort"
    );
}

#[test]
fn r15_ffi_aliases_and_pending_ev_complete_gate() {
    let dir = std::env::temp_dir().join(format!("pd_ffi_r15_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = TempDir(dir.clone());

    let db_path = dir.join("ffi_r15.pddb");
    let hidden = "\
PokerStars Hand #6501: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:00 UTC
Table 'R15Ev' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Ah]
Alpha: raises $99.50 to $100.00 and is all-in
Bravo: calls $99.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [Kd]
*** SHOW DOWN ***
Alpha: shows [As Ah] (a pair of Aces)
Bravo: mucks hand
Bravo collected $198.00 from pot
*** SUMMARY ***
Total pot $200.00 | Rake $2.00
";
    let revealed = hidden.replace("Bravo: mucks hand", "Bravo: shows [Ks Kh] (a pair of Kings)");
    let alpha_pid;
    let hand_uid;
    {
        let mut db = Database::open_or_create(&db_path).unwrap();
        let h1 = canonicalize_and_verify(parse_hand_auto(hidden).unwrap(), 1, 1).unwrap();
        let h2 = canonicalize_and_verify(parse_hand_auto(&revealed).unwrap(), 2, 1).unwrap();
        db.ingest_hands("h1.txt", vec![h1], vec![]).unwrap();
        db.ingest_hands("h2.txt", vec![h2], vec![]).unwrap();
        alpha_pid = db
            .resolve_player_id(pd_model::Room::PokerStars, "Alpha")
            .unwrap()
            .unwrap();
        hand_uid = 1;
    }

    // Legacy manifest without ev_overlay_committed_count/pending opened RO -> ev_pending=true.
    let manifest_p = db_path.join("manifest.json");
    let mut mf: Value = serde_json::from_slice(&std::fs::read(&manifest_p).unwrap()).unwrap();
    if let Some(obj) = mf.as_object_mut() {
        obj.remove("ev_overlay_committed_count");
        obj.remove("ev_overlay_backfill_pending");
    }
    std::fs::write(&manifest_p, serde_json::to_vec_pretty(&mf).unwrap()).unwrap();

    // Setup config.sqlite with:
    //  - corrupt alias -> R14-P2-01
    //  - portable room alias + room_id alias -> R14-P2-02
    //  - custom EV-predicate plain stat -> R14-P2-07
    let bad_cfg = dir.join("cfg_bad.sqlite");
    {
        let mut cfg = GlobalConfigStore::open_or_create(&bad_cfg).unwrap();
        cfg.upsert_alias("BrokenAlias", "{bad json").unwrap();
    }
    let bad_req = CString::new(json!({ "config_path": bad_cfg.to_string_lossy() }).to_string()).unwrap();
    let bad_ptr = pd_list_aliases_json(bad_req.as_ptr());
    let bad_resp: Value = {
        let s = unsafe { CStr::from_ptr(bad_ptr) }.to_str().unwrap().to_string();
        pd_free_string(bad_ptr);
        serde_json::from_str(&s).unwrap()
    };
    assert_eq!(
        bad_resp["ok"], false,
        "R14-P2-01 pd_list_aliases_json must fail closed on corrupt alias JSON: {bad_resp}"
    );

    let cfg_path = dir.join("cfg_ok.sqlite");
    let room_id_u8 = pd_model::Room::PokerStars as u8;
    {
        let mut cfg = GlobalConfigStore::open_or_create(&cfg_path).unwrap();
        cfg.upsert_alias(
            "PortRoomStr",
            &json!([{ "room": "pokerstars", "player_name": "Alpha" }]).to_string(),
        )
        .unwrap();
        cfg.upsert_alias(
            "PortRoomId",
            &json!([{ "room_id": room_id_u8, "player_name": "Alpha" }]).to_string(),
        )
        .unwrap();
        cfg.upsert_alias("LegIdAlias", "[1]").unwrap();
        cfg.upsert_custom_stat(
            "CUST_EV_PRED",
            "Custom EV Pred",
            "EV",
            &json!({
                "kind": "plain",
                "plain": {
                    "id": "CUST_EV_PRED",
                    "scope": "preflop",
                    "field_comparisons": ["ev_net_bb < 0"]
                }
            })
            .to_string(),
        )
        .unwrap();
    }

    let ok_list_req = CString::new(json!({ "config_path": cfg_path.to_string_lossy() }).to_string()).unwrap();
    let ok_list_ptr = pd_list_aliases_json(ok_list_req.as_ptr());
    let ok_list_resp: Value = {
        let s = unsafe { CStr::from_ptr(ok_list_ptr) }.to_str().unwrap().to_string();
        pd_free_string(ok_list_ptr);
        serde_json::from_str(&s).unwrap()
    };
    assert_eq!(ok_list_resp["ok"], true, "{ok_list_resp}");
    assert_eq!(ok_list_resp["count"], 3);

    let c_db_path = CString::new(db_path.to_string_lossy().as_bytes()).unwrap();
    let ro_handle = pd_open_db(c_db_path.as_ptr(), 1);
    assert!(!ro_handle.is_null());

    // R14-P2-02: Portable room string vs room_id resolve identically & evaluate same stats
    let res_str = call_db_raw(
        pd_resolve_alias_json,
        ro_handle,
        json!({ "alias_name": "PortRoomStr", "config_path": cfg_path.to_string_lossy() })
            .to_string()
            .as_bytes(),
    );
    let res_id = call_db_raw(
        pd_resolve_alias_json,
        ro_handle,
        json!({ "alias_name": "PortRoomId", "config_path": cfg_path.to_string_lossy() })
            .to_string()
            .as_bytes(),
    );
    assert_eq!(res_str["ok"], true, "{res_str}");
    assert_eq!(res_id["ok"], true, "{res_id}");
    assert_eq!(res_str["player_ids"], json!([alpha_pid]), "{res_str}");
    assert_eq!(res_str["player_ids"], res_id["player_ids"]);

    let ev_str_alias = call_db_raw(
        pd_eval_stats_json,
        ro_handle,
        json!({
            "alias_name": "PortRoomStr",
            "config_path": cfg_path.to_string_lossy(),
            "stat_ids": ["HANDS", "VPIP", "CUST_EV_PRED"]
        })
        .to_string()
        .as_bytes(),
    );
    let ev_id_alias = call_db_raw(
        pd_eval_stats_json,
        ro_handle,
        json!({
            "alias_name": "PortRoomId",
            "config_path": cfg_path.to_string_lossy(),
            "stat_ids": ["HANDS", "VPIP", "CUST_EV_PRED"]
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(ev_str_alias["stats"]["HANDS"]["actions"], 1);
    assert_eq!(ev_str_alias["stats"], ev_id_alias["stats"]);
    // R14-P2-07 on EV-predicate custom stat: zeroes sample counts during pending EV!
    assert_eq!(ev_str_alias["stats"]["CUST_EV_PRED"]["actions"], 0);
    assert_eq!(ev_str_alias["stats"]["CUST_EV_PRED"]["opps"], 0);
    assert!(ev_str_alias["stats"]["CUST_EV_PRED"]["value"].is_null());
    assert_eq!(ev_str_alias["stats"]["CUST_EV_PRED"]["ev_pending"], true);

    // R14-P2-05: pd_inspect_cell_json withholds all EV fields across stat/extended/histograms/matrix/categories/diagram/drilldown
    for sid in ["EV_BB_PER_100_NO_WALK", "VPIP", "CUST_EV_PRED"] {
        let insp = call_db_raw(
            pd_inspect_cell_json,
            ro_handle,
            json!({
                "player_id": alpha_pid,
                "config_path": cfg_path.to_string_lossy(),
                "stat_id": sid,
                "hand_set": "action",
                "include_hands": true,
                "limit": 10
            })
            .to_string()
            .as_bytes(),
        );
        assert_eq!(insp["ok"], true, "{sid}: {insp}");
        assert_eq!(insp["ev_pending"], true, "{sid}");
        assert_eq!(insp["distribution"]["ev_pending"], true, "{sid}");
        assert_eq!(insp["distribution"]["stat"]["ev_pending"], true, "{sid}");
        assert!(insp["distribution"]["stat"]["ev_net_bb_total"].is_null(), "{sid}");
        assert!(insp["distribution"]["stat"]["ev_from_node_bb_total"].is_null(), "{sid}");
        assert!(insp["distribution"]["extended"]["weak_ev_bb_sum"].is_null(), "{sid}");
        if sid != "VPIP" {
            assert!(insp["distribution"]["stat"]["value"].is_null(), "{sid}");
        }
        if sid == "CUST_EV_PRED" {
            assert_eq!(insp["distribution"]["stat"]["actions"], 0);
            assert_eq!(insp["distribution"]["stat"]["opps"], 0);
            assert_eq!(insp["drilldown"]["hands"].as_array().unwrap().len(), 0);
        } else {
            let dd_hands = insp["drilldown"]["hands"].as_array().unwrap();
            assert!(!dd_hands.is_empty(), "{sid} expected VPIP/EV action hands");
            assert_eq!(insp["drilldown"]["ev_pending"], true);
            for h in dd_hands {
                assert!(h["ev_net_bb"].is_null(), "{sid} drilldown leaked ev_net_bb: {h}");
                assert!(h["ev_from_node_bb"].is_null(), "{sid} drilldown leaked ev_from_node_bb: {h}");
            }
        }
        for h in insp["distribution"]["histograms"].as_array().unwrap() {
            for b in h["buckets"].as_array().unwrap() {
                assert!(b["ev_from_node_bb_sum"].is_null(), "{sid}: {b}");
            }
        }
        for c in insp["distribution"]["matrix"]["cells"].as_array().unwrap() {
            assert!(c["ev_bb_sum"].is_null());
            assert!(c["action_ev_bb_sum"].is_null());
        }
        for c in insp["distribution"]["categories"]["categories"].as_array().unwrap() {
            assert!(c["ev_bb_sum"].is_null());
            assert!(c["action_ev_bb_sum"].is_null());
        }
        for cls in insp["distribution"]["postflop_diagram"]["classes"].as_array().unwrap() {
            assert!(cls["ev_from_node_bb_sum"].is_null());
        }
    }

    // R14-P2-06: pd_get_hand_json withholds seat EV while pending
    let hand_ptr = pd_get_hand_json(ro_handle, hand_uid);
    let hand_resp: Value = {
        let s = unsafe { CStr::from_ptr(hand_ptr) }.to_str().unwrap().to_string();
        pd_free_string(hand_ptr);
        serde_json::from_str(&s).unwrap()
    };
    assert_eq!(hand_resp["ok"], true, "{hand_resp}");
    assert_eq!(hand_resp["hand"]["ev_pending"], true, "{hand_resp}");
    for seat in hand_resp["hand"]["seats"].as_array().unwrap() {
        assert_eq!(seat["ev_pending"], true, "{seat}");
        assert!(seat["ev_net_units"].is_null(), "{seat}");
        assert!(seat["ev_net_bb"].is_null(), "{seat}");
        assert!(seat["ev_diff_bb"].is_null(), "{seat}");
    }

    // R14-P2-07: pd_preview_stat_json plain EV-predicate returns 0 actions/opps and empty sample hands when pending
    let prev_pend = call_db_raw(
        pd_preview_stat_json,
        ro_handle,
        json!({
            "player_id": alpha_pid,
            "mode": "plain",
            "plain": {
                "scope": "preflop",
                "field_comparisons": ["ev_from_node_bb > -500"]
            }
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(prev_pend["ok"], true, "{prev_pend}");
    assert_eq!(prev_pend["ev_pending"], true, "{prev_pend}");
    assert_eq!(prev_pend["stat"]["ev_pending"], true, "{prev_pend}");
    assert!(prev_pend["stat"]["value"].is_null(), "{prev_pend}");
    assert_eq!(prev_pend["stat"]["actions"], 0, "{prev_pend}");
    assert_eq!(prev_pend["stat"]["opps"], 0, "{prev_pend}");
    assert_eq!(prev_pend["action_total"], 0, "{prev_pend}");
    assert_eq!(prev_pend["action_hands"].as_array().unwrap().len(), 0, "{prev_pend}");

    // R14-P2-08: dynamic cohort must fail closed on EV metrics/stats & boolean wrappers while pending,
    // while allowing non-EV net_bb rules cleanly.
    for ev_rule in [
        json!({ "type": "stat", "stat_id": "HANDS", "metric": "ev_net_bb", "op": "==", "value": 0, "min_opps": 1 }),
        json!({ "type": "stat", "stat_id": "HANDS", "metric": "ev_from_node_bb", "op": "==", "value": 0, "min_opps": 1 }),
        json!({ "type": "stat", "stat_id": "EV_BB_PER_100", "metric": "value", "op": ">", "value": 0, "min_opps": 1 }),
        json!({ "type": "not", "rule": { "type": "stat", "stat_id": "HANDS", "metric": "ev_net_bb", "op": "==", "value": 0, "min_opps": 1 } }),
        json!({ "type": "any", "rules": [{ "type": "hands", "op": ">=", "value": 1 }, { "type": "stat", "stat_id": "HANDS", "metric": "ev_net_bb", "op": "==", "value": 0, "min_opps": 1 }] }),
    ] {
        let r = call_db_raw(
            pd_eval_dynamic_cohort_json,
            ro_handle,
            json!({ "name": "PendingEvCohortBad", "rule": ev_rule, "save": false })
                .to_string()
                .as_bytes(),
        );
        assert_eq!(r["ok"], false, "R14-P2-08 EV cohort rule must fail while pending: {r}");
    }
    let non_ev_coh = call_db_raw(
        pd_eval_dynamic_cohort_json,
        ro_handle,
        json!({
            "name": "PendingNetOk",
            "rule": { "type": "stat", "stat_id": "HANDS", "metric": "net_bb", "op": "<", "value": 0, "min_opps": 1 },
            "save": false
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(non_ev_coh["ok"], true, "{non_ev_coh}");
    assert_eq!(non_ev_coh["cohort"]["member_ids"], json!([alpha_pid]));
    pd_close_db(ro_handle);

    // Compact -> verify clean EV restored everywhere AND R14-P2-03 missing `players` table fails closed
    let rw_handle = pd_open_db(c_db_path.as_ptr(), 0);
    let cmp_ptr = pd_compact_db_json(rw_handle);
    pd_free_string(cmp_ptr);

    let prev_clean = call_db_raw(
        pd_preview_stat_json,
        rw_handle,
        json!({
            "player_id": alpha_pid,
            "mode": "plain",
            "plain": {
                "scope": "preflop",
                "field_comparisons": ["ev_from_node_bb > -500"]
            }
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(prev_clean["ev_pending"], false, "{prev_clean}");
    assert_eq!(prev_clean["stat"]["actions"], 1, "{prev_clean}");
    assert_eq!(prev_clean["stat"]["opps"], 1, "{prev_clean}");
    assert!(prev_clean["action_hands"][0]["ev_net_bb"].is_f64());

    let coh_ev_clean = call_db_raw(
        pd_eval_dynamic_cohort_json,
        rw_handle,
        json!({
            "name": "CleanEvGt0",
            "rule": { "type": "stat", "stat_id": "HANDS", "metric": "ev_net_bb", "op": ">", "value": 0, "min_opps": 1 },
            "save": true
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(coh_ev_clean["ok"], true, "{coh_ev_clean}");
    assert_eq!(coh_ev_clean["cohort"]["member_ids"], json!([alpha_pid]));
    let coh_ev_eq0 = call_db_raw(
        pd_eval_dynamic_cohort_json,
        rw_handle,
        json!({
            "name": "CleanEvEq0",
            "rule": { "type": "stat", "stat_id": "HANDS", "metric": "ev_net_bb", "op": "==", "value": 0, "min_opps": 1 },
            "save": false
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(coh_ev_eq0["ok"], true, "{coh_ev_eq0}");
    assert_eq!(coh_ev_eq0["cohort"]["member_ids"], json!([]));

    // R15-P2-01 & R15-P2-02: Verify portable alias precedence (`player_name` > `"name": null`, `room_id: 0` + valid `room`)
    // AND raw C ABI iterator pending-EV redaction (`EV_NET_UNITS_PENDING`, `pf_flags::EV_PENDING`) vs post-compaction EV.
    {
        extern "C" fn collect_ph(
            items: *const PdPlayerHandBatchItem,
            count: usize,
            ud: *mut std::ffi::c_void,
        ) -> i32 {
            let out = unsafe { &mut *(ud as *mut Vec<PlayerHandRec>) };
            let slice = unsafe { std::slice::from_raw_parts(items, count) };
            for it in slice {
                out.push(it.player);
            }
            0
        }
        extern "C" fn collect_h(
            items: *const PdHandBatchItem,
            count: usize,
            ud: *mut std::ffi::c_void,
        ) -> i32 {
            let out = unsafe { &mut *(ud as *mut Vec<PlayerHandRec>) };
            let slice = unsafe { std::slice::from_raw_parts(items, count) };
            for it in slice {
                let ps = unsafe { std::slice::from_raw_parts(it.players, it.player_count as usize) };
                out.extend_from_slice(ps);
            }
            0
        }
        extern "C" fn collect_hv2(
            items: *const PdHandBatchItemV2,
            count: usize,
            ud: *mut std::ffi::c_void,
        ) -> i32 {
            let out = unsafe { &mut *(ud as *mut Vec<PlayerHandRec>) };
            let slice = unsafe { std::slice::from_raw_parts(items, count) };
            for it in slice {
                let ps = unsafe { std::slice::from_raw_parts(it.players, it.player_count as usize) };
                out.extend_from_slice(ps);
            }
            0
        }

        // Open a fresh handle on `ro_handle` BEFORE compaction would be redundant: instead test clean state on `rw_handle`
        // AND test pending state on a separate temp pending DB so both branches of R15-P2-02 are verified end-to-end.
        let sum_clean_ptr = pd_db_summary_json(rw_handle);
        let sum_clean: Value = {
            let s = unsafe { CStr::from_ptr(sum_clean_ptr) }.to_str().unwrap().to_string();
            pd_free_string(sum_clean_ptr);
            serde_json::from_str(&s).unwrap()
        };
        assert_eq!(sum_clean["ev_pending"], false, "{sum_clean}");
        assert_eq!(sum_clean["ev_overlay_backfill_pending"], false, "{sum_clean}");

        let mut clean_ph: Vec<PlayerHandRec> = Vec::new();
        assert!(pd_iter_player_hands(rw_handle, alpha_pid, 16, Some(collect_ph), &mut clean_ph as *mut _ as *mut std::ffi::c_void) >= 1);
        assert!(clean_ph.iter().all(|r| r.ev_net_units != EV_NET_UNITS_PENDING && (r.preflop_flags & pf_flags::EV_PENDING) == 0));

        pd_close_db(rw_handle);

        // R15-P2-01 alias precedence on active DB (`"name": null`, `"player_name": "Alpha"`, `"player_id": 2`)
        {
            let mut db = Database::open_or_create(&db_path).unwrap();
            db.create_alias(
                "PrecedenceAlias",
                r#"[{"room":"pokerstars","room_id":0,"name":null,"player_name":"Alpha","player_id":2}]"#,
            )
            .unwrap();
        }
        let rw_reopen = pd_open_db(c_db_path.as_ptr(), 1);
        assert!(!rw_reopen.is_null());
        let prec_res = call_db_raw(
            pd_resolve_alias_json,
            rw_reopen,
            json!({ "alias_name": "PrecedenceAlias" }).to_string().as_bytes(),
        );
        assert_eq!(prec_res["ok"], true, "{prec_res}");
        assert_eq!(prec_res["player_ids"], json!([alpha_pid]), "R15-P2-01 must resolve Alpha, not player_id=2: {prec_res}");
        pd_close_db(rw_reopen);

        // R15-P2-02 pending DB iterator redaction test across all raw iterators + pd_db_summary_json
        let p_dir = TempDir(std::env::temp_dir().join(format!("pd_ffi_r15_p202_pend_{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&p_dir.0);
        std::fs::create_dir_all(&p_dir.0).unwrap();
        let pend_path = p_dir.0.join("pend.pddb");
        {
            let mut pdb = Database::open_or_create(&pend_path).unwrap();
            let raw_h1 = "\
PokerStars Hand #8995001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC
Table 'Pnd' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Kd]
Alpha: raises $99.50 to $100.00 and is all-in
Bravo: calls $99.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
*** SHOW DOWN ***
Alpha: shows [As Kd]
Bravo: shows [Qh Qc]
Bravo collected $200.00 from pot
*** SUMMARY ***
Total pot $200.00 | Rake $0";
            let c1 = canonicalize_and_verify(parse_hand_auto(raw_h1).unwrap(), 1, 1).unwrap();
            pdb.ingest_hands("h1.txt", vec![c1], vec![]).unwrap();
            let raw_h2 = raw_h1.replace("*** SHOW DOWN ***\nAlpha: shows [As Kd]\nBravo: shows [Qh Qc]", "*** SHOW DOWN ***\nAlpha: shows [As Kd]\nBravo: shows [Qs Qd]");
            // Simulate exposed hole card overlay forcing pending EV backfill flag in manifest
            let mf_p = pend_path.join("manifest.json");
            let mut mf: Value = serde_json::from_slice(&std::fs::read(&mf_p).unwrap()).unwrap();
            mf["ev_overlay_backfill_pending"] = json!(true);
            std::fs::write(&mf_p, serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
            let _ = raw_h2;
        }
        let c_pend = CString::new(pend_path.to_string_lossy().as_bytes()).unwrap();
        let pend_h = pd_open_db(c_pend.as_ptr(), 1);
        assert!(!pend_h.is_null());
        let sum_pend_ptr = pd_db_summary_json(pend_h);
        let sum_pend: Value = {
            let s = unsafe { CStr::from_ptr(sum_pend_ptr) }.to_str().unwrap().to_string();
            pd_free_string(sum_pend_ptr);
            serde_json::from_str(&s).unwrap()
        };
        assert_eq!(sum_pend["ev_pending"], true, "{sum_pend}");
        assert_eq!(sum_pend["ev_overlay_backfill_pending"], true, "{sum_pend}");

        let mut pend_ph: Vec<PlayerHandRec> = Vec::new();
        assert!(pd_iter_player_hands(pend_h, alpha_pid, 16, Some(collect_ph), &mut pend_ph as *mut _ as *mut std::ffi::c_void) >= 1);
        assert!(pend_ph.iter().all(|r| r.ev_net_units == EV_NET_UNITS_PENDING && (r.preflop_flags & pf_flags::EV_PENDING) != 0));
        let mut pend_h_all: Vec<PlayerHandRec> = Vec::new();
        assert!(pd_iter_hands(pend_h, -1, 0, 16, Some(collect_h), &mut pend_h_all as *mut _ as *mut std::ffi::c_void) >= 1);
        assert!(pend_h_all.iter().all(|r| r.ev_net_units == EV_NET_UNITS_PENDING && (r.preflop_flags & pf_flags::EV_PENDING) != 0));
        let mut pend_hv2: Vec<PlayerHandRec> = Vec::new();
        assert!(pd_iter_hands_filtered(pend_h, alpha_pid, -1, 0, 16, Some(collect_hv2), &mut pend_hv2 as *mut _ as *mut std::ffi::c_void) >= 1);
        assert!(pend_hv2.iter().all(|r| r.ev_net_units == EV_NET_UNITS_PENDING && (r.preflop_flags & pf_flags::EV_PENDING) != 0));
        pd_close_db(pend_h);
    }

    // R14-P2-03: Drop `players` table and ensure pd_resolve_alias_json errors instead of ok:true with null metadata
    {
        let mut db = Database::open_or_create(&db_path).unwrap();
        db.debug_drop_players_table().unwrap();
    }
    let broken_ro = pd_open_db(c_db_path.as_ptr(), 1);
    assert!(!broken_ro.is_null());
    let res_broken = call_db_raw(
        pd_resolve_alias_json,
        broken_ro,
        json!({ "alias_name": "LegIdAlias", "config_path": cfg_path.to_string_lossy() })
            .to_string()
            .as_bytes(),
    );
    assert_eq!(
        res_broken["ok"], false,
        "R14-P2-03 pd_resolve_alias_json must fail when players table is missing: {res_broken}"
    );
    pd_close_db(broken_ro);
}
