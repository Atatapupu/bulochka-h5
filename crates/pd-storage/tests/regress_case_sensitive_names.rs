use pd_storage::*;
use std::path::PathBuf;

fn tmp(label: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("regress_case_{}_{}", label, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn set(id: &str) -> BulochkaStudySetRecord {
    BulochkaStudySetRecord {
        set_id: id.into(),
        name: id.into(),
        mode: "m".into(),
        subject_label: "s".into(),
        hero_player_id: 1,
        alias_id: None,
        focus_street: "".into(),
        stat_id: "".into(),
        remote_upload_id: "".into(),
        status: "done".into(),
        total_hands: 1,
        done_hands: 1,
        cached_hands: 0,
        failed_hands: 0,
        charged_hands: 0,
        error_text: "".into(),
        created_at: 100,
        updated_at: 100,
    }
}

// STM-1: deleting folder "docs" must not touch "Docs/Sub".
#[test]
fn delete_study_folder_keeps_case_variant_sibling_subfolder() {
    let d = tmp("folder_case");
    let mut s = BulochkaCabinetStore::open_or_create(d.join("c.sqlite")).unwrap();
    s.upsert_global_study_set(&set("s1"), "").unwrap();
    s.set_study_set_folder("s1", "Docs/Sub").unwrap();
    s.delete_study_folder("docs").unwrap();
    assert_eq!(s.list_study_folders().unwrap(), vec!["Docs", "Docs/Sub"]);
    assert_eq!(
        s.list_study_set_folders_map().unwrap().get("s1").map(String::as_str),
        Some("Docs/Sub")
    );
    let _ = std::fs::remove_dir_all(&d);
}

// STM-1: "a_b" must not act as a wildcard for "axb/..." and deleting a folder removes its own subfolders.
#[test]
fn delete_study_folder_removes_own_subtree_only() {
    let d = tmp("folder_subtree");
    let mut s = BulochkaCabinetStore::open_or_create(d.join("c.sqlite")).unwrap();
    s.upsert_global_study_set(&set("s1"), "").unwrap();
    s.upsert_global_study_set(&set("s2"), "").unwrap();
    s.set_study_set_folder("s1", "a_b/Sub").unwrap();
    s.set_study_set_folder("s2", "axb/Sub").unwrap();
    s.delete_study_folder("a_b").unwrap();
    assert_eq!(s.list_study_folders().unwrap(), vec!["axb", "axb/Sub"]);
    let map = s.list_study_set_folders_map().unwrap();
    assert_eq!(map.get("s1"), None);
    assert_eq!(map.get("s2").map(String::as_str), Some("axb/Sub"));
    let _ = std::fs::remove_dir_all(&d);
}

// STM-2 / SVD-2: upsert_alias returns the record it just wrote, not a case-variant.
#[test]
fn upsert_alias_returns_written_record_for_case_variant_name() {
    let d = tmp("alias_case");
    let mut c = GlobalConfigStore::open_or_create(d.join("cfg.sqlite")).unwrap();
    let a = c.upsert_alias("Foo", "[\"one\"]").unwrap();
    let b = c.upsert_alias("foo", "[\"two\"]").unwrap();
    assert_eq!(a.name, "Foo");
    assert_eq!(b.name, "foo");
    assert_eq!(b.members_json, "[\"two\"]");
    assert_ne!(a.alias_id, b.alias_id);
    // Re-upserting the exact same name updates in place.
    let b2 = c.upsert_alias("foo", "[\"three\"]").unwrap();
    assert_eq!(b2.alias_id, b.alias_id);
    assert_eq!(b2.members_json, "[\"three\"]");
    let _ = std::fs::remove_dir_all(&d);
}
