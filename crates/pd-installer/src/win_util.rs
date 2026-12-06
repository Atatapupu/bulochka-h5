//! Shared Windows utilities for `Hand2Note5Setup` and `UninstallHand2Note5`:
//! UTF-16 helpers, Known Folders, native COM `.lnk` shortcuts (`IShellLinkW` + `IPersistFile`),
//! Apps & Features registry registration, WebView2 Runtime detection, and folder browse dialog.

#![allow(dead_code)]

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, MAX_PATH, S_FALSE, S_OK,
};
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyW, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_SZ,
};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_Programs, SHBrowseForFolderW,
    SHGetKnownFolderPath, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS,
    BROWSEINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_ICONWARNING, MB_OK,
    MB_YESNO,
};

pub const UNINSTALL_REG_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Hand2Note5";
pub const APP_DISPLAY_NAME: &str = "Bulochka-h5";
pub const APP_VERSION: &str = env!("H2N5_APP_VERSION");
pub const APP_PUBLISHER: &str = "Bulochka-h5";

pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn from_wide_ptr(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe {
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

/// Returns `true` when Windows UI language is Russian (`LANG_RUSSIAN = 0x19`).
pub fn system_prefers_russian() -> bool {
    let lang_id = unsafe { GetUserDefaultUILanguage() };
    (lang_id & 0x03ff) == 0x19
}

pub fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let mut raw: *mut u16 = ptr::null_mut();
        let hr = SHGetKnownFolderPath(id as *const GUID, 0, ptr::null_mut(), &mut raw);
        if hr == S_OK && !raw.is_null() {
            let s = from_wide_ptr(raw);
            CoTaskMemFree(raw as *const c_void);
            if !s.is_empty() {
                return Some(PathBuf::from(s));
            }
        }
    }
    None
}

/// Reads previous `InstallLocation` from `HKCU\...\Uninstall\Hand2Note5` so updates
/// automatically target the exact folder where Hand2Note 5 is already installed.
pub fn read_existing_install_dir() -> Option<PathBuf> {
    let sub_w = to_wide(UNINSTALL_REG_SUBKEY);
    let mut hkey: HKEY = ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub_w.as_ptr(), 0, KEY_READ, &mut hkey) };
    if rc != 0 {
        return None;
    }
    let val_name = to_wide("InstallLocation");
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let mut kind = 0u32;
    let qrc = unsafe {
        RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            ptr::null_mut(),
            &mut kind,
            buf.as_mut_ptr() as *mut u8,
            &mut size,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }
    if qrc == 0 && size >= 4 {
        let s = from_wide_ptr(buf.as_ptr()).trim().to_string();
        if !s.is_empty() {
            let p = PathBuf::from(s);
            if p.join("Bulochka-h5.exe").is_file()
        || p.join("Hand2Note 5.exe").is_file()
        || p.join("install_manifest.txt").is_file()
    {
                return Some(p);
            }
        }
    }
    None
}

/// Queries free disk space available to the current user for `dir` (walking up to the nearest
/// existing ancestor directory if `dir` does not exist yet).
pub fn available_disk_bytes(dir: &Path) -> Option<u64> {
    let mut probe = dir.to_path_buf();
    while !probe.exists() {
        if !probe.pop() {
            return None;
        }
    }
    let w = to_wide(&probe.display().to_string());
    let mut free_avail: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            w.as_ptr(),
            &mut free_avail,
            &mut total_bytes,
            &mut total_free,
        )
    };
    if ok != 0 {
        Some(free_avail)
    } else {
        None
    }
}

/// RAII named Windows mutex guard ensuring two GUI Setup instances cannot overwrite the same folder concurrently.
pub struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

pub fn try_acquire_setup_mutex() -> Option<SingleInstanceGuard> {
    let name = to_wide("Local\\Hand2Note5SetupSingleInstance");
    unsafe {
        let h = CreateMutexW(ptr::null(), 1, name.as_ptr());
        if h.is_null() {
            return None;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(h);
            return None;
        }
        Some(SingleInstanceGuard(h))
    }
}

pub fn default_install_dir() -> PathBuf {
    if let Some(local) = known_folder(&FOLDERID_LocalAppData) {
        return local.join("Programs").join("Bulochka-h5");
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local).join("Programs").join("Bulochka-h5");
    }
    PathBuf::from(r"C:\Bulochka-h5")
}

pub fn desktop_shortcut_path() -> Option<PathBuf> {
    known_folder(&FOLDERID_Desktop).map(|d| d.join("Bulochka-h5.lnk"))
}

pub fn start_menu_dir() -> Option<PathBuf> {
    known_folder(&FOLDERID_Programs).map(|d| d.join("Bulochka-h5"))
}

pub fn user_data_dir() -> Option<PathBuf> {
    if let Some(local) = known_folder(&FOLDERID_LocalAppData) {
        return Some(local.join("Hand2Note 5"));
    }
    std::env::var_os("LOCALAPPDATA").map(|v| PathBuf::from(v).join("Hand2Note 5"))
}

pub fn msg_info(hwnd: HWND, title: &str, text: &str) {
    let t = to_wide(title);
    let m = to_wide(text);
    unsafe {
        MessageBoxW(hwnd, m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONINFORMATION);
    }
}

pub fn msg_warn(hwnd: HWND, title: &str, text: &str) {
    let t = to_wide(title);
    let m = to_wide(text);
    unsafe {
        MessageBoxW(hwnd, m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONWARNING);
    }
}

pub fn msg_error(hwnd: HWND, title: &str, text: &str) {
    let t = to_wide(title);
    let m = to_wide(text);
    unsafe {
        MessageBoxW(hwnd, m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

pub fn msg_yes_no(hwnd: HWND, title: &str, text: &str) -> bool {
    let t = to_wide(title);
    let m = to_wide(text);
    unsafe {
        MessageBoxW(hwnd, m.as_ptr(), t.as_ptr(), MB_YESNO | MB_ICONQUESTION)
            == windows_sys::Win32::UI::WindowsAndMessaging::IDYES
    }
}

/// Checks whether Microsoft Edge WebView2 Evergreen Runtime is installed on this PC.
pub fn is_webview2_installed() -> bool {
    const KEYS: &[(HKEY, &str)] = &[
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
        ),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
        ),
        (
            HKEY_CURRENT_USER,
            r"Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
        ),
    ];

    let pv = to_wide("pv");
    for &(hive, subkey) in KEYS {
        let sub_w = to_wide(subkey);
        let mut hkey: HKEY = ptr::null_mut();
        let rc = unsafe { RegOpenKeyExW(hive, sub_w.as_ptr(), 0, KEY_READ, &mut hkey) };
        if rc == 0 {
            let mut buf = [0u16; 128];
            let mut size = (buf.len() * 2) as u32;
            let mut kind = 0u32;
            let qrc = unsafe {
                RegQueryValueExW(
                    hkey,
                    pv.as_ptr(),
                    ptr::null_mut(),
                    &mut kind,
                    buf.as_mut_ptr() as *mut u8,
                    &mut size,
                )
            };
            unsafe {
                RegCloseKey(hkey);
            }
            if qrc == 0 && size >= 4 {
                let s = from_wide_ptr(buf.as_ptr());
                if !s.is_empty() && s != "0.0.0.0" {
                    return true;
                }
            }
        }
    }
    false
}

/// Native Windows folder browser dialog (`SHBrowseForFolderW`).
pub fn browse_for_folder(owner: HWND, title: &str) -> Option<PathBuf> {
    let title_w = to_wide(title);
    let mut display_buf = [0u16; MAX_PATH as usize];
    let bi = BROWSEINFOW {
        hwndOwner: owner,
        pidlRoot: ptr::null_mut(),
        pszDisplayName: display_buf.as_mut_ptr(),
        lpszTitle: title_w.as_ptr(),
        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
        lpfn: None,
        lParam: 0,
        iImage: 0,
    };

    unsafe {
        let pidl = SHBrowseForFolderW(&bi);
        if pidl.is_null() {
            return None;
        }
        let mut path_buf = [0u16; 4096];
        let ok = SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr());
        CoTaskMemFree(pidl as *const c_void);
        if ok != 0 {
            let s = from_wide_ptr(path_buf.as_ptr());
            if !s.is_empty() {
                return Some(PathBuf::from(s));
            }
        }
    }
    None
}

// ============================================================================
// Native COM `.lnk` Shortcut Creation (`IShellLinkW` + `IPersistFile`)
// ============================================================================

const CLSID_SHELL_LINK: GUID = GUID {
    data1: 0x00021401,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_ISHELL_LINK_W: GUID = GUID {
    data1: 0x000214F9,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_IPERSIST_FILE: GUID = GUID {
    data1: 0x0000010B,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

#[repr(C)]
struct IShellLinkWVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_path: *const c_void,
    get_id_list: *const c_void,
    set_id_list: *const c_void,
    get_description: *const c_void,
    set_description: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
    get_working_directory: *const c_void,
    set_working_directory: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
    get_arguments: *const c_void,
    set_arguments: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
    get_hotkey: *const c_void,
    set_hotkey: *const c_void,
    get_show_cmd: *const c_void,
    set_show_cmd: *const c_void,
    get_icon_location: *const c_void,
    set_icon_location: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32,
    set_relative_path: *const c_void,
    resolve: *const c_void,
    set_path: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
}

#[repr(C)]
struct IPersistFileVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_class_id: *const c_void,
    is_dirty: *const c_void,
    load: *const c_void,
    save: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32,
    save_completed: *const c_void,
    get_cur_file: *const c_void,
}

/// Creates a genuine Windows `.lnk` shortcut via COM without spawning external scripts.
pub fn create_shortcut(
    lnk_path: &Path,
    target_exe: &Path,
    working_dir: &Path,
    description: &str,
    icon_path: &Path,
) -> Result<(), String> {
    if let Some(parent) = lnk_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create shortcut dir: {e}"))?;
    }

    unsafe {
        let co_hr = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let should_uninit = co_hr == S_OK || co_hr == S_FALSE;

        let mut sl_ptr: *mut c_void = ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_SHELL_LINK,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_ISHELL_LINK_W,
            &mut sl_ptr,
        );
        if hr < 0 || sl_ptr.is_null() {
            if should_uninit {
                CoUninitialize();
            }
            return Err(format!("CoCreateInstance(ShellLink) failed: 0x{:08x}", hr as u32));
        }

        let sl_vtbl = *(sl_ptr as *const *const IShellLinkWVtbl);
        let target_w = to_wide(&target_exe.display().to_string());
        let work_w = to_wide(&working_dir.display().to_string());
        let desc_w = to_wide(description);
        let icon_w = to_wide(&icon_path.display().to_string());

        let _ = ((*sl_vtbl).set_path)(sl_ptr, target_w.as_ptr());
        let _ = ((*sl_vtbl).set_working_directory)(sl_ptr, work_w.as_ptr());
        let _ = ((*sl_vtbl).set_description)(sl_ptr, desc_w.as_ptr());
        let _ = ((*sl_vtbl).set_icon_location)(sl_ptr, icon_w.as_ptr(), 0);

        let mut pf_ptr: *mut c_void = ptr::null_mut();
        let qhr = ((*sl_vtbl).query_interface)(sl_ptr, &IID_IPERSIST_FILE, &mut pf_ptr);
        let mut save_res = Ok(());
        if qhr >= 0 && !pf_ptr.is_null() {
            let pf_vtbl = *(pf_ptr as *const *const IPersistFileVtbl);
            let lnk_w = to_wide(&lnk_path.display().to_string());
            let shr = ((*pf_vtbl).save)(pf_ptr, lnk_w.as_ptr(), 1);
            if shr < 0 {
                save_res = Err(format!("IPersistFile::Save failed: 0x{:08x}", shr as u32));
            }
            ((*pf_vtbl).release)(pf_ptr);
        } else {
            save_res = Err(format!("QueryInterface(IPersistFile) failed: 0x{:08x}", qhr as u32));
        }

        ((*sl_vtbl).release)(sl_ptr);
        if should_uninit {
            CoUninitialize();
        }
        save_res
    }
}

// ============================================================================
// Windows Apps & Features (`HKCU\...\Uninstall\Hand2Note5`) Registry
// ============================================================================

fn reg_set_sz(hkey: HKEY, name: &str, value: &str) {
    let n = to_wide(name);
    let v = to_wide(value);
    unsafe {
        let _ = RegSetValueExW(
            hkey,
            n.as_ptr(),
            0,
            REG_SZ,
            v.as_ptr() as *const u8,
            (v.len() * 2) as u32,
        );
    }
}

fn reg_set_dword(hkey: HKEY, name: &str, value: u32) {
    let n = to_wide(name);
    unsafe {
        let _ = RegSetValueExW(
            hkey,
            n.as_ptr(),
            0,
            REG_DWORD,
            (&raw const value) as *const u8,
            4,
        );
    }
}

pub fn register_uninstall_entry(install_dir: &Path, total_bytes: u64) -> Result<(), String> {
    let sub_w = to_wide(UNINSTALL_REG_SUBKEY);
    let mut hkey: HKEY = ptr::null_mut();
    let rc = unsafe { RegCreateKeyW(HKEY_CURRENT_USER, sub_w.as_ptr(), &mut hkey) };
    if rc != 0 {
        return Err(format!("RegCreateKeyW failed with code {rc}"));
    }

    let app_exe = install_dir.join("Bulochka-h5.exe");
    let uninst_exe = install_dir.join("Uninstall Bulochka-h5.exe");
    let est_kb = ((total_bytes + 1023) / 1024).max(1) as u32;

    reg_set_sz(hkey, "DisplayName", APP_DISPLAY_NAME);
    reg_set_sz(hkey, "DisplayVersion", APP_VERSION);
    reg_set_sz(hkey, "Publisher", APP_PUBLISHER);
    reg_set_sz(hkey, "InstallLocation", &install_dir.display().to_string());
    reg_set_sz(hkey, "DisplayIcon", &format!("{},0", app_exe.display()));
    reg_set_sz(hkey, "UninstallString", &format!("\"{}\"", uninst_exe.display()));
    reg_set_sz(
        hkey,
        "QuietUninstallString",
        &format!("\"{}\" --silent", uninst_exe.display()),
    );
    reg_set_dword(hkey, "EstimatedSize", est_kb);
    reg_set_dword(hkey, "NoModify", 1);
    reg_set_dword(hkey, "NoRepair", 1);

    unsafe {
        RegCloseKey(hkey);
    }
    Ok(())
}

pub fn remove_uninstall_entry() {
    let sub_w = to_wide(UNINSTALL_REG_SUBKEY);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, sub_w.as_ptr());
    }
}
