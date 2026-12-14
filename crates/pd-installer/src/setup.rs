//! Native Standalone Windows Setup Wizard for Hand2Note 5 (`Hand2Note5-Setup-5.0.0.exe`).
//!
//! - Zero external dependencies, zero UAC prompt (per-user `%LOCALAPPDATA%\Programs\Hand2Note 5`).
//! - Crisp DPI-aware native Windows GUI (Common Controls v6) with warm graphite + gold header,
//!   instant RU / EN toggle, folder picker, Desktop & Start Menu shortcuts, live progress bar,
//!   WebView2 Runtime pre-check, Apps & Features registration, and clean `Uninstall Hand2Note 5.exe`.
//! - Supports `--silent --dir <path> [--no-shortcuts] [--no-registry] [--no-launch]` for QA.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bundle;
mod win_util;

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::Mutex;
use std::thread;

use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    GetDC, GetDeviceCaps, InvalidateRect, ReleaseDC, SetBkMode, SetTextColor, UpdateWindow,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_BTNFACE, DEFAULT_CHARSET, DEFAULT_PITCH,
    DT_LEFT, DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_BOLD, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HFONT,
    LOGPIXELSY, OUT_DEFAULT_PRECIS, PAINTSTRUCT, TRANSPARENT,
};
use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_PROGRESS_CLASS, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
    PBM_SETPOS, PBM_SETRANGE32, PROGRESS_CLASSW, WC_BUTTONW, WC_EDITW, WC_STATICW,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetSystemMetrics, GetWindowTextLengthW, GetWindowTextW, LoadCursorW, LoadIconW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SendMessageW, SetProcessDPIAware, SetWindowTextW,
    ShowWindow, TranslateMessage, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON,
    BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW, ES_AUTOHSCROLL, HMENU, IDC_ARROW, MSG, SM_CXSCREEN,
    SM_CYSCREEN, SW_SHOW, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_PAINT, WM_SETFONT,
    WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_CLIENTEDGE, WS_MINIMIZEBOX, WS_SYSMENU,
    WS_TABSTOP, WS_VISIBLE,
};

const BST_CHECKED: u32 = 1;
const SS_LEFT: u32 = 0;

static EMBEDDED_PAYLOAD: &[u8] = include_bytes!(env!("H2N5_PAYLOAD_PATH"));

const MANIFEST_NAME: &str = "install_manifest.txt";

// Control IDs
const ID_LANG_BTN: usize = 101;
const ID_DIR_EDIT: usize = 102;
const ID_BROWSE_BTN: usize = 103;
const ID_CHK_DESKTOP: usize = 104;
const ID_CHK_STARTMENU: usize = 105;
const ID_CHK_LAUNCH: usize = 106;
const ID_INSTALL_BTN: usize = 107;
const ID_CANCEL_BTN: usize = 108;

// Custom async worker messages
const WM_INSTALL_PROGRESS: u32 = WM_APP + 1;
const WM_INSTALL_DONE: u32 = WM_APP + 2;
const WM_INSTALL_ERROR: u32 = WM_APP + 3;

#[derive(Clone, Debug)]
struct InstallOptions {
    install_dir: PathBuf,
    create_desktop: bool,
    create_start_menu: bool,
    register_uninstall: bool,
    launch_after: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Ru,
    En,
}

impl Lang {
    fn t<'a>(self, ru: &'a str, en: &'a str) -> &'a str {
        match self {
            Lang::Ru => ru,
            Lang::En => en,
        }
    }
}

struct UiProgressPayload {
    pct: i32,
    status: String,
}

struct UiState {
    lang: Lang,
    dpi: i32,
    installing: bool,
    finished: bool,
    webview2_ok: bool,
    installed_dir: PathBuf,
    status_text: String,
    font_ui: HFONT,
    font_bold: HFONT,
    font_title: HFONT,
    font_sub: HFONT,
    header_brush: HBRUSH,
    accent_brush: HBRUSH,
    hwnd_main: HWND,
    hwnd_lang: HWND,
    hwnd_lbl_dir: HWND,
    hwnd_edit_dir: HWND,
    hwnd_browse: HWND,
    hwnd_chk_desk: HWND,
    hwnd_chk_start: HWND,
    hwnd_chk_launch: HWND,
    hwnd_wv2: HWND,
    hwnd_status: HWND,
    hwnd_progress: HWND,
    hwnd_install: HWND,
    hwnd_cancel: HWND,
}

unsafe impl Send for UiState {}

static UI_STATE: Mutex<Option<UiState>> = Mutex::new(None);
static PROGRESS_MSG: Mutex<Option<UiProgressPayload>> = Mutex::new(None);
static ERROR_MSG: Mutex<Option<String>> = Mutex::new(None);

#[inline]
const fn colorref(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

#[inline]
fn sc(px: i32, dpi: i32) -> i32 {
    (px * dpi + 48) / 96
}

fn check_target_not_locked(install_dir: &Path, lang: Lang) -> Result<(), String> {
    let targets = [
        "Bulochka-h5.exe",
        "Hand2Note 5.exe",
        "WebView2Loader.dll",
        "pokerdesk.exe",
        "pokerdesk.dll",
        "Uninstall Bulochka-h5.exe",
        "Uninstall Hand2Note 5.exe",
    ];
    // Retry briefly (up to 1.5s) in case Bulochka-h5 was just closed and WebView2/SQLite are still releasing handles.
    for attempt in 0..6u32 {
        let mut locked: Option<&str> = None;
        for fname in targets {
            let p = install_dir.join(fname);
            if p.is_file() && fs::OpenOptions::new().write(true).open(&p).is_err() {
                locked = Some(fname);
                break;
            }
        }
        let Some(fname) = locked else {
            return Ok(());
        };
        if attempt < 5 {
            thread::sleep(std::time::Duration::from_millis(250));
            continue;
        }
        return Err(if lang == Lang::Ru {
            format!(
                "Файл {fname} сейчас занят в целевой папке (запущен Bulochka-h5 или Python-скрипт). Закройте приложение и повторите установку."
            )
        } else {
            format!(
                "{fname} is currently in use in the target folder (Bulochka-h5 or a Python script is running). Close the app and retry setup."
            )
        });
    }
    Ok(())
}

fn check_disk_space(install_dir: &Path, lang: Lang) -> Result<(), String> {
    let unpacked = bundle::peek_payload_uncompressed_bytes(EMBEDDED_PAYLOAD).unwrap_or(40 * 1024 * 1024);
    // Require unpacked payload size + 32 MiB safety headroom for atomic `.h2n5tmp` swaps.
    let needed = unpacked.saturating_add(32 * 1024 * 1024);
    if let Some(avail) = win_util::available_disk_bytes(install_dir) {
        if avail < needed {
            let need_mb = (needed + (1024 * 1024 - 1)) / (1024 * 1024);
            let avail_mb = avail / (1024 * 1024);
            return Err(if lang == Lang::Ru {
                format!(
                    "Недостаточно свободного места на диске: требуется ~{need_mb} МБ, доступно {avail_mb} МБ."
                )
            } else {
                format!(
                    "Not enough free disk space: ~{need_mb} MB required, {avail_mb} MB available."
                )
            });
        }
    }
    Ok(())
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

fn run_install_core<F>(opts: &InstallOptions, lang: Lang, mut on_progress: F) -> Result<(), String>
where
    F: FnMut(i32, &str),
{
    check_disk_space(&opts.install_dir, lang)?;
    check_target_not_locked(&opts.install_dir, lang)?;

    // Capture prior install manifest (if upgrading in-place) so obsolete hashed UI assets are pruned cleanly!
    let manifest_path = opts.install_dir.join(MANIFEST_NAME);
    let prev_manifest_files: Vec<String> = fs::read_to_string(&manifest_path)
        .unwrap_or_default()
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !s.contains("..") && !s.starts_with('/') && !s.starts_with('\\'))
        .collect();

    on_progress(
        3,
        lang.t("Подготовка папки установки...", "Preparing installation folder..."),
    );

    let summary = bundle::extract_payload(EMBEDDED_PAYLOAD, &opts.install_dir, |rel, done, tot| {
        let pct = 5 + ((done.saturating_mul(85)) / tot.max(1)) as i32;
        let msg = if lang == Lang::Ru {
            format!("Распаковка: {rel}")
        } else {
            format!("Extracting: {rel}")
        };
        on_progress(pct.clamp(5, 90), &msg);
    })
    .map_err(|e| {
        if lang == Lang::Ru {
            format!("Ошибка распаковки файлов: {e}")
        } else {
            format!("Failed to extract files: {e}")
        }
    })?;

    // Write manifest atomically so an interrupted install cannot corrupt the previous manifest
    on_progress(92, lang.t("Запись манифеста...", "Writing install manifest..."));
    let manifest_body = summary.files.join("\n") + "\n";
    let manifest_tmp = manifest_path.with_extension("txt.tmp");
    {
        use std::io::Write as _;
        let mut mf = fs::File::create(&manifest_tmp).map_err(|e| format!("write manifest tmp: {e}"))?;
        mf.write_all(manifest_body.as_bytes()).map_err(|e| format!("write manifest tmp: {e}"))?;
        mf.sync_data().map_err(|e| format!("sync manifest tmp: {e}"))?;
    }
    bundle::replace_file_atomic(&manifest_tmp, &manifest_path)
        .map_err(|e| format!("write manifest: {e}"))?;

    // Remove obsolete files from previous version (e.g. old Vite hashed JS/CSS chunks)
    if !prev_manifest_files.is_empty() {
        let new_set: HashSet<String> = summary
            .files
            .iter()
            .map(|s| s.replace('\\', "/").to_ascii_lowercase())
            .collect();
        for old_rel in prev_manifest_files {
            let norm = old_rel.replace('\\', "/").to_ascii_lowercase();
            if !new_set.contains(&norm) {
                let obsolete = opts.install_dir.join(old_rel.replace('/', "\\"));
                if obsolete.is_file() {
                    let _ = fs::remove_file(&obsolete);
                    remove_empty_ancestors(&obsolete, &opts.install_dir);
                }
            }
        }
    }

    let app_exe = opts.install_dir.join("Bulochka-h5.exe");
    let uninst_exe = opts.install_dir.join("Uninstall Bulochka-h5.exe");

    if opts.create_desktop {
        on_progress(94, lang.t("Создание ярлыка на рабочем столе...", "Creating Desktop shortcut..."));
        if let Some(desk_lnk) = win_util::desktop_shortcut_path() {
            let _ = win_util::create_shortcut(
                &desk_lnk,
                &app_exe,
                &opts.install_dir,
                "Bulochka-h5 — Local Offline Poker Analytics",
                &app_exe,
            );
        }
    }

    if opts.create_start_menu {
        on_progress(96, lang.t("Создание ярлыков в меню «Пуск»...", "Creating Start Menu shortcuts..."));
        if let Some(sm_dir) = win_util::start_menu_dir() {
            let _ = win_util::create_shortcut(
                &sm_dir.join("Bulochka-h5.lnk"),
                &app_exe,
                &opts.install_dir,
                "Bulochka-h5 — Local Offline Poker Analytics",
                &app_exe,
            );
            let _ = win_util::create_shortcut(
                &sm_dir.join("Uninstall Bulochka-h5.lnk"),
                &uninst_exe,
                &opts.install_dir,
                "Uninstall Bulochka-h5",
                &uninst_exe,
            );
        }
    }

    if opts.register_uninstall {
        on_progress(98, lang.t("Регистрация в системе Windows...", "Registering in Windows Apps..."));
        let _ = win_util::register_uninstall_entry(&opts.install_dir, summary.total_bytes);
    }

    on_progress(
        100,
        lang.t("Установка успешно завершена!", "Installation completed successfully!"),
    );

    if opts.launch_after && app_exe.is_file() && win_util::is_webview2_installed() {
        let _ = Command::new(&app_exe).current_dir(&opts.install_dir).spawn();
    }

    Ok(())
}

fn set_text(hwnd: HWND, text: &str) {
    let w = win_util::to_wide(text);
    unsafe {
        SetWindowTextW(hwnd, w.as_ptr());
    }
}

fn get_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..copied.max(0) as usize])
    }
}

fn is_checked(hwnd: HWND) -> bool {
    unsafe { SendMessageW(hwnd, BM_GETCHECK, 0, 0) as u32 == BST_CHECKED }
}

fn apply_language(st: &mut UiState) {
    let l = st.lang;
    let title_ru = format!("Bulochka-h5 — Установка (v{})", win_util::APP_VERSION);
    let title_en = format!("Bulochka-h5 — Setup (v{})", win_util::APP_VERSION);
    set_text(st.hwnd_main, l.t(&title_ru, &title_en));
    set_text(st.hwnd_lang, if l == Lang::Ru { "EN" } else { "RU" });
    set_text(st.hwnd_lbl_dir, l.t("Папка установки:", "Installation folder:"));
    set_text(st.hwnd_browse, l.t("Обзор…", "Browse…"));
    set_text(
        st.hwnd_chk_desk,
        l.t("Создать ярлык на рабочем столе", "Create Desktop shortcut"),
    );
    set_text(
        st.hwnd_chk_start,
        l.t("Создать ярлык в меню «Пуск»", "Create Start Menu shortcut"),
    );
    set_text(
        st.hwnd_chk_launch,
        l.t("Запустить Bulochka-h5 после установки", "Launch Bulochka-h5 after installation"),
    );
    set_text(
        st.hwnd_wv2,
        if st.webview2_ok {
            l.t(
                "WebView2 Runtime: обнаружен · Чистая установка (без баз, попапов и ресерчей)",
                "WebView2 Runtime: ready · Clean install (no preloaded hands, popups, or research)",
            )
        } else {
            l.t(
                "Внимание: Microsoft Edge WebView2 Runtime не найден — установите его с сайта Microsoft для запуска UI",
                "Notice: Microsoft Edge WebView2 Runtime not detected — install it from Microsoft to launch the UI",
            )
        },
    );
    if !st.installing && !st.finished {
        let est_mb = bundle::peek_payload_uncompressed_bytes(EMBEDDED_PAYLOAD)
            .map(|b| ((b + (1024 * 1024 - 1)) / (1024 * 1024)).max(1))
            .unwrap_or(30);
        let is_upgrade = st.installed_dir.join("Bulochka-h5.exe").is_file()
        || st.installed_dir.join("Hand2Note 5.exe").is_file();
        st.status_text = if is_upgrade {
            if l == Lang::Ru {
                format!("Обновление поверх установленной версии (~{est_mb} МБ, базы и настройки сохранятся)")
            } else {
                format!("In-place update (~{est_mb} MB on disk, your databases and settings are kept)")
            }
        } else if l == Lang::Ru {
            format!("Готово к установке (~{est_mb} МБ на диске, права администратора не требуются)")
        } else {
            format!("Ready to install (~{est_mb} MB disk space, no administrator privileges required)")
        };
        set_text(st.hwnd_status, &st.status_text);
        set_text(
            st.hwnd_install,
            if is_upgrade {
                l.t("Обновить", "Update")
            } else {
                l.t("Установить", "Install")
            },
        );
        set_text(st.hwnd_cancel, l.t("Отмена", "Cancel"));
    } else if st.finished {
        set_text(st.hwnd_install, l.t("Готово", "Finish"));
        set_text(st.hwnd_cancel, l.t("Закрыть", "Close"));
    }
    unsafe {
        InvalidateRect(st.hwnd_main, ptr::null(), 1);
    }
}

fn start_gui_install() {
    let (hwnd, lang, opts) = {
        let mut guard = UI_STATE.lock().unwrap();
        let Some(st) = guard.as_mut() else { return };
        if st.installing {
            return;
        }
        if st.finished {
            let h = st.hwnd_main;
            drop(guard);
            unsafe {
                DestroyWindow(h);
            }
            return;
        }
        let dir_str = get_text(st.hwnd_edit_dir).trim().to_string();
        if dir_str.is_empty() {
            win_util::msg_warn(
                st.hwnd_main,
                st.lang.t("Папка установки", "Install Folder"),
                st.lang.t("Укажите папку для установки.", "Please choose an installation folder."),
            );
            return;
        }
        let install_dir = PathBuf::from(dir_str);
        st.installing = true;
        st.installed_dir = install_dir.clone();

        unsafe {
            EnableWindow(st.hwnd_edit_dir, 0);
            EnableWindow(st.hwnd_browse, 0);
            EnableWindow(st.hwnd_chk_desk, 0);
            EnableWindow(st.hwnd_chk_start, 0);
            EnableWindow(st.hwnd_chk_launch, 0);
            EnableWindow(st.hwnd_install, 0);
            EnableWindow(st.hwnd_cancel, 0);
            EnableWindow(st.hwnd_lang, 0);
            SendMessageW(st.hwnd_progress, PBM_SETPOS, 2, 0);
        }

        let opts = InstallOptions {
            install_dir,
            create_desktop: is_checked(st.hwnd_chk_desk),
            create_start_menu: is_checked(st.hwnd_chk_start),
            register_uninstall: true,
            launch_after: is_checked(st.hwnd_chk_launch),
        };
        (st.hwnd_main as isize, st.lang, opts)
    };

    thread::spawn(move || {
        let target_hwnd = hwnd as HWND;
        let res = run_install_core(&opts, lang, |pct, msg| {
            if let Ok(mut slot) = PROGRESS_MSG.lock() {
                *slot = Some(UiProgressPayload {
                    pct,
                    status: msg.to_string(),
                });
            }
            unsafe {
                PostMessageW(target_hwnd, WM_INSTALL_PROGRESS, pct as WPARAM, 0);
            }
        });
        match res {
            Ok(()) => unsafe {
                PostMessageW(target_hwnd, WM_INSTALL_DONE, 0, 0);
            },
            Err(err) => {
                if let Ok(mut slot) = ERROR_MSG.lock() {
                    *slot = Some(err);
                }
                unsafe {
                    PostMessageW(target_hwnd, WM_INSTALL_ERROR, 0, 0);
                }
            }
        }
    });
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            if let Ok(guard) = UI_STATE.lock() {
                if let Some(st) = guard.as_ref() {
                    let dpi = st.dpi;
                    let header_h = sc(78, dpi);
                    let mut client_rc: RECT = unsafe { std::mem::zeroed() };
                    let w = if unsafe { GetClientRect(hwnd, &mut client_rc) } != 0
                        && client_rc.right > 0
                    {
                        client_rc.right
                    } else {
                        sc(560, dpi)
                    };
                    let header_rc = RECT {
                        left: 0,
                        top: 0,
                        right: w,
                        bottom: header_h,
                    };
                    let accent_rc = RECT {
                        left: 0,
                        top: header_h,
                        right: w,
                        bottom: header_h + sc(2, dpi),
                    };
                    unsafe {
                        FillRect(hdc, &header_rc, st.header_brush);
                        FillRect(hdc, &accent_rc, st.accent_brush);
                        SetBkMode(hdc, TRANSPARENT as i32);

                        // Gold title
                        let old_font = windows_sys::Win32::Graphics::Gdi::SelectObject(
                            hdc,
                            st.font_title as _,
                        );
                        SetTextColor(hdc, colorref(0xE8, 0xB8, 0x73));
                        let title = win_util::to_wide("Bulochka-h5");
                        let mut rc_title = RECT {
                            left: sc(22, dpi),
                            top: sc(14, dpi),
                            right: sc(440, dpi),
                            bottom: sc(44, dpi),
                        };
                        DrawTextW(
                            hdc,
                            title.as_ptr(),
                            -1,
                            &mut rc_title,
                            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                        );

                        // Cream subtitle
                        windows_sys::Win32::Graphics::Gdi::SelectObject(hdc, st.font_sub as _);
                        SetTextColor(hdc, colorref(0xDF, 0xDA, 0xD1));
                        let sub_ru = format!(
                            "v{} · Локальная покерная аналитика — чистый установщик",
                            win_util::APP_VERSION
                        );
                        let sub_en = format!(
                            "v{} · Local Offline Poker Analytics — Clean Setup",
                            win_util::APP_VERSION
                        );
                        let sub_str = st.lang.t(&sub_ru, &sub_en);
                        let sub = win_util::to_wide(sub_str);
                        let mut rc_sub = RECT {
                            left: sc(22, dpi),
                            top: sc(45, dpi),
                            right: sc(460, dpi),
                            bottom: sc(68, dpi),
                        };
                        DrawTextW(
                            hdc,
                            sub.as_ptr(),
                            -1,
                            &mut rc_sub,
                            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                        );

                        windows_sys::Win32::Graphics::Gdi::SelectObject(hdc, old_font);
                    }
                }
            }
            unsafe {
                EndPaint(hwnd, &ps);
            }
            0
        }

        WM_COMMAND => {
            let ctl_id = wparam & 0xFFFF;
            match ctl_id {
                ID_LANG_BTN => {
                    if let Ok(mut guard) = UI_STATE.lock() {
                        if let Some(st) = guard.as_mut() {
                            st.lang = if st.lang == Lang::Ru { Lang::En } else { Lang::Ru };
                            apply_language(st);
                        }
                    }
                }
                ID_BROWSE_BTN => {
                    let (owner, title) = {
                        let guard = UI_STATE.lock().unwrap();
                        let Some(st) = guard.as_ref() else { return 0 };
                        (
                            st.hwnd_main,
                            st.lang
                                .t("Выберите папку для установки Bulochka-h5", "Select Bulochka-h5 installation folder")
                                .to_string(),
                        )
                    };
                    if let Some(mut chosen) = win_util::browse_for_folder(owner, &title) {
                        let ends_with_app = chosen
                            .file_name()
                            .and_then(|s| s.to_str())
                            .is_some_and(|n| n.eq_ignore_ascii_case("Bulochka-h5") || n.eq_ignore_ascii_case("Hand2Note 5"));
                        if !ends_with_app {
                            chosen = chosen.join("Bulochka-h5");
                        }
                        if let Ok(guard) = UI_STATE.lock() {
                            if let Some(st) = guard.as_ref() {
                                set_text(st.hwnd_edit_dir, &chosen.display().to_string());
                            }
                        }
                    }
                }
                ID_INSTALL_BTN => start_gui_install(),
                ID_CANCEL_BTN => {
                    let can_close = UI_STATE
                        .lock()
                        .ok()
                        .and_then(|g| g.as_ref().map(|s| !s.installing))
                        .unwrap_or(true);
                    if can_close {
                        unsafe {
                            DestroyWindow(hwnd);
                        }
                    }
                }
                _ => {}
            }
            0
        }

        WM_INSTALL_PROGRESS => {
            let payload = PROGRESS_MSG.lock().ok().and_then(|mut s| s.take());
            if let (Some(p), Ok(guard)) = (payload, UI_STATE.lock()) {
                if let Some(st) = guard.as_ref() {
                    unsafe {
                        SendMessageW(st.hwnd_progress, PBM_SETPOS, p.pct as WPARAM, 0);
                    }
                    set_text(st.hwnd_status, &p.status);
                }
            }
            0
        }

        WM_INSTALL_DONE => {
            let (launch_checked, lang, wv2_ok) = {
                let mut guard = UI_STATE.lock().unwrap();
                if let Some(st) = guard.as_mut() {
                    st.installing = false;
                    st.finished = true;
                    unsafe {
                        SendMessageW(st.hwnd_progress, PBM_SETPOS, 100, 0);
                        EnableWindow(st.hwnd_install, 1);
                        EnableWindow(st.hwnd_cancel, 1);
                    }
                    set_text(
                        st.hwnd_status,
                        st.lang.t("Готово! Bulochka-h5 установлен.", "Done! Bulochka-h5 is installed."),
                    );
                    set_text(st.hwnd_install, st.lang.t("Готово", "Finish"));
                    set_text(st.hwnd_cancel, st.lang.t("Закрыть", "Close"));
                    (is_checked(st.hwnd_chk_launch), st.lang, st.webview2_ok)
                } else {
                    (false, Lang::En, true)
                }
            };
            if !wv2_ok {
                win_util::msg_warn(
                    hwnd,
                    lang.t("Требуется WebView2 Runtime", "WebView2 Runtime Required"),
                    lang.t(
                        "Bulochka-h5 установлен, но на этом ПК не найден Microsoft Edge WebView2 Runtime.\nСкачайте и установите Evergreen WebView2 Runtime с developer.microsoft.com, затем запустите Bulochka-h5.",
                        "Bulochka-h5 is installed, but Microsoft Edge WebView2 Runtime was not detected.\nInstall Microsoft Edge WebView2 Evergreen Runtime from developer.microsoft.com, then launch Bulochka-h5.",
                    ),
                );
            }
            if launch_checked {
                unsafe {
                    DestroyWindow(hwnd);
                }
            }
            0
        }

        WM_INSTALL_ERROR => {
            let err = ERROR_MSG
                .lock()
                .ok()
                .and_then(|mut s| s.take())
                .unwrap_or_else(|| "Unknown error".to_string());
            let lang = {
                let mut guard = UI_STATE.lock().unwrap();
                if let Some(st) = guard.as_mut() {
                    st.installing = false;
                    unsafe {
                        EnableWindow(st.hwnd_edit_dir, 1);
                        EnableWindow(st.hwnd_browse, 1);
                        EnableWindow(st.hwnd_chk_desk, 1);
                        EnableWindow(st.hwnd_chk_start, 1);
                        EnableWindow(st.hwnd_chk_launch, 1);
                        EnableWindow(st.hwnd_install, 1);
                        EnableWindow(st.hwnd_cancel, 1);
                        EnableWindow(st.hwnd_lang, 1);
                        SendMessageW(st.hwnd_progress, PBM_SETPOS, 0, 0);
                    }
                    set_text(st.hwnd_status, &err);
                    st.lang
                } else {
                    Lang::En
                }
            };
            win_util::msg_error(hwnd, lang.t("Ошибка установки", "Installation Error"), &err);
            0
        }

        WM_CLOSE => {
            let installing = UI_STATE
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|s| s.installing))
                .unwrap_or(false);
            if !installing {
                unsafe {
                    DestroyWindow(hwnd);
                }
            }
            0
        }

        WM_DESTROY => {
            if let Ok(mut guard) = UI_STATE.lock() {
                if let Some(st) = guard.take() {
                    unsafe {
                        DeleteObject(st.font_ui as _);
                        DeleteObject(st.font_bold as _);
                        DeleteObject(st.font_title as _);
                        DeleteObject(st.font_sub as _);
                        DeleteObject(st.header_brush as _);
                        DeleteObject(st.accent_brush as _);
                    }
                }
            }
            unsafe {
                PostQuitMessage(0);
            }
            0
        }

        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn create_font(px: i32, weight: u32) -> HFONT {
    let face = win_util::to_wide("Segoe UI");
    unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH | FF_SWISS) as u32,
            face.as_ptr(),
        )
    }
}

fn run_gui(initial_dir: PathBuf) {
    unsafe {
        let com_hr = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        SetProcessDPIAware();
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_PROGRESS_CLASS | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&icc);

        let hdc_screen = GetDC(ptr::null_mut());
        let dpi = if !hdc_screen.is_null() {
            let d = GetDeviceCaps(hdc_screen, LOGPIXELSY as i32);
            ReleaseDC(ptr::null_mut(), hdc_screen);
            d.max(96)
        } else {
            96
        };

        let hinst: HINSTANCE = GetModuleHandleW(ptr::null());
        let cls_name = win_util::to_wide("Hand2Note5SetupWnd");
        let icon = LoadIconW(hinst, 1usize as *const u16);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: icon,
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_BTNFACE + 1) as usize as HBRUSH,
            lpszMenuName: ptr::null(),
            lpszClassName: cls_name.as_ptr(),
            hIconSm: icon,
        };
        RegisterClassExW(&wc);

        let win_w = sc(576, dpi);
        let win_h = sc(426, dpi);
        let sx = GetSystemMetrics(SM_CXSCREEN);
        let sy = GetSystemMetrics(SM_CYSCREEN);
        let x = ((sx - win_w) / 2).max(0);
        let y = ((sy - win_h) / 2).max(0);

        let title_w = win_util::to_wide("Bulochka-h5 — Setup");
        let hwnd = CreateWindowExW(
            0,
            cls_name.as_ptr(),
            title_w.as_ptr(),
            WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE,
            x,
            y,
            win_w,
            win_h,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }

        // Match Windows 11 dark titlebar to the graphite `#16191D` header banner
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            20, // DWMWA_USE_IMMERSIVE_DARK_MODE
            (&raw const dark) as *const std::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let caption_bg: u32 = colorref(0x16, 0x19, 0x1D);
        let _ = DwmSetWindowAttribute(
            hwnd,
            35, // DWMWA_CAPTION_COLOR
            (&raw const caption_bg) as *const std::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );

        let font_ui = create_font(sc(14, dpi), FW_NORMAL);
        let font_bold = create_font(sc(14, dpi), FW_SEMIBOLD);
        let font_title = create_font(sc(22, dpi), FW_BOLD);
        let font_sub = create_font(sc(13, dpi), FW_NORMAL);
        let header_brush = CreateSolidBrush(colorref(0x16, 0x19, 0x1D));
        let accent_brush = CreateSolidBrush(colorref(0xE8, 0xB8, 0x73));

        let mk_ctrl = |class: *const u16,
                       text: &str,
                       style: u32,
                       ex: u32,
                       cx: i32,
                       cy: i32,
                       cw: i32,
                       ch: i32,
                       id: usize,
                       font: HFONT|
         -> HWND {
            let tw = win_util::to_wide(text);
            let h = CreateWindowExW(
                ex,
                class,
                tw.as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                sc(cx, dpi),
                sc(cy, dpi),
                sc(cw, dpi),
                sc(ch, dpi),
                hwnd,
                id as HMENU,
                hinst,
                ptr::null(),
            );
            if !font.is_null() {
                SendMessageW(h, WM_SETFONT, font as WPARAM, 1);
            }
            h
        };

        let hwnd_lang = mk_ctrl(
            WC_BUTTONW,
            "EN",
            BS_PUSHBUTTON as u32 | WS_TABSTOP,
            0,
            484,
            24,
            46,
            28,
            ID_LANG_BTN,
            font_bold,
        );
        let hwnd_lbl_dir = mk_ctrl(
            WC_STATICW,
            "Folder:",
            SS_LEFT as u32,
            0,
            22,
            96,
            490,
            20,
            0,
            font_bold,
        );
        let hwnd_edit_dir = mk_ctrl(
            WC_EDITW,
            &initial_dir.display().to_string(),
            ES_AUTOHSCROLL as u32 | WS_BORDER | WS_TABSTOP,
            WS_EX_CLIENTEDGE,
            22,
            120,
            406,
            28,
            ID_DIR_EDIT,
            font_ui,
        );
        let hwnd_browse = mk_ctrl(
            WC_BUTTONW,
            "Browse…",
            BS_PUSHBUTTON as u32 | WS_TABSTOP,
            0,
            436,
            119,
            94,
            30,
            ID_BROWSE_BTN,
            font_ui,
        );
        let hwnd_chk_desk = mk_ctrl(
            WC_BUTTONW,
            "Desktop",
            BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
            0,
            22,
            162,
            490,
            22,
            ID_CHK_DESKTOP,
            font_ui,
        );
        let hwnd_chk_start = mk_ctrl(
            WC_BUTTONW,
            "Start Menu",
            BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
            0,
            22,
            188,
            490,
            22,
            ID_CHK_STARTMENU,
            font_ui,
        );
        let hwnd_chk_launch = mk_ctrl(
            WC_BUTTONW,
            "Launch",
            BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
            0,
            22,
            214,
            490,
            22,
            ID_CHK_LAUNCH,
            font_ui,
        );
        SendMessageW(hwnd_chk_desk, BM_SETCHECK, BST_CHECKED as WPARAM, 0);
        SendMessageW(hwnd_chk_start, BM_SETCHECK, BST_CHECKED as WPARAM, 0);
        SendMessageW(hwnd_chk_launch, BM_SETCHECK, BST_CHECKED as WPARAM, 0);

        let hwnd_wv2 = mk_ctrl(
            WC_STATICW,
            "",
            SS_LEFT as u32,
            0,
            22,
            246,
            508,
            20,
            0,
            font_ui,
        );
        let hwnd_status = mk_ctrl(
            WC_STATICW,
            "",
            SS_LEFT as u32,
            0,
            22,
            272,
            508,
            20,
            0,
            font_ui,
        );
        let hwnd_progress = mk_ctrl(
            PROGRESS_CLASSW,
            "",
            0,
            0,
            22,
            296,
            508,
            18,
            0,
            ptr::null_mut(),
        );
        SendMessageW(hwnd_progress, PBM_SETRANGE32, 0, 100);

        let hwnd_install = mk_ctrl(
            WC_BUTTONW,
            "Install",
            BS_DEFPUSHBUTTON as u32 | WS_TABSTOP,
            0,
            312,
            326,
            116,
            32,
            ID_INSTALL_BTN,
            font_bold,
        );
        let hwnd_cancel = mk_ctrl(
            WC_BUTTONW,
            "Cancel",
            BS_PUSHBUTTON as u32 | WS_TABSTOP,
            0,
            436,
            326,
            94,
            32,
            ID_CANCEL_BTN,
            font_ui,
        );

        let mut st = UiState {
            lang: if win_util::system_prefers_russian() {
                Lang::Ru
            } else {
                Lang::En
            },
            dpi,
            installing: false,
            finished: false,
            webview2_ok: win_util::is_webview2_installed(),
            installed_dir: initial_dir,
            status_text: String::new(),
            font_ui,
            font_bold,
            font_title,
            font_sub,
            header_brush,
            accent_brush,
            hwnd_main: hwnd,
            hwnd_lang,
            hwnd_lbl_dir,
            hwnd_edit_dir,
            hwnd_browse,
            hwnd_chk_desk,
            hwnd_chk_start,
            hwnd_chk_launch,
            hwnd_wv2,
            hwnd_status,
            hwnd_progress,
            hwnd_install,
            hwnd_cancel,
        };
        apply_language(&mut st);
        *UI_STATE.lock().unwrap() = Some(st);

        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if com_hr >= 0 {
            CoUninitialize();
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let silent = args.iter().any(|a| a == "--silent" || a == "/S" || a == "/SILENT");
    let no_shortcuts = args.iter().any(|a| a == "--no-shortcuts");
    let no_registry = args.iter().any(|a| a == "--no-registry");
    let no_launch = args.iter().any(|a| a == "--no-launch");

    let mut custom_dir: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        if (args[i] == "--dir" || args[i] == "/D") && i + 1 < args.len() {
            custom_dir = Some(PathBuf::from(&args[i + 1]));
            i += 2;
            continue;
        }
        if let Some(val) = args[i].strip_prefix("--dir=") {
            custom_dir = Some(PathBuf::from(val));
        }
        i += 1;
    }

    let install_dir = custom_dir
        .or_else(win_util::read_existing_install_dir)
        .unwrap_or_else(win_util::default_install_dir);

    if silent {
        let lang = if win_util::system_prefers_russian() {
            Lang::Ru
        } else {
            Lang::En
        };
        let opts = InstallOptions {
            install_dir,
            create_desktop: !no_shortcuts,
            create_start_menu: !no_shortcuts,
            register_uninstall: !no_registry,
            launch_after: !no_launch,
        };
        if let Err(err) = run_install_core(&opts, lang, |_, _| {}) {
            eprintln!("SETUP_ERROR: {err}");
            std::process::exit(1);
        }
        return;
    }

    let Some(_instance_guard) = win_util::try_acquire_setup_mutex() else {
        let ru = win_util::system_prefers_russian();
        win_util::msg_warn(
            ptr::null_mut(),
            if ru { "Bulochka-h5 — Установка" } else { "Bulochka-h5 — Setup" },
            if ru {
                "Установщик Bulochka-h5 уже запущен."
            } else {
                "Bulochka-h5 Setup is already running."
            },
        );
        return;
    };

    run_gui(install_dir);
}
