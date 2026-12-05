//! Regression tests for the JSON subject resolver shared by eval_stats, inspect_cell and preview_stat.

use super::*;
use serde_json::json;

fn empty_db(tag: &str) -> (Database, PathBuf) {
    let dir = std::env::temp_dir().join(format!("pd_ffi_regress_pid_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::open_or_create(dir.join("t.pddb")).unwrap();
    (db, dir)
}

// FFI-3: a present but invalid player_id must be an error, never the all-players aggregate.
#[test]
fn invalid_player_id_is_rejected_not_all_players() {
    let (db, dir) = empty_db("invalid");
    let bad = [
        json!(-1),
        json!(1.5),
        serde_json::from_str::<Value>("18446744073709551616").unwrap(),
        json!("abc"),
        json!("5"),
        json!(true),
        json!([1]),
    ];
    for v in bad {
        let res = resolve_subject_from_val(&db, &json!({ "player_id": v.clone() }));
        match res {
            Err(e) => assert!(e.contains("player_id"), "unclear error for {v}: {e}"),
            Ok(s) => panic!("player_id {v} resolved to {s:?} instead of an error"),
        }
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

// FFI-3: valid, absent and explicit-null player_id keep their behaviour.
#[test]
fn valid_absent_and_null_player_id_keep_behaviour() {
    let (db, dir) = empty_db("valid");
    assert_eq!(
        resolve_subject_from_val(&db, &json!({ "player_id": 7 })).unwrap(),
        Subject::player(7)
    );
    assert_eq!(
        resolve_subject_from_val(&db, &json!({})).unwrap(),
        Subject::AllPlayers
    );
    assert_eq!(
        resolve_subject_from_val(&db, &json!({ "player_id": null })).unwrap(),
        Subject::AllPlayers
    );
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
