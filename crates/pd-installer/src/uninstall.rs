//! Clean Native Windows Uninstaller for Hand2Note 5 (`Uninstall Hand2Note 5.exe`).
//!
//! Reads `install_manifest.txt` in its own installation folder so it ONLY removes files that
//! were installed by Hand2Note 5 Setup. Cleans Desktop & Start Menu shortcuts, removes the
//! `HKCU\...\Uninstall\Hand2Note5` entry, optionally asks whether to remove local user data
//! in `%LOCALAPPDATA%\Hand2Note 5`, and schedules clean self-deletion without flashing a console.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod win_util;

use std::env;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;

use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const MANIFEST_NAME: &str = "install_manifest.txt";

fn remove_shortcuts() {
    if let Some(desk) = win_util::desktop_shortcut_path() {
        let _ = fs::remove_file(desk.with_file_name("Hand2Note 5.lnk"));
        let _ = fs::remove_file(desk);
    }
    if let Some(sm_dir) = win_util::start_menu_dir() {
        let _ = fs::remove_file(sm_dir.join("Bulochka-h5.lnk"));
        let _ = fs::remove_file(sm_dir.join("Uninstall Bulochka-h5.lnk"));
        let _ = fs::remove_file(sm_dir.join("Hand2Note 5.lnk"));
        let _ = fs::remove_file(sm_dir.join("Uninstall Hand2Note 5.lnk"));
        let _ = fs::remove_dir(&sm_dir);
    }
}

fn schedule_self_delete(self_exe: &Path, install_dir: &Path) {
    // Pass paths via environment variables (immune to `%VAR%` expansion or special chars in paths)
    // and use `raw_arg` so Rust does not backslash-escape inner double quotes for `cmd.exe /C`.
    let raw = "/D /V:OFF /C \"for /L %i in (1,1,15) do @(ping 127.0.0.1 -n 2 > nul & del /F /Q \"%H2N5_DEL_EXE%\" > nul 2>&1 & if not exist \"%H2N5_DEL_EXE%\" (rmdir \"%H2N5_DEL_DIR%\" > nul 2>&1 & exit /b 0))\"";
    let _ = Command::new("cmd.exe")
        .current_dir(env::temp_dir())
        .env("H2N5_DEL_EXE", self_exe)
        .env("H2N5_DEL_DIR", install_dir)
        .raw_arg(raw)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

fn remove_empty_ancestors(path: &Path, stop_at: &Path) {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir == stop_at || !dir.starts_with(stop_at) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let silent = args.iter().any(|a| a == "--silent" || a == "/S" || a == "/SILENT");
    let purge_data_flag = args.iter().any(|a| a == "--purge-data");
    let keep_shortcuts = args.iter().any(|a| a == "--no-shortcuts");
    let keep_registry = args.iter().any(|a| a == "--no-registry");
    let ru = win_util::system_prefers_russian();

    let Ok(self_exe) = env::current_exe() else {
        std::process::exit(1);
    };
    let Some(install_dir) = self_exe.parent().map(PathBuf::from) else {
        std::process::exit(1);
    };

    let manifest_path = install_dir.join(MANIFEST_NAME);
    if !manifest_path.is_file() {
        if !silent {
            win_util::msg_error(
                ptr::null_mut(),
                if ru { "Bulochka-h5 — Удаление" } else { "Bulochka-h5 — Uninstall" },
                if ru {
                    "Файл install_manifest.txt не найден. Удаление остановлено ради безопасности файлов."
                } else {
                    "install_manifest.txt was not found. Uninstall aborted to protect unrelated files."
                },
            );
        }
        std::process::exit(1);
    }

    if !silent {
        let confirm = win_util::msg_yes_no(
            ptr::null_mut(),
            if ru { "Удаление Bulochka-h5" } else { "Uninstall Bulochka-h5" },
            &if ru {
                format!(
                    "Удалить Bulochka-h5 из папки:\n{}\n\nВаши базы рук и настройки не будут удалены без отдельного подтверждения.",
                    install_dir.display()
                )
            } else {
                format!(
                    "Remove Bulochka-h5 from:\n{}\n\nYour hand databases and settings will be kept unless you choose to remove them.",
                    install_dir.display()
                )
            },
        );
        if !confirm {
            return;
        }
    }

    // Pre-check that ALL installed executables/DLLs (excluding this uninstaller) are unlocked
    // BEFORE removing any files so we never leave a broken half-uninstalled folder.
    let locked_targets = [
        "Bulochka-h5.exe",
        "Hand2Note 5.exe",
        "WebView2Loader.dll",
        "pokerdesk.exe",
        "pokerdesk.dll",
    ];
    for fname in locked_targets {
        let p = install_dir.join(fname);
        if p.is_file() && fs::OpenOptions::new().write(true).open(&p).is_err() {
            if !silent {
                win_util::msg_error(
                    ptr::null_mut(),
                    if ru { "Bulochka-h5 запущен" } else { "Bulochka-h5 is running" },
                    &if ru {
                        format!(
                            "Файл {fname} сейчас занят другим процессом (Bulochka-h5 или Python-скрипт).\nЗакройте приложение и повторите удаление."
                        )
                    } else {
                        format!(
                            "{fname} is currently in use by another process (Bulochka-h5 or a Python script).\nClose the app and try uninstalling again."
                        )
                    },
                );
            }
            std::process::exit(2);
        }
    }

    let manifest_text = fs::read_to_string(&manifest_path).unwrap_or_default();
    let self_name = self_exe
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Uninstall Bulochka-h5.exe")
        .to_ascii_lowercase();

    let mut failed_removals: Vec<String> = Vec::new();
    for raw_line in manifest_text.lines() {
        let rel = raw_line.trim();
        if rel.is_empty() || rel.contains("..") || rel.starts_with('/') || rel.starts_with('\\') {
            continue;
        }
        if rel.to_ascii_lowercase() == self_name {
            continue;
        }
        let target = install_dir.join(rel.replace('/', "\\"));
        if target.is_file() {
            match fs::remove_file(&target) {
                Ok(()) => remove_empty_ancestors(&target, &install_dir),
                Err(_) => failed_removals.push(rel.to_string()),
            }
        }
    }
    if !failed_removals.is_empty() {
        if !silent {
            win_util::msg_error(
                ptr::null_mut(),
                if ru { "Ошибка удаления" } else { "Uninstall Error" },
                &if ru {
                    format!(
                        "Не удалось удалить занятые файлы:\n{}\n\nЗакройте программы, использующие их, и запустите удаление снова.",
                        failed_removals.join("\n")
                    )
                } else {
                    format!(
                        "Could not remove locked files:\n{}\n\nClose any processes using them and run Uninstall again.",
                        failed_removals.join("\n")
                    )
                },
            );
        }
        std::process::exit(3);
    }
    let _ = fs::remove_file(&manifest_path);

    if !keep_shortcuts {
        remove_shortcuts();
    }
    if !keep_registry {
        win_util::remove_uninstall_entry();
    }

    let should_purge = if silent {
        purge_data_flag
    } else if let Some(ref ud) = win_util::user_data_dir() {
        if ud.is_dir() {
            win_util::msg_yes_no(
                ptr::null_mut(),
                if ru { "Локальные данные" } else { "Local User Data" },
                &if ru {
                    format!(
                        "Удалить также папку с локальными настройками и базами?\n{}\n\nНажмите «Нет», чтобы сохранить базы и попапы.",
                        ud.display()
                    )
                } else {
                    format!(
                        "Also delete local settings and databases folder?\n{}\n\nClick No to keep your databases and popups.",
                        ud.display()
                    )
                },
            )
        } else {
            false
        }
    } else {
        false
    };

    if should_purge {
        if let Some(ud) = win_util::user_data_dir() {
            let _ = fs::remove_dir_all(ud);
        }
    }

    if !silent {
        win_util::msg_info(
            ptr::null_mut(),
            if ru { "Bulochka-h5 удалён" } else { "Bulochka-h5 Uninstalled" },
            if ru {
                "Bulochka-h5 успешно удалён с компьютера."
            } else {
                "Bulochka-h5 has been cleanly removed from your computer."
            },
        );
    }

    // Schedule self-deletion AFTER modal completion dialog closes so the user reading the dialog
    // never races against the self-delete timer!
    schedule_self_delete(&self_exe, &install_dir);
}
