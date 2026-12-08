//! Saving a custom stat through the C ABI (Python SDK `save_custom_stat`) must never shadow one of
//! the public built-in stats (`CORE_BUILTIN_STAT_IDS`).

use pokerdesk::{pd_free_string, pd_list_custom_stats_json, pd_save_custom_stat_json};
use serde_json::{json, Value};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;

fn call(f: extern "C" fn(*const c_char) -> *mut c_char, req: Value) -> Value {
    let c = CString::new(req.to_string()).unwrap();
    let ptr = f(c.as_ptr());
    assert!(!ptr.is_null());
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
    pd_free_string(ptr);
    serde_json::from_str(&s).unwrap()
}

fn save_req(cfg: &str, stat_id: &str) -> Value {
    json!({
        "config_path": cfg,
        "stat_id": stat_id,
        "name": "Mine",
        "kind": "plain",
        "plain": {
            "scope": "Flop",
            "is_pfa": true,
            "line_dsl": "pre:H.r -> pre:O1.c",
            "line_anchor": "Suffix",
            "action_kinds": ["bet"]
        }
    })
}

#[test]
fn save_custom_stat_rejects_core_builtin_ids_and_stores_nothing() {
    let dir = std::env::temp_dir().join(format!("pd_ffi_regress_custom_stat_id_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("config.sqlite").to_string_lossy().to_string();

    for id in ["VPIP", "vpip", "Pfr", "rfi_ep1", "rfi_ep2"] {
        let res = call(pd_save_custom_stat_json, save_req(&cfg, id));
        assert_eq!(res["ok"], false, "custom stat '{id}' must be rejected: it shadows a built-in ({res})");
    }
    let list = call(pd_list_custom_stats_json, json!({ "config_path": cfg }));
    assert_eq!(list["stats"].as_array().map(Vec::len), Some(0), "rejected stats must not be stored: {list}");

    // An id of the user's own is saved as before.
    let ok = call(pd_save_custom_stat_json, save_req(&cfg, "MY_FLOP_CBET"));
    assert_eq!(ok["ok"], true, "own id must be saved: {ok}");
    let list = call(pd_list_custom_stats_json, json!({ "config_path": cfg }));
    assert_eq!(list["stats"].as_array().map(Vec::len), Some(1));

    let _ = std::fs::remove_dir_all(&dir);
}
