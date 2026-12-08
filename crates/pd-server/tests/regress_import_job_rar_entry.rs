//! Server import job (`POST /api/import/start`) of an externally extracted archive (.rar) with one
//! damaged entry. A fake `7zz` shell script (first on PATH) stands in for the real extractor, so no
//! external tool is needed. This file is its own test binary: PATH is set before the extractor
//! lookup is cached. Unix only.
#![cfg(unix)]

use axum::extract::State;
use axum::Json;
use pd_server::handlers_db::{start_import_job, ImportRequest};
use pd_server::{AppState, ServerConfig};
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

/// Puts a fake `7zz` first on PATH: it extracts `good.txt` (one hand). For an archive whose path
/// contains `healthy` it exits 0; otherwise it also writes the damaged `c.txt`, reports
/// `CRC Failed : c.txt` and exits 2, as 7-Zip does.
fn install_fake_extractor() {
    INIT.call_once(|| {
        let bin = std::env::temp_dir().join(format!("pd_regress_job_rar_bin_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&bin);
        std::fs::create_dir_all(&bin).unwrap();
        let script = bin.join("7zz");
        let text = format!(
            "#!/bin/sh\nd=''\nfor a in \"$@\"; do case \"$a\" in -o*) d=\"${{a#-o}}\";; esac; done\n\
             cat > \"$d/good.txt\" <<'EOT'\n{HAND}EOT\n\
             case \"$*\" in *healthy*) exit 0;; esac\n\
             printf 'bad\\n' > \"$d/c.txt\"\n\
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

/// Runs the import job over `archive` and returns (status, hands_parsed, warnings).
fn run_job(tag: &str, archive: &str) -> (String, u64, Vec<String>) {
    let dir = std::env::temp_dir().join(format!("pd_regress_job_rar_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = Dir(dir.clone());
    let src = dir.join(archive);
    std::fs::write(&src, b"Rar!fake").unwrap();
    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    state.open_or_create_db(&dir.join("t.pddb"), true, true).unwrap();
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

// IMP-101 follow-up: the import job reports the damaged entry of a rar like it does for a zip entry.
#[test]
fn job_rar_damaged_entry_is_reported_in_warnings() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    install_fake_extractor();
    let (status, hands, warnings) = run_job("damaged", "crc.rar");
    assert_eq!(status, "done");
    assert_eq!(hands, 1, "the good entry must be imported");
    let entry: Vec<&String> = warnings
        .iter()
        .filter(|w| w.contains("Ошибка в записи архива") && w.contains("c.txt"))
        .collect();
    assert_eq!(entry.len(), 1, "damaged entry must be reported once: {warnings:?}");
}

// IMP-101 follow-up: a healthy externally extracted archive gives no warning.
#[test]
fn job_rar_healthy_archive_has_no_warning() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    install_fake_extractor();
    let (status, hands, warnings) = run_job("healthy", "healthy.rar");
    assert_eq!(status, "done");
    assert_eq!(hands, 1);
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
}
