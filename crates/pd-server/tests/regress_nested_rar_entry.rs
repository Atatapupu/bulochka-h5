//! A .rar that holds a .rar with one damaged entry: the damaged inner entry must be reported by the
//! server import job and by auto-import, like the damaged entry of a top-level .rar. A fake `7zz`
//! shell script (first on PATH) stands in for the real extractor, so no external tool is needed.
//! This file is its own test binary: PATH is set before the extractor lookup is cached. Unix only.
#![cfg(unix)]

use axum::extract::State;
use axum::Json;
use pd_server::handlers_auto_import::{
    run_auto_import_cycle, AutoImportConfig, AutoImportFolderConfig,
};
use pd_server::handlers_db::{start_import_job, ImportRequest};
use pd_server::{AppState, ServerConfig};
use pd_storage::SETTING_AUTO_IMPORT_CONFIG;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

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

/// Puts a fake `7zz` first on PATH. It decides by the archive name (the last argument):
/// - `inner.rar`: writes `good.txt` (hand 1) and the damaged `c.txt`, reports `CRC Failed : c.txt`,
///   exits 2, as 7-Zip does;
/// - `innerok.rar`: writes `good.txt`, exits 0;
/// - `outer.rar` / `outerok.rar`: writes the nested `inner.rar` / `innerok.rar` and `top.txt` (hand 2);
/// - `outer1.rar`: writes only the nested `inner.rar` (a single inner file).
fn install_fake_extractor() {
    INIT.call_once(|| {
        let bin = std::env::temp_dir().join(format!("pd_regress_nested_rar_bin_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&bin);
        std::fs::create_dir_all(&bin).unwrap();
        let script = bin.join("7zz");
        let hand2 = HAND.replace("9100001", "9100002");
        let text = format!(
            "#!/bin/sh\nd=''\nl=''\nfor a in \"$@\"; do case \"$a\" in -o*) d=\"${{a#-o}}\";; esac; l=\"$a\"; done\n\
             case \"$l\" in\n\
             */innerok.rar) cat > \"$d/good.txt\" <<'EOT'\n{HAND}EOT\nexit 0;;\n\
             */inner.rar) cat > \"$d/good.txt\" <<'EOT'\n{HAND}EOT\n\
             printf 'bad\\n' > \"$d/c.txt\"\necho 'ERROR: CRC Failed : c.txt' >&2\nexit 2;;\n\
             */outerok.rar) printf 'Rar!fake' > \"$d/innerok.rar\"\n\
             cat > \"$d/top.txt\" <<'EOT'\n{hand2}EOT\nexit 0;;\n\
             */outer1.rar) printf 'Rar!fake' > \"$d/inner.rar\"\nexit 0;;\n\
             */outer.rar) printf 'Rar!fake' > \"$d/inner.rar\"\n\
             cat > \"$d/top.txt\" <<'EOT'\n{hand2}EOT\nexit 0;;\n\
             esac\nexit 1\n"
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

fn new_state(dir: &std::path::Path) -> Arc<AppState> {
    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    state.open_or_create_db(&dir.join("t.pddb"), true, true).unwrap();
    state
}

/// Runs the import job over `archive` and returns (status, hands_parsed, warnings).
fn run_job(tag: &str, archive: &str) -> (String, u64, Vec<String>) {
    let dir = std::env::temp_dir().join(format!("pd_regress_nested_job_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = Dir(dir.clone());
    let src = dir.join(archive);
    std::fs::write(&src, b"Rar!fake").unwrap();
    let state = new_state(&dir);
    let req: ImportRequest =
        serde_json::from_value(serde_json::json!({ "path": src.display().to_string() })).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let job_id = rt
        .block_on(start_import_job(State(Arc::clone(&state)), Json(req)))
        .ok()
        .expect("import job must start")
        .0
        .job_id;
    let t0 = Instant::now();
    loop {
        let snap = state.import_jobs.get(&job_id).unwrap().snapshot();
        if snap.status != "running" {
            return (snap.status, snap.hands_parsed, snap.warnings);
        }
        assert!(t0.elapsed() < Duration::from_secs(60), "import job did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn entry_lines(warnings: &[String]) -> Vec<&String> {
    warnings
        .iter()
        .filter(|w| w.contains("Ошибка в записи архива") && w.contains("c.txt"))
        .collect()
}

/// Auto-import state over a watched folder that holds `archive` (the file is created here).
fn setup_auto(tag: &str, archive: &str) -> (Dir, Arc<AppState>) {
    let dir = std::env::temp_dir().join(format!("pd_regress_nested_auto_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let watch = dir.join("watch");
    std::fs::create_dir_all(&watch).unwrap();
    let guard = Dir(dir.clone());
    std::fs::write(watch.join(archive), b"Rar!fake").unwrap();
    let state = new_state(&dir);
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
    (guard, state)
}

fn folder_error(state: &AppState) -> Option<String> {
    let st = state.auto_import.status.lock().unwrap();
    st.folder_stats.get("f1").and_then(|f| f.last_error.clone())
}

// IMP-101 nested: job, rar holding a damaged rar plus a top-level file. Two inner files, one archive
// in the job: sub_threads = worker count, so the nested rar goes through the worker loop (when the
// machine allows more than one import thread).
#[test]
fn job_nested_rar_damaged_entry_is_reported_worker_loop() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    install_fake_extractor();
    let (status, hands, warnings) = run_job("worker", "outer.rar");
    assert_eq!(status, "done");
    assert_eq!(hands, 2, "inner good entry and top-level file must be imported");
    assert_eq!(entry_lines(&warnings).len(), 1, "damaged entry must be reported once: {warnings:?}");
}

// IMP-101 nested: job, rar holding only a damaged rar. One inner file: worker_n = 1, so the nested
// rar goes through the sequential loop.
#[test]
fn job_nested_rar_damaged_entry_is_reported_sequential_loop() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    install_fake_extractor();
    let (status, hands, warnings) = run_job("seq", "outer1.rar");
    assert_eq!(status, "done");
    assert_eq!(hands, 1, "inner good entry must be imported");
    assert_eq!(entry_lines(&warnings).len(), 1, "damaged entry must be reported once: {warnings:?}");
}

// IMP-101 nested: a rar holding a healthy rar gives no warning (both loops use the same arm).
#[test]
fn job_nested_rar_healthy_has_no_warning() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    install_fake_extractor();
    let (status, hands, warnings) = run_job("healthy", "outerok.rar");
    assert_eq!(status, "done");
    assert_eq!(hands, 2);
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
}

// IMP-101 nested: auto-import shows the warning in the scan that imported the archive (worker loop,
// single archive in the folder) and does not take the archive again on later scans.
#[test]
fn auto_nested_rar_damaged_entry_shows_once_and_is_seen() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    install_fake_extractor();
    let (_d, state) = setup_auto("worker", "outer.rar");
    let first = run_auto_import_cycle(&state, true);
    assert_eq!(first.hands_inserted, 2, "inner good entry and top-level file must be imported");
    let err = folder_error(&state).expect("damaged inner entry must be reported in the folder status");
    assert_eq!(err.matches("Ошибка в записи архива").count(), 1, "unexpected folder error: {err}");
    assert!(err.contains("c.txt"), "unexpected folder error: {err}");
    for _ in 0..2 {
        let again = run_auto_import_cycle(&state, true);
        assert_eq!(again.files_processed, 0, "unchanged archive was opened again");
        assert_eq!(again.hands_inserted, 0);
    }
}

// IMP-101 nested: same through the sequential loop (outer holds a single inner file).
#[test]
fn auto_nested_rar_damaged_entry_shows_in_sequential_loop() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    install_fake_extractor();
    let (_d, state) = setup_auto("seq", "outer1.rar");
    let first = run_auto_import_cycle(&state, true);
    assert_eq!(first.hands_inserted, 1);
    let err = folder_error(&state).expect("damaged inner entry must be reported in the folder status");
    assert_eq!(err.matches("Ошибка в записи архива").count(), 1, "unexpected folder error: {err}");
}

// IMP-101 nested: a rar holding a healthy rar leaves the folder status clean.
#[test]
fn auto_nested_rar_healthy_has_no_folder_error() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    install_fake_extractor();
    let (_d, state) = setup_auto("healthy", "outerok.rar");
    let first = run_auto_import_cycle(&state, true);
    assert_eq!(first.hands_inserted, 2);
    assert_eq!(folder_error(&state), None);
}
