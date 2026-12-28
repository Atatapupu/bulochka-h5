//! Windows-specific native DWM dark titlebar theming, smooth WebView2 resize throttling,
//! and native startup error dialogs.

#[cfg(test)]
pub(crate) static SHUTDOWN_FLAG_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(windows)]
mod imp {
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, INVALID_HANDLE_VALUE,
        LPARAM, LRESULT, RECT, WPARAM,
    };
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    use windows_sys::Win32::Graphics::Gdi::{
        CreateSolidBrush, DeleteObject, FillRect, GetMonitorInfoW, MonitorFromWindow, HBRUSH, HDC,
        MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows_sys::Win32::System::SystemInformation::{
        GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    };
    use windows_sys::Win32::System::Threading::CreateMutexW;

    unsafe extern "system" {
        fn RegisterApplicationRestart(pwzCommandline: *const u16, dwFlags: u32) -> i32;
    }
    #[cfg(not(feature = "offline"))]
    use windows_sys::Win32::UI::Shell::{
        DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass, ShellExecuteW,
    };
    #[cfg(feature = "offline")]
    use windows_sys::Win32::UI::Shell::{
        DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass,
    };
    #[cfg(not(feature = "offline"))]
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClientRect, GetPropW, GetWindowRect, IsIconic, IsWindowVisible, KillTimer,
        MessageBoxW, PostMessageW, SetForegroundWindow, SetPropW, SetTimer, ShowWindow,
        MB_ICONERROR, MB_OK, SIZE_MINIMIZED, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL, WM_ENTERSIZEMOVE,
        WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_MOVE, WM_MOVING, WM_NCDESTROY, WM_SIZE, WM_TIMER,
    };
    #[cfg(feature = "offline")]
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClientRect, GetPropW, GetWindowRect, IsIconic, IsWindowVisible, KillTimer,
        MessageBoxW, PostMessageW, SetForegroundWindow, SetPropW, SetTimer, ShowWindow,
        MB_ICONERROR, MB_OK, SIZE_MINIMIZED, SW_RESTORE, SW_SHOW, WM_ENTERSIZEMOVE,
        WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_MOVE, WM_MOVING, WM_NCDESTROY, WM_SIZE, WM_TIMER,
    };

    const RESTART_NO_CRASH: u32 = 1;
    const RESTART_NO_HANG: u32 = 2;
    const RESTART_NO_REBOOT: u32 = 8;
    const WM_QUERYENDSESSION: u32 = 0x0011;
    const WM_ENDSESSION: u32 = 0x0016;
    const ENDSESSION_CLOSEAPP: u32 = 0x0000_0001;
    pub const WM_APP_DEFERRED_OPS: u32 = 0x8000 + 0x4852;

    static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
    static ENDSESSION_REQUESTED: AtomicBool = AtomicBool::new(false);

    #[inline]
    pub fn is_shutdown_requested() -> bool {
        SHUTDOWN_REQUESTED.load(Ordering::Acquire) || ENDSESSION_REQUESTED.load(Ordering::Acquire)
    }

    #[inline]
    pub fn mark_shutdown_requested() {
        SHUTDOWN_REQUESTED.store(true, Ordering::Release);
    }

    thread_local! {
        static DEFERRED_OPS_HANDLER: RefCell<Option<Rc<dyn Fn()>>> = RefCell::new(None);
        static IN_DEFERRED_OPS: Cell<bool> = const { Cell::new(false) };
        static DEFERRED_OPS_REPOST: Cell<bool> = const { Cell::new(false) };
    }

    pub fn set_deferred_ops_handler(handler: Option<Rc<dyn Fn()>>) {
        DEFERRED_OPS_HANDLER.with(|slot| {
            *slot.borrow_mut() = handler;
        });
    }

    pub fn post_deferred_ops(hwnd_raw: isize) {
        if hwnd_raw == 0 {
            return;
        }
        unsafe {
            let _ = PostMessageW(hwnd_raw as HWND, WM_APP_DEFERRED_OPS, 0, 0);
        }
    }

    /// `DWMWA_USE_IMMERSIVE_DARK_MODE` (Windows 10 20H1+ & Windows 11).
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    /// Legacy pre-20H1 Windows 10 immersive dark mode attribute fallback.
    const DWMWA_USE_IMMERSIVE_DARK_MODE_BEFORE_20H1: u32 = 19;
    /// `DWMWA_BORDER_COLOR` (Windows 11 Build 22000+).
    const DWMWA_BORDER_COLOR: u32 = 34;
    /// `DWMWA_CAPTION_COLOR` (Windows 11 Build 22000+).
    const DWMWA_CAPTION_COLOR: u32 = 35;
    /// `DWMWA_TEXT_COLOR` (Windows 11 Build 22000+).
    const DWMWA_TEXT_COLOR: u32 = 36;

    const SMOOTH_RESIZE_SUBCLASS_ID: usize = 0x4832_4E35;
    const RESIZE_FLUSH_TIMER_ID: usize = 0x4832_0001;
    /// Cap live WebView2 `SetBounds` COM round-trips during border drag to ~30 Hz (eliminates
    /// 500–1000 Hz mouse-driven DWM/DirectComposition resize freezes on Windows 11).
    const RESIZE_THROTTLE_MS: u64 = 33;

    #[inline]
    const fn colorref(r: u8, g: u8, b: u8) -> u32 {
        (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
    }

    struct SmoothResizeState {
        in_sizemove: Cell<bool>,
        pending_size: Cell<bool>,
        pending_move: Cell<bool>,
        timer_active: Cell<bool>,
        destroying: Cell<bool>,
        last_size_tick: Cell<u64>,
        last_move_tick: Cell<u64>,
        last_size_wparam: Cell<WPARAM>,
        last_move_lparam: Cell<LPARAM>,
        bg_brush: HBRUSH,
    }

    #[inline]
    fn pack_size_lparam(w: i32, h: i32) -> LPARAM {
        let lo = (w.max(0) as u32 & 0xFFFF) as usize;
        let hi = ((h.max(0) as u32 & 0xFFFF) as usize) << 16;
        (lo | hi) as LPARAM
    }

    unsafe extern "system" fn smooth_resize_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _uid_subclass: usize,
        dw_ref_data: usize,
    ) -> LRESULT {
        let state_ptr = dw_ref_data as *mut SmoothResizeState;
        if state_ptr.is_null() {
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        }
        // Shared reference only (Cell fields) so re-entrant Win32 calls across DefSubclassProc
        // never violate &mut aliasing rules.
        let state: &SmoothResizeState = unsafe { &*state_ptr };

        match msg {
            WM_ERASEBKGND => {
                if !state.bg_brush.is_null() {
                    let mut rc = RECT {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    };
                    unsafe {
                        if GetClientRect(hwnd, &mut rc) != 0 {
                            let _ = FillRect(wparam as HDC, &rc, state.bg_brush);
                            return 1;
                        }
                    }
                }
            }
            WM_ENTERSIZEMOVE => {
                state.in_sizemove.set(true);
                state.pending_size.set(false);
                state.pending_move.set(false);
                state.last_size_tick.set(0);
                state.last_move_tick.set(0);
            }
            WM_SIZE if wparam == SIZE_MINIMIZED as usize => {
                if state.timer_active.replace(false) {
                    unsafe {
                        let _ = KillTimer(hwnd, RESIZE_FLUSH_TIMER_ID);
                    }
                }
                state.pending_size.set(false);
            }
            WM_SIZE if state.in_sizemove.get() => {
                let now = unsafe { GetTickCount64() };
                state.last_size_wparam.set(wparam);
                if now.saturating_sub(state.last_size_tick.get()) < RESIZE_THROTTLE_MS {
                    state.pending_size.set(true);
                    if !state.timer_active.replace(true) {
                        unsafe {
                            let _ = SetTimer(hwnd, RESIZE_FLUSH_TIMER_ID, 36, None);
                        }
                    }
                    // Swallow intermediate high-Hz WM_SIZE before wry calls blocking SetBounds COM IPC
                    return 0;
                }
                if state.timer_active.replace(false) {
                    unsafe {
                        let _ = KillTimer(hwnd, RESIZE_FLUSH_TIMER_ID);
                    }
                }
                state.last_size_tick.set(now);
                state.pending_size.set(false);
            }
            WM_MOVING if state.in_sizemove.get() => {
                let now = unsafe { GetTickCount64() };
                if now.saturating_sub(state.last_move_tick.get()) < RESIZE_THROTTLE_MS {
                    // Let Win32/tao keep the drag smooth without spamming NotifyParentWindowPositionChanged
                    return 1;
                }
                state.last_move_tick.set(now);
            }
            WM_MOVE if state.in_sizemove.get() => {
                // `wry` invokes `NotifyParentWindowPositionChanged()` on BOTH WM_MOVE and WM_MOVING;
                // throttle WM_MOVE during active drag too and flush exact client origin on WM_EXITSIZEMOVE!
                let now = unsafe { GetTickCount64() };
                state.last_move_lparam.set(lparam);
                if now.saturating_sub(state.last_move_tick.get()) < RESIZE_THROTTLE_MS {
                    state.pending_move.set(true);
                    return 0;
                }
                state.last_move_tick.set(now);
                state.pending_move.set(false);
            }
            WM_TIMER if wparam == RESIZE_FLUSH_TIMER_ID => {
                unsafe {
                    let _ = KillTimer(hwnd, RESIZE_FLUSH_TIMER_ID);
                }
                state.timer_active.set(false);
                if state.pending_size.replace(false) {
                    state.last_size_tick.set(unsafe { GetTickCount64() });
                    let mut rc = RECT {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    };
                    unsafe {
                        if GetClientRect(hwnd, &mut rc) != 0 {
                            let lp = pack_size_lparam(rc.right - rc.left, rc.bottom - rc.top);
                            let _ = DefSubclassProc(hwnd, WM_SIZE, state.last_size_wparam.get(), lp);
                        }
                    }
                }
                return 0;
            }
            WM_EXITSIZEMOVE => {
                if state.timer_active.replace(false) {
                    unsafe {
                        let _ = KillTimer(hwnd, RESIZE_FLUSH_TIMER_ID);
                    }
                }
                state.in_sizemove.set(false);
                if state.pending_size.replace(false) {
                    let mut rc = RECT {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    };
                    unsafe {
                        if GetClientRect(hwnd, &mut rc) != 0 {
                            let lp = pack_size_lparam(rc.right - rc.left, rc.bottom - rc.top);
                            let _ = DefSubclassProc(hwnd, WM_SIZE, state.last_size_wparam.get(), lp);
                        }
                    }
                }
                if state.pending_move.replace(false) {
                    let move_lp = state.last_move_lparam.get();
                    unsafe {
                        let _ = DefSubclassProc(hwnd, WM_MOVE, 0, move_lp);
                    }
                }
            }
            WM_APP_DEFERRED_OPS => {
                let already_running = IN_DEFERRED_OPS.with(|flag| {
                    if flag.get() {
                        DEFERRED_OPS_REPOST.with(|rp| rp.set(true));
                        true
                    } else {
                        flag.set(true);
                        false
                    }
                });
                if already_running {
                    return 0;
                }
                struct InOpsGuard;
                impl Drop for InOpsGuard {
                    fn drop(&mut self) {
                        IN_DEFERRED_OPS.with(|flag| flag.set(false));
                    }
                }
                let _guard = InOpsGuard;
                loop {
                    DEFERRED_OPS_REPOST.with(|rp| rp.set(false));
                    let cb_opt = DEFERRED_OPS_HANDLER.with(|slot| slot.borrow().clone());
                    if let Some(cb) = cb_opt {
                        cb();
                    }
                    if !DEFERRED_OPS_REPOST.with(|rp| rp.get()) {
                        break;
                    }
                }
                return 0;
            }
            WM_QUERYENDSESSION if (lparam as u32 & ENDSESSION_CLOSEAPP) != 0 => {
                // Tell Windows Restart Manager it is safe to shut down for MSI in-use upgrades.
                // Do NOT set `SHUTDOWN_REQUESTED` prematurely in case another app or the user vetoes shutdown.
                return 1;
            }
            WM_ENDSESSION => {
                if wparam != 0 {
                    ENDSESSION_REQUESTED.store(true, Ordering::Release);
                } else {
                    ENDSESSION_REQUESTED.store(false, Ordering::Release);
                }
            }
            WM_NCDESTROY => {
                if state.destroying.replace(true) {
                    return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
                }
                if state.timer_active.replace(false) {
                    unsafe {
                        let _ = KillTimer(hwnd, RESIZE_FLUSH_TIMER_ID);
                    }
                }
                let brush = state.bg_brush;
                unsafe {
                    let _ = RemoveWindowSubclass(
                        hwnd,
                        Some(smooth_resize_subclass_proc),
                        SMOOTH_RESIZE_SUBCLASS_ID,
                    );
                }
                let res = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
                unsafe {
                    if !brush.is_null() {
                        let _ = DeleteObject(brush as _);
                    }
                    drop(Box::from_raw(state_ptr));
                }
                return res;
            }
            _ => {}
        }

        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    /// Installs a Win32 window subclass ABOVE `wry`'s WebView2 parent subclass (must be called
    /// right AFTER `WebViewBuilder::build(&window)`!) so live mouse drags throttle WebView2
    /// `SetBounds` IPC to ~30 Hz with instant pixel-exact catch-up and graphite `#111315` fill.
    pub fn attach_smooth_resize_subclass(hwnd_raw: isize) {
        let hwnd: HWND = hwnd_raw as HWND;
        let bg_brush = unsafe { CreateSolidBrush(colorref(0x11, 0x13, 0x15)) };
        let boxed = Box::new(SmoothResizeState {
            in_sizemove: Cell::new(false),
            pending_size: Cell::new(false),
            pending_move: Cell::new(false),
            timer_active: Cell::new(false),
            destroying: Cell::new(false),
            last_size_tick: Cell::new(0),
            last_move_tick: Cell::new(0),
            last_size_wparam: Cell::new(0),
            last_move_lparam: Cell::new(0),
            bg_brush,
        });
        let raw_ptr = Box::into_raw(boxed);
        let ok = unsafe {
            SetWindowSubclass(
                hwnd,
                Some(smooth_resize_subclass_proc),
                SMOOTH_RESIZE_SUBCLASS_ID,
                raw_ptr as usize,
            )
        };
        if ok == 0 {
            unsafe {
                let s = Box::from_raw(raw_ptr);
                if !s.bg_brush.is_null() {
                    let _ = DeleteObject(s.bg_brush as _);
                }
            }
        }
    }

    /// Applies Windows 11 native dark titlebar + PokerDesk `#111315` warm graphite caption color,
    /// `#efebe4` warm cream title text, and subtle `#262a2e` window border.
    pub fn apply_dark_titlebar(hwnd_raw: isize) {
        let hwnd: HWND = hwnd_raw as HWND;
        let dark_enabled: i32 = 1;

        unsafe {
            let hr = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&raw const dark_enabled) as *const c_void,
                size_of::<i32>() as u32,
            );
            if hr != 0 {
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_USE_IMMERSIVE_DARK_MODE_BEFORE_20H1,
                    (&raw const dark_enabled) as *const c_void,
                    size_of::<i32>() as u32,
                );
            }

            // Windows 11 warm graphite `#111315` titlebar caption, `#efebe4` text, `#262a2e` border.
            // On Windows 10 these return E_INVALIDARG and are safely ignored.
            let caption_bg: u32 = colorref(0x11, 0x13, 0x15);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR,
                (&raw const caption_bg) as *const c_void,
                size_of::<u32>() as u32,
            );

            let caption_text: u32 = colorref(0xef, 0xeb, 0xe4);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TEXT_COLOR,
                (&raw const caption_text) as *const c_void,
                size_of::<u32>() as u32,
            );

            let border_color: u32 = colorref(0x26, 0x2a, 0x2e);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                (&raw const border_color) as *const c_void,
                size_of::<u32>() as u32,
            );
        }
    }

    /// Returns a compact summary of host physical RAM and Windows commit (pagefile) headroom.
    pub fn system_memory_summary() -> String {
        let mut st = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            dwMemoryLoad: 0,
            ullTotalPhys: 0,
            ullAvailPhys: 0,
            ullTotalPageFile: 0,
            ullAvailPageFile: 0,
            ullTotalVirtual: 0,
            ullAvailVirtual: 0,
            ullAvailExtendedVirtual: 0,
        };
        let ok = unsafe { GlobalMemoryStatusEx(&mut st) };
        if ok == 0 {
            return "RAM: unavailable".to_string();
        }
        let mib = 1024 * 1024;
        format!(
            "RAM load {}% | phys avail {} / {} MiB | commit avail {} / {} MiB",
            st.dwMemoryLoad,
            st.ullAvailPhys / mib,
            st.ullTotalPhys / mib,
            st.ullAvailPageFile / mib,
            st.ullTotalPageFile / mib
        )
    }

    /// No-op in the thin launcher EXE: registering `SetUnhandledExceptionFilter` directly in an
    /// unsigned launcher stub triggered heuristic false positives (`Gen:Variant.Doina`).
    /// Rust panics are still logged to `crash.log` via `std::panic::set_hook`.
    pub fn install_unhandled_exception_filter(_crash_log_path: &Path) {}

    /// Tags the primary window via a unique Win32 window property so a second instance locates it
    /// without calling `OpenProcess` or `QueryFullProcessImageNameW`.
    const MAIN_WINDOW_PROP_W: &str = if cfg!(feature = "offline") {
        "BulochkaH5Offline_MainWindow_v1\0"
    } else {
        "BulochkaH5_MainWindow_v1\0"
    };
    const SINGLE_INSTANCE_MUTEX_NAME: &str = if cfg!(feature = "offline") {
        "Local\\BulochkaH5Offline_SingleInstance_v1\0"
    } else {
        "Local\\Hand2Note5_SingleInstance_v1\0"
    };

    pub fn mark_main_window(hwnd_raw: isize) {
        if hwnd_raw == 0 {
            return;
        }
        let prop_w: Vec<u16> = MAIN_WINDOW_PROP_W.encode_utf16().collect();
        unsafe {
            let _ = SetPropW(hwnd_raw as HWND, prop_w.as_ptr(), 1isize as HANDLE);
        }
    }

    /// Shows a native Windows error dialog (critical when running under `windows_subsystem = "windows"`).
    pub fn show_error_dialog(title: &str, message: &str) {
        let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let msg_w: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                msg_w.as_ptr(),
                title_w.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }

    /// RAII named Windows mutex guard ensuring only one default desktop instance runs at a time.
    pub struct SingleInstanceGuard(HANDLE);

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn is_h2n5_process_hwnd(hwnd: HWND) -> bool {
        let prop_w: Vec<u16> = MAIN_WINDOW_PROP_W.encode_utf16().collect();
        unsafe { !GetPropW(hwnd, prop_w.as_ptr()).is_null() }
    }

    unsafe extern "system" fn find_h2n5_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            if is_h2n5_process_hwnd(hwnd) {
                let target = lparam as *mut HWND;
                if !target.is_null() {
                    *target = hwnd;
                }
                return 0;
            }
            1
        }
    }

    /// Registers `Hand2Note 5.exe` with Windows Restart Manager so interactive MSI upgrades
    /// (`MsiRMFilesInUse`) automatically relaunch the desktop app once the update finishes.
    pub fn register_application_restart() -> bool {
        let cmd_w: Vec<u16> = "--restarted\0".encode_utf16().collect();
        let hr = unsafe {
            RegisterApplicationRestart(
                cmd_w.as_ptr(),
                RESTART_NO_CRASH | RESTART_NO_HANG | RESTART_NO_REBOOT,
            )
        };
        hr == 0
    }

    /// Acquires the per-session named mutex `Local\Hand2Note5_SingleInstance_v1`.
    /// When another instance already holds it (`ERROR_ALREADY_EXISTS`), locates the running
    /// `"Hand2Note 5"` window, restores/shows and focuses it, and returns `None`.
    /// If no visible window exists (e.g. previous instance is finishing shutdown during MSI
    /// Restart Manager handoff), retries briefly before giving up.
    pub fn acquire_single_instance_or_focus() -> Option<SingleInstanceGuard> {
        let name_w: Vec<u16> = SINGLE_INSTANCE_MUTEX_NAME
            .encode_utf16()
            .collect();
        unsafe {
            for attempt in 0..30 {
                let handle = CreateMutexW(std::ptr::null(), 1, name_w.as_ptr());
                if handle.is_null() {
                    return Some(SingleInstanceGuard(std::ptr::null_mut()));
                }
                if GetLastError() != ERROR_ALREADY_EXISTS {
                    return Some(SingleInstanceGuard(handle));
                }
                let _ = CloseHandle(handle);
                let mut found_hwnd: HWND = std::ptr::null_mut();
                let _ = EnumWindows(
                    Some(find_h2n5_window_proc),
                    (&raw mut found_hwnd) as LPARAM,
                );
                if !found_hwnd.is_null() {
                    if IsIconic(found_hwnd) != 0 {
                        let _ = ShowWindow(found_hwnd, SW_RESTORE);
                    } else {
                        let _ = ShowWindow(found_hwnd, SW_SHOW);
                    }
                    let _ = SetForegroundWindow(found_hwnd);
                    return None;
                }
                if attempt < 29 {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            None
        }
    }

    /// Opens an external `http://` or `https://` URL in the user's default system browser
    /// via Win32 `ShellExecuteW`. Strictly rejects non-HTTP(S) schemes.
    #[cfg(not(feature = "offline"))]
    pub fn open_external_url(url: &str) -> bool {
        let trimmed = url.trim();
        let lower = trimmed.to_ascii_lowercase();
        if !(lower.starts_with("https://") || lower.starts_with("http://")) {
            return false;
        }
        let op_w: Vec<u16> = "open\0".encode_utf16().collect();
        let url_w: Vec<u16> = trimmed.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let hinst = ShellExecuteW(
                std::ptr::null_mut(),
                op_w.as_ptr(),
                url_w.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
            (hinst as isize) > 32
        }
    }

    #[cfg(feature = "offline")]
    #[allow(dead_code)]
    pub fn open_external_url(_url: &str) -> bool {
        false
    }

    /// Returns the usable work area (`rcWork`, excluding taskbar and docked toolbars)
    /// in physical screen pixels for the monitor containing `hwnd_raw`.
    pub fn monitor_work_area_for_hwnd(hwnd_raw: isize) -> Option<super::WorkAreaRect> {
        let hwnd = hwnd_raw as HWND;
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if hmon.is_null() {
            return None;
        }
        let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if unsafe { GetMonitorInfoW(hmon, &mut mi) } == 0 {
            return None;
        }
        let rc = mi.rcWork;
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;
        if w <= 0 || h <= 0 {
            return None;
        }
        Some(super::WorkAreaRect {
            left: rc.left,
            top: rc.top,
            width: w,
            height: h,
        })
    }

    /// Returns `(extra_width, extra_height)` between the outer window frame (`GetWindowRect`)
    /// and its client area (`GetClientRect`) in physical pixels for `hwnd_raw`.
    pub fn outer_frame_overhead_for_hwnd(hwnd_raw: isize) -> Option<(i32, i32)> {
        if hwnd_raw == 0 {
            return None;
        }
        let hwnd = hwnd_raw as HWND;
        unsafe {
            if IsIconic(hwnd) != 0 {
                return None;
            }
            let mut wr: RECT = std::mem::zeroed();
            let mut cr: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd, &mut wr) == 0 || GetClientRect(hwnd, &mut cr) == 0 {
                return None;
            }
            let extra_w = (wr.right - wr.left) - (cr.right - cr.left);
            let extra_h = (wr.bottom - wr.top) - (cr.bottom - cr.top);
            if !(0..=128).contains(&extra_w) || !(0..=200).contains(&extra_h) {
                return None;
            }
            Some((extra_w, extra_h))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn shutdown_requested_persists_when_endsession_cleared() {
            let _guard = crate::win32::SHUTDOWN_FLAG_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let prev = SHUTDOWN_REQUESTED.swap(false, Ordering::AcqRel);
            ENDSESSION_REQUESTED.store(false, Ordering::Release);
            mark_shutdown_requested();
            ENDSESSION_REQUESTED.store(true, Ordering::Release);
            assert!(is_shutdown_requested());
            ENDSESSION_REQUESTED.store(false, Ordering::Release);
            assert!(
                is_shutdown_requested(),
                "explicit SHUTDOWN_REQUESTED must persist when ENDSESSION_REQUESTED clears"
            );
            SHUTDOWN_REQUESTED.store(prev, Ordering::Release);
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};
    static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
    pub struct SingleInstanceGuard;
    pub fn is_shutdown_requested() -> bool {
        SHUTDOWN_REQUESTED.load(Ordering::Acquire)
    }
    pub fn mark_shutdown_requested() {
        SHUTDOWN_REQUESTED.store(true, Ordering::Release);
    }
    pub fn set_deferred_ops_handler(_handler: Option<Rc<dyn Fn()>>) {}
    pub fn post_deferred_ops(_hwnd_raw: isize) {}
    pub fn acquire_single_instance_or_focus() -> Option<SingleInstanceGuard> {
        Some(SingleInstanceGuard)
    }
    #[cfg(not(feature = "offline"))]
    pub fn open_external_url(url: &str) -> bool {
        let lower = url.trim().to_ascii_lowercase();
        if !(lower.starts_with("https://") || lower.starts_with("http://")) {
            return false;
        }
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("open").arg(url).spawn().is_ok()
        }
        #[cfg(all(not(target_os = "macos"), not(windows)))]
        {
            std::process::Command::new("xdg-open").arg(url).spawn().is_ok()
        }
    }
    #[cfg(feature = "offline")]
    #[allow(dead_code)]
    pub fn open_external_url(_url: &str) -> bool {
        false
    }
    pub fn register_application_restart() -> bool {
        false
    }
    pub fn attach_smooth_resize_subclass(_hwnd_raw: isize) {}
    pub fn apply_dark_titlebar(_hwnd_raw: isize) {}
    pub fn system_memory_summary() -> String {
        "RAM: n/a".to_string()
    }
    pub fn install_unhandled_exception_filter(_crash_log_path: &Path) {}
    pub fn mark_main_window(_hwnd_raw: isize) {}
    pub fn show_error_dialog(title: &str, message: &str) {
        eprintln!("{title}: {message}");
    }
    pub fn monitor_work_area_for_hwnd(_hwnd_raw: isize) -> Option<super::WorkAreaRect> {
        None
    }
    pub fn outer_frame_overhead_for_hwnd(_hwnd_raw: isize) -> Option<(i32, i32)> {
        None
    }
}

#[cfg(not(feature = "offline"))]
pub use imp::open_external_url;
pub use imp::{
    acquire_single_instance_or_focus, apply_dark_titlebar, attach_smooth_resize_subclass,
    install_unhandled_exception_filter, is_shutdown_requested, mark_main_window,
    mark_shutdown_requested,
    monitor_work_area_for_hwnd, outer_frame_overhead_for_hwnd,
    post_deferred_ops, register_application_restart, set_deferred_ops_handler, show_error_dialog,
    system_memory_summary, SingleInstanceGuard,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkAreaRect {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}
