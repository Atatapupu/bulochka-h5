//! Auto-import of an externally extracted archive (.rar) with one damaged entry.
//! A fake `7zz` shell script (first on PATH) stands in for the real extractor, so no
//! external tool is needed. This file is its own test binary: PATH is set before the
//! extractor lookup is cached. Unix only.
#![cfg(unix)]

use pd_server::handlers_auto_import::{
    run_auto_import_cycle, AutoImportConfig, AutoImportFolderConfig,
};
use pd_server::{AppState, ServerConfig};
use pd_storage::SETTING_AUTO_IMPORT_CONFIG;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};

static INIT: Once = Once::new();
static LOCK: Mutex<()> = Mutex::new(());

const HAND: &str = "PokerStars Hand #9100001: Tournament #77701, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/12/01 21:30:00 UTC
Table '77701 1' 6-max Seat #1 is the button
Seat 1: Opener (10000 in chips)
Seat 2: VychHero (10000 in chips)
Opener: posts small blind 50
VychHero: posts big blind 100
*** HOLE CARDS ***
Dealt to VychHero [As Kd]
Opener: folds
Uncalled bet (50) returned to VychHero
VychHero collected 100 from pot
*** SUMMARY ***
";

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Puts a fake `7zz` first on PATH: it extracts `good.txt` (one hand), also writes the
/// damaged `c.txt`, reports `CRC Failed : c.txt` and exits 2, as 7-Zip does.
fn install_fake_extractor() {
    INIT.call_once(|| {
        let bin = std::env::temp_dir().join(format!("pd_regress_rar_entry_bin_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&bin);
        std::fs::create_dir_all(&bin).unwrap();
        let script = bin.join("7zz");
        let text = format!(
            "#!/bin/sh\nd=''\nfor a in \"$@\"; do case \"$a\" in -o*) d=\"${{a#-o}}\";; esac; done\n\
             cat > \"$d/good.txt\" <<'EOT'\n{HAND}EOT\nprintf 'bad\\n' > \"$d/c.txt\"\n\
             echo 'ERROR: CRC Failed : c.txt' >&2\nexit 2\n"
        );
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let old = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&old));
        // SAFETY: runs once before any extractor lookup; the other tests wait on LOCK.
        unsafe { std::env::set_var("PATH", std::env::join_paths(paths).unwrap()) };
    });
}

fn setup(tag: &str) -> (Dir, Arc<AppState>, PathBuf) {
    let dir = std::env::temp_dir().join(format!("pd_regress_rar_entry_{tag}_{}", std::process::id()));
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
    state.open_or_create_db(&dir.join("t.pddb"), true, true).unwrap();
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

fn folder_error(state: &AppState) -> Option<String> {
    let st = state.auto_import.status.lock().unwrap();
    st.folder_stats.get("f1").and_then(|f| f.last_error.clone())
}

// IMP-101 follow-up: the damaged entry of an externally extracted archive reaches the folder status.
#[test]
fn rar_damaged_entry_shows_in_folder_last_error() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    install_fake_extractor();
    let (_d, state, watch) = setup("visible");
    std::fs::write(watch.join("crc.rar"), b"Rar!fake").unwrap();

    let first = run_auto_import_cycle(&state, true);
    assert_eq!(first.hands_inserted, 1, "the good entry must be imported");
    let err = folder_error(&state).expect("damaged entry must be reported in the folder status");
    assert!(
        err.contains("Ошибка в записи архива") && err.contains("c.txt"),
        "unexpected folder error: {err}"
    );
}

// IMP-101 follow-up: reporting the damaged entry must not make the archive re-import on every poll.
#[test]
fn rar_damaged_entry_archive_is_marked_seen() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    install_fake_extractor();
    let (_d, state, watch) = setup("seen");
    std::fs::write(watch.join("crc.rar"), b"Rar!fake").unwrap();

    assert_eq!(run_auto_import_cycle(&state, true).files_processed, 1);
    for _ in 0..2 {
        let again = run_auto_import_cycle(&state, true);
        assert_eq!(again.files_processed, 0, "unchanged archive was opened again");
        assert_eq!(again.hands_inserted, 0);
    }
}
