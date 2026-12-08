//! Regression tests for the external extractor result judgement (finding IMP-101).
//! A fake 7-Zip (a shell script) stands in for the real extractor, so the tests run
//! the real `run_extractor_with_cancel` without any installed tool. Unix only: the
//! fake is a `#!/bin/sh` script.
#![cfg(unix)]

use super::*;
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;

static FAKE_LOCK: Mutex<()> = Mutex::new(());

/// Runs a fake extractor whose body is `body` (it sees `$d` = the `-o` destination)
/// through `run_extractor_with_cancel`; returns the result and the destination folder.
fn run_fake(
    tag: &str,
    body: &str,
    as_7z: bool,
) -> (io::Result<String>, PathBuf, PathBuf) {
    let _g = FAKE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = std::env::temp_dir().join(format!("pd_regress_rar_{}_{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dest = root.join("out");
    std::fs::create_dir_all(&dest).unwrap();
    let script = root.join("fake_extractor.sh");
    let text = format!(
        "#!/bin/sh\nd=''\nfor a in \"$@\"; do case \"$a\" in -o*) d=\"${{a#-o}}\";; esac; done\n{body}\n"
    );
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let archive = root.join("in.rar");
    std::fs::write(&archive, b"x").unwrap();
    let backend = if as_7z {
        ExternalArchiveBackend::SevenZip(script)
    } else {
        ExternalArchiveBackend::Unrar(script)
    };
    let res = run_extractor_with_cancel(&backend, &archive, &dest, &root, None)
        .map(|v| format!("{v:?}"));
    (res, dest, root)
}

const CRC_BODY: &str = "printf 'good\\n' > \"$d/good.txt\"\nprintf 'bad\\n' > \"$d/c.txt\"\n\
                        echo 'ERROR: CRC Failed : c.txt' >&2\nexit 2";

#[test]
fn seven_zip_exit2_named_entry_keeps_good_files_and_reports_it() {
    // IMP-101
    let (res, dest, root) = run_fake("ok", CRC_BODY, true);
    let shown = res.expect("exit 2 with one named failed entry must not reject the archive");
    assert!(shown.contains("c.txt"), "failed entry must be reported, got {shown}");
    assert!(dest.join("good.txt").is_file(), "good entry must be kept");
    assert!(!dest.join("c.txt").exists(), "failed entry must be left out");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn seven_zip_exit1_warning_naming_entry_is_accepted() {
    // IMP-101
    let body = "printf 'good\\n' > \"$d/good.txt\"\nprintf 'x\\n' > \"$d/w.txt\"\n\
                echo 'WARNING: Data Error : w.txt' >&2\nexit 1";
    let (res, dest, root) = run_fake("w1", body, true);
    assert!(res.is_ok(), "exit 1 naming the failed entry must be accepted: {res:?}");
    assert!(dest.join("good.txt").is_file());
    assert!(!dest.join("w.txt").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn seven_zip_exit2_unnamed_error_is_rejected() {
    // IMP-101: failed entries cannot be identified, so keep rejecting
    let body = "printf 'good\\n' > \"$d/good.txt\"\n\
                echo 'ERROR: Unexpected end of archive' >&2\nexit 2";
    let (res, _dest, root) = run_fake("unnamed", body, true);
    assert!(res.is_err(), "unidentified failure must reject the archive");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn seven_zip_exit2_with_one_unnamed_among_named_is_rejected() {
    // IMP-101
    let body = "printf 'good\\n' > \"$d/good.txt\"\n\
                echo 'ERROR: CRC Failed : c.txt' >&2\n\
                echo 'ERROR: Headers Error' >&2\nexit 2";
    let (res, _dest, root) = run_fake("mixed", body, true);
    assert!(res.is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn seven_zip_other_exit_codes_stay_rejected() {
    // IMP-101: only codes 1 and 2 mean "finished with errors"; 7 = command line error, 8 = no memory
    for code in [3, 7, 8, 255] {
        let body = format!(
            "printf 'good\\n' > \"$d/good.txt\"\necho 'ERROR: CRC Failed : c.txt' >&2\nexit {code}"
        );
        let (res, _dest, root) = run_fake(&format!("code{code}"), &body, true);
        assert!(res.is_err(), "exit {code} must stay rejected");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn seven_zip_exit2_without_any_extracted_file_is_rejected() {
    // IMP-101: the only file failed, nothing is left to import
    let body = "printf 'bad\\n' > \"$d/c.txt\"\necho 'ERROR: CRC Failed : c.txt' >&2\nexit 2";
    let (res, _dest, root) = run_fake("none", body, true);
    assert!(res.is_err(), "no extracted file left: reject");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn seven_zip_exit2_password_failure_stays_rejected() {
    // IMP-101: the password path is unchanged
    let body = "printf 'good\\n' > \"$d/good.txt\"\n\
                echo 'ERROR: Wrong password : s.txt' >&2\nexit 2";
    let (res, _dest, root) = run_fake("pw", body, true);
    assert!(res.is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn seven_zip_exit2_path_escape_name_is_rejected() {
    // IMP-101: a reported name must stay inside the destination folder
    let body = "printf 'good\\n' > \"$d/good.txt\"\n\
                echo 'ERROR: CRC Failed : ../good.txt' >&2\nexit 2";
    let (res, dest, root) = run_fake("escape", body, true);
    assert!(res.is_err());
    assert!(dest.join("good.txt").is_file());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn non_seven_zip_backend_exit2_stays_rejected() {
    // IMP-101: the tolerance is for the 7-Zip exit codes only
    let (res, _dest, root) = run_fake("unrar", CRC_BODY, false);
    assert!(res.is_err(), "UnRAR exit 2 means something else and must stay rejected");
    let _ = std::fs::remove_dir_all(&root);
}
