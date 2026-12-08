use crate::handlers_auto_import::{
    run_auto_import_cycle, AutoImportConfig, AutoImportFolderConfig,
};
use crate::{AppState, ServerConfig};
use pd_storage::SETTING_AUTO_IMPORT_CONFIG;
use std::path::PathBuf;
use std::sync::Arc;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const SUMMARY: &str = "\
Tournament #555, Spin&Gold #4, Hold'em No Limit
Buy-in: $10
3 Players
Total Prize Pool: $100
Tournament started 2026/11/09 05:11:51
1st : Hero, $80
2nd : Villain1, $20
You finished in 1st place.
";

fn setup(tag: &str) -> (Dir, Arc<AppState>, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "pd_server_regress_handless_{tag}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let watch = dir.join("watch");
    std::fs::create_dir_all(&watch).unwrap();
    let guard = Dir(dir.clone());
    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    state
        .open_or_create_db(&dir.join("t.pddb"), true, true)
        .unwrap();
    let cfg = AutoImportConfig {
        enabled: true,
        poll_interval_secs: 15,
        folders: vec![AutoImportFolderConfig {
            id: "f1".into(),
            path: watch.display().to_string(),
            label: String::new(),
            enabled: true,
            target_db_path: None,
            store_raw_text: true,
            rename_hero_to: None,
        }],
    };
    state
        .global_config
        .lock()
        .unwrap()
        .set_setting(SETTING_AUTO_IMPORT_CONFIG, &serde_json::to_string(&cfg).unwrap())
        .unwrap();
    (guard, state, watch)
}

fn uploads(state: &AppState) -> usize {
    let (_, db) = state.active_db().unwrap();
    let n = db.read().unwrap().list_uploads().unwrap().len();
    n
}

fn folder_error(state: &AppState) -> Option<String> {
    let st = state.auto_import.status.lock().unwrap();
    st.folder_stats.get("f1").and_then(|f| f.last_error.clone())
}

// IM2-101: a hand-less (summary-only) file is imported once, then skipped while unchanged.
#[test]
fn summary_only_file_is_marked_seen_after_first_scan() {
    let (_g, state, watch) = setup("seen");
    std::fs::write(watch.join("GG20261109 - Tournament #555.txt"), SUMMARY).unwrap();

    let first = run_auto_import_cycle(&state, true);
    assert!(first.ran);
    assert_eq!(first.files_processed, 1);
    assert_eq!(uploads(&state), 1);

    for _ in 0..2 {
        let again = run_auto_import_cycle(&state, true);
        assert_eq!(again.files_processed, 0, "unchanged summary was re-imported");
        assert_eq!(uploads(&state), 1, "empty upload added on re-scan");
        assert_eq!(folder_error(&state), None, "standing folder error");
    }
}

// IM2-101: a changed hand-less file is taken again.
#[test]
fn changed_summary_only_file_is_imported_again() {
    let (_g, state, watch) = setup("changed");
    let f = watch.join("GG20261109 - Tournament #555.txt");
    std::fs::write(&f, SUMMARY).unwrap();
    assert_eq!(run_auto_import_cycle(&state, true).files_processed, 1);
    assert_eq!(run_auto_import_cycle(&state, true).files_processed, 0);

    std::fs::write(&f, format!("{SUMMARY}Tournament finished\n")).unwrap();
    assert_eq!(run_auto_import_cycle(&state, true).files_processed, 1);
    assert_eq!(run_auto_import_cycle(&state, true).files_processed, 0);
}
