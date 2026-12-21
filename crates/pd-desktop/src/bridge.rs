//! Native PE import-table bridge to `pokerdesk.dll` on Windows (`dlopen`/`dlsym` on Unix).
//!
//! Keeps `pd-server`, `axum`, `tokio`, `rusqlite`, and the entire poker engine inside a single
//! `pokerdesk.dll` binary while avoiding runtime `LoadLibraryExW` + `GetProcAddress` stub loading
//! in `Bulochka-h5.exe`.

use crate::config::{remove_runtime_info, strip_win_verbatim_prefix, ServerConfig};
use crate::window_host::{DesktopCommand, DesktopWindowHost, OpenHandWindowRequest};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::ffi::{c_char, c_void, CStr, CString};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
#[cfg(windows)]
use std::sync::OnceLock;
#[cfg(not(windows))]
use std::collections::HashMap;
#[cfg(not(windows))]
use std::sync::{Mutex, OnceLock};
use tao::event_loop::EventLoopProxy;

const EXPECTED_DESKTOP_ABI_VERSION: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct PdDesktopHostCallbacks {
    ctx: *mut c_void,
    open_hand_window: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            req_json_utf8: *const c_char,
            out_window_id: *mut u64,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> i32,
    >,
    set_window_always_on_top: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            window_id: u64,
            on_top: u8,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> i32,
    >,
    resize_window: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            window_id: u64,
            width: u32,
            height: u32,
            mode_utf8: *const c_char,
            auto_fit: u8,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> i32,
    >,
    get_main_zoom: Option<unsafe extern "C" fn(ctx: *mut c_void) -> f64>,
    set_main_zoom: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            zoom: f64,
            out_norm_zoom: *mut f64,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> i32,
    >,
    request_graceful_exit: Option<
        unsafe extern "C" fn(ctx: *mut c_void, err_buf: *mut c_char, err_cap: usize) -> i32,
    >,
    on_server_stopped:
        Option<unsafe extern "C" fn(ctx: *mut c_void, reason_utf8: *const c_char)>,
    is_shutdown_requested: Option<unsafe extern "C" fn(ctx: *mut c_void) -> u8>,
}

#[cfg(windows)]
unsafe extern "C" {
    fn pd_desktop_abi_version() -> u32;
    fn pd_desktop_app_version() -> *const c_char;
    fn pd_free_string(ptr: *mut c_char);
    fn pd_desktop_read_last_db_json(data_dir_utf8: *const c_char) -> *mut c_char;
    fn pd_desktop_server_start(
        config_json_utf8: *const c_char,
        out_handle: *mut *mut c_void,
    ) -> *mut c_char;
    fn pd_desktop_server_set_host(
        handle: *mut c_void,
        callbacks: *const PdDesktopHostCallbacks,
    ) -> i32;
    fn pd_desktop_server_shutdown(handle: *mut c_void) -> *mut c_char;
    fn pd_desktop_forward_db_open(
        runtime_json_path_utf8: *const c_char,
        db_path_utf8: *const c_char,
    ) -> i32;
}

#[cfg(windows)]
static ABI_CHECK: OnceLock<std::result::Result<(), String>> = OnceLock::new();

#[cfg(windows)]
fn ensure_abi_compatible() -> Result<()> {
    let res = ABI_CHECK.get_or_init(|| unsafe {
        let ver = pd_desktop_abi_version();
        if ver != EXPECTED_DESKTOP_ABI_VERSION {
            return Err(format!(
                "Incompatible pokerdesk.dll desktop ABI version: got v{ver}, expected v{EXPECTED_DESKTOP_ABI_VERSION}"
            ));
        }
        let dll_ver_ptr = pd_desktop_app_version();
        let dll_ver = if dll_ver_ptr.is_null() {
            ""
        } else {
            CStr::from_ptr(dll_ver_ptr).to_str().unwrap_or("")
        };
        let expected_app_ver = env!("H2N5_APP_VERSION");
        if dll_ver != expected_app_ver {
            return Err(format!(
                "Mismatched pokerdesk.dll version: got v{dll_ver}, expected v{expected_app_ver}. Reinstall or place matching Bulochka-h5.exe and pokerdesk.dll together."
            ));
        }
        Ok(())
    });
    match res {
        Ok(()) => Ok(()),
        Err(msg) => bail!("{msg}"),
    }
}

#[cfg(windows)]
unsafe fn take_owned_json(ptr: *mut c_char) -> Result<serde_json::Value> {
    if ptr.is_null() {
        bail!("pokerdesk.dll returned NULL JSON pointer");
    }
    let text = unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .context("pokerdesk.dll returned non-UTF-8 JSON")?
        .to_string();
    unsafe { pd_free_string(ptr) };
    serde_json::from_str(&text).context("parse JSON returned by pokerdesk.dll")
}

#[cfg(not(windows))]
mod unix {
    use super::*;
    pub type FnAbiVersion = unsafe extern "C" fn() -> u32;
    pub type FnAppVersion = unsafe extern "C" fn() -> *const c_char;
    pub type FnFreeString = unsafe extern "C" fn(ptr: *mut c_char);
    pub type FnReadLastDbJson = unsafe extern "C" fn(data_dir_utf8: *const c_char) -> *mut c_char;
    pub type FnServerStart = unsafe extern "C" fn(
        config_json_utf8: *const c_char,
        out_handle: *mut *mut c_void,
    ) -> *mut c_char;
    pub type FnServerSetHost =
        unsafe extern "C" fn(handle: *mut c_void, callbacks: *const PdDesktopHostCallbacks) -> i32;
    pub type FnServerShutdown = unsafe extern "C" fn(handle: *mut c_void) -> *mut c_char;
    pub type FnForwardDbOpen = unsafe extern "C" fn(
        runtime_json_path_utf8: *const c_char,
        db_path_utf8: *const c_char,
    ) -> i32;

    pub struct LoadedApi {
        pub free_string: FnFreeString,
        pub read_last_db_json: FnReadLastDbJson,
        pub server_start: FnServerStart,
        pub server_set_host: FnServerSetHost,
        pub server_shutdown: FnServerShutdown,
        pub forward_db_open: FnForwardDbOpen,
    }

    static BRIDGE_CACHE: OnceLock<Mutex<HashMap<PathBuf, &'static LoadedApi>>> = OnceLock::new();

    unsafe fn sym(h: *mut c_void, name: &CStr) -> Result<*const c_void> {
        let p = unsafe { libc::dlsym(h, name.as_ptr()) };
        if p.is_null() {
            bail!("shared library missing symbol '{}'", name.to_string_lossy());
        }
        Ok(p as *const c_void)
    }

    pub fn load_bridge(dll_path: &Path) -> Result<&'static LoadedApi> {
        let cache = BRIDGE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let key = dll_path.canonicalize().unwrap_or_else(|_| dll_path.to_path_buf());
        if let Ok(g) = cache.lock() {
            if let Some(&api) = g.get(&key) {
                return Ok(api);
            }
        }
        if !dll_path.is_file() {
            bail!(
                "libpokerdesk shared library not found at '{}'. Pass --dll <path> or place it next to the executable.",
                dll_path.display()
            );
        }
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(dll_path.as_os_str().as_bytes())?;
        let api: &'static LoadedApi = unsafe {
            let h = libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if h.is_null() {
                let e = libc::dlerror();
                let msg = if e.is_null() {
                    "unknown dlopen error".to_string()
                } else {
                    CStr::from_ptr(e).to_string_lossy().into_owned()
                };
                bail!("failed to dlopen '{}': {msg}", dll_path.display());
            }
            let abi_fn: FnAbiVersion = std::mem::transmute(sym(h, c"pd_desktop_abi_version")?);
            let ver = abi_fn();
            if ver != EXPECTED_DESKTOP_ABI_VERSION {
                bail!("Incompatible libpokerdesk ABI version: got v{ver}, expected v{EXPECTED_DESKTOP_ABI_VERSION}");
            }
            let app_ver_fn: FnAppVersion = std::mem::transmute(sym(h, c"pd_desktop_app_version")?);
            let ptr = app_ver_fn();
            let dll_ver = if ptr.is_null() { "" } else { CStr::from_ptr(ptr).to_str().unwrap_or("") };
            let expected = env!("H2N5_APP_VERSION");
            if dll_ver != expected {
                bail!("Mismatched libpokerdesk version: got v{dll_ver}, expected v{expected}");
            }
            Box::leak(Box::new(LoadedApi {
                free_string: std::mem::transmute(sym(h, c"pd_free_string")?),
                read_last_db_json: std::mem::transmute(sym(h, c"pd_desktop_read_last_db_json")?),
                server_start: std::mem::transmute(sym(h, c"pd_desktop_server_start")?),
                server_set_host: std::mem::transmute(sym(h, c"pd_desktop_server_set_host")?),
                server_shutdown: std::mem::transmute(sym(h, c"pd_desktop_server_shutdown")?),
                forward_db_open: std::mem::transmute(sym(h, c"pd_desktop_forward_db_open")?),
            }))
        };
        if let Ok(mut g) = cache.lock() {
            g.entry(key).or_insert(api);
        }
        Ok(api)
    }

    pub unsafe fn take_owned_json(api: &LoadedApi, ptr: *mut c_char) -> Result<serde_json::Value> {
        if ptr.is_null() {
            bail!("libpokerdesk returned NULL JSON pointer");
        }
        let text = unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .context("libpokerdesk returned non-UTF-8 JSON")?
            .to_string();
        unsafe { (api.free_string)(ptr) };
        serde_json::from_str(&text).context("parse JSON returned by libpokerdesk")
    }
}

pub fn read_last_db(dll_path: &Path, data_dir: &Path) -> Option<PathBuf> {
    let c_dir = CString::new(strip_win_verbatim_prefix(data_dir)).ok()?;
    #[cfg(windows)]
    let val = {
        ensure_abi_compatible().ok()?;
        let ptr = unsafe { pd_desktop_read_last_db_json(c_dir.as_ptr()) };
        unsafe { take_owned_json(ptr) }.ok()?
    };
    #[cfg(not(windows))]
    let val = {
        let api = unix::load_bridge(dll_path).ok()?;
        let ptr = unsafe { (api.read_last_db_json)(c_dir.as_ptr()) };
        unsafe { unix::take_owned_json(api, ptr) }.ok()?
    };
    #[cfg(windows)]
    let _ = dll_path;
    if val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    val.get("path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

pub fn forward_db_open(runtime_json_path: &Path, db_path: &Path) -> bool {
    let Ok(c_rt) = CString::new(strip_win_verbatim_prefix(runtime_json_path)) else {
        return false;
    };
    let Ok(c_db) = CString::new(strip_win_verbatim_prefix(db_path)) else {
        return false;
    };
    #[cfg(windows)]
    {
        if ensure_abi_compatible().is_err() {
            return false;
        }
        unsafe { pd_desktop_forward_db_open(c_rt.as_ptr(), c_db.as_ptr()) == 1 }
    }
    #[cfg(not(windows))]
    {
        let Some(dll) = crate::config::resolve_fallback_dll_path() else {
            return false;
        };
        let Ok(api) = unix::load_bridge(&dll) else {
            return false;
        };
        unsafe { (api.forward_db_open)(c_rt.as_ptr(), c_db.as_ptr()) == 1 }
    }
}

#[derive(Serialize)]
struct BridgeStartConfig<'a> {
    host: &'a str,
    port: u16,
    initial_db: &'a Option<PathBuf>,
    ui_dist_dir: &'a Option<PathBuf>,
    default_h2n_config: &'a PathBuf,
    dll_path: &'a Option<PathBuf>,
    ui_dist_found: bool,
    config_sqlite_path: Option<PathBuf>,
}

#[derive(Deserialize)]
struct BridgeStartResp {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    host: String,
    #[serde(default)]
    port: u16,
    #[serde(default)]
    api_token: String,
}

struct CallbackContext {
    host: Arc<dyn DesktopWindowHost>,
    proxy: EventLoopProxy<DesktopCommand>,
    runtime_info_path: PathBuf,
}

fn write_err_buf(msg: &str, buf: *mut c_char, cap: usize) {
    if buf.is_null() || cap == 0 {
        return;
    }
    let clean = msg.replace('\0', " ");
    let mut end = clean.len().min(cap.saturating_sub(1));
    while end > 0 && !clean.is_char_boundary(end) {
        end -= 1;
    }
    let bytes = &clean.as_bytes()[..end];
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), buf as *mut u8, bytes.len());
        *buf.add(bytes.len()) = 0;
    }
}

unsafe extern "C" fn cb_open_hand_window(
    ctx: *mut c_void,
    req_json_utf8: *const c_char,
    out_window_id: *mut u64,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<u64, String> {
        if ctx.is_null() || req_json_utf8.is_null() {
            return Err("null callback context or request JSON".to_string());
        }
        let ctx_ref = unsafe { &*(ctx as *const CallbackContext) };
        let req_str = unsafe { CStr::from_ptr(req_json_utf8) }
            .to_str()
            .map_err(|_| "invalid UTF-8 in OpenHandWindowRequest".to_string())?;
        let req: OpenHandWindowRequest = serde_json::from_str(req_str)
            .map_err(|e| format!("invalid OpenHandWindowRequest JSON: {e}"))?;
        ctx_ref.host.open_hand_window(req)
    }));
    match res {
        Ok(Ok(id)) => {
            if !out_window_id.is_null() {
                unsafe { *out_window_id = id };
            }
            0
        }
        Ok(Err(e)) => {
            write_err_buf(&e, err_buf, err_cap);
            -1
        }
        Err(_) => {
            write_err_buf("open_hand_window callback panicked", err_buf, err_cap);
            -1
        }
    }
}

unsafe extern "C" fn cb_set_window_always_on_top(
    ctx: *mut c_void,
    window_id: u64,
    on_top: u8,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(), String> {
        if ctx.is_null() {
            return Err("null callback context".to_string());
        }
        let ctx_ref = unsafe { &*(ctx as *const CallbackContext) };
        ctx_ref
            .host
            .set_window_always_on_top(window_id, on_top != 0)
    }));
    match res {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            write_err_buf(&e, err_buf, err_cap);
            -1
        }
        Err(_) => {
            write_err_buf("set_window_always_on_top callback panicked", err_buf, err_cap);
            -1
        }
    }
}

unsafe extern "C" fn cb_resize_window(
    ctx: *mut c_void,
    window_id: u64,
    width: u32,
    height: u32,
    mode_utf8: *const c_char,
    auto_fit: u8,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(), String> {
        if ctx.is_null() {
            return Err("null callback context".to_string());
        }
        let ctx_ref = unsafe { &*(ctx as *const CallbackContext) };
        let mode = if mode_utf8.is_null() {
            None
        } else {
            Some(
                unsafe { CStr::from_ptr(mode_utf8) }
                    .to_str()
                    .map_err(|_| "invalid UTF-8 mode".to_string())?
                    .to_string(),
            )
        };
        ctx_ref
            .host
            .resize_window(window_id, width, height, mode, auto_fit != 0)
    }));
    match res {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            write_err_buf(&e, err_buf, err_cap);
            -1
        }
        Err(_) => {
            write_err_buf("resize_window callback panicked", err_buf, err_cap);
            -1
        }
    }
}

unsafe extern "C" fn cb_get_main_zoom(ctx: *mut c_void) -> f64 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if ctx.is_null() {
            return 1.0;
        }
        let ctx_ref = unsafe { &*(ctx as *const CallbackContext) };
        ctx_ref.host.get_main_zoom()
    }))
    .unwrap_or(1.0)
}

unsafe extern "C" fn cb_set_main_zoom(
    ctx: *mut c_void,
    zoom: f64,
    out_norm_zoom: *mut f64,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<f64, String> {
        if ctx.is_null() {
            return Err("null callback context".to_string());
        }
        let ctx_ref = unsafe { &*(ctx as *const CallbackContext) };
        ctx_ref.host.set_main_zoom(zoom)
    }));
    match res {
        Ok(Ok(norm)) => {
            if !out_norm_zoom.is_null() {
                unsafe { *out_norm_zoom = norm };
            }
            0
        }
        Ok(Err(e)) => {
            write_err_buf(&e, err_buf, err_cap);
            -1
        }
        Err(_) => {
            write_err_buf("set_main_zoom callback panicked", err_buf, err_cap);
            -1
        }
    }
}

unsafe extern "C" fn cb_request_graceful_exit(
    ctx: *mut c_void,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(), String> {
        if ctx.is_null() {
            return Err("null callback context".to_string());
        }
        let ctx_ref = unsafe { &*(ctx as *const CallbackContext) };
        ctx_ref.host.request_graceful_exit()
    }));
    match res {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            write_err_buf(&e, err_buf, err_cap);
            -1
        }
        Err(_) => {
            write_err_buf("request_graceful_exit callback panicked", err_buf, err_cap);
            -1
        }
    }
}

unsafe extern "C" fn cb_on_server_stopped(ctx: *mut c_void, reason_utf8: *const c_char) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if ctx.is_null() {
            return;
        }
        let ctx_ref = unsafe { &*(ctx as *const CallbackContext) };
        if !crate::win32::is_shutdown_requested() {
            remove_runtime_info(&ctx_ref.runtime_info_path);
            let reason = if reason_utf8.is_null() {
                "embedded HTTP server exited unexpectedly".to_string()
            } else {
                unsafe { CStr::from_ptr(reason_utf8) }
                    .to_string_lossy()
                    .into_owned()
            };
            let _ = ctx_ref
                .proxy
                .send_event(DesktopCommand::ServerStopped { reason });
        }
    }));
}

unsafe extern "C" fn cb_is_shutdown_requested(_ctx: *mut c_void) -> u8 {
    std::panic::catch_unwind(|| u8::from(crate::win32::is_shutdown_requested())).unwrap_or(1)
}

pub struct BridgeServer {
    #[cfg(not(windows))]
    api: &'static unix::LoadedApi,
    handle: Option<*mut c_void>,
    host_ctx: Option<Box<CallbackContext>>,
    pub bound_addr: SocketAddr,
    pub api_token: String,
}

impl BridgeServer {
    pub fn start(
        dll_path: &Path,
        cfg: &ServerConfig,
        ui_dist_found: bool,
        config_sqlite_path: Option<PathBuf>,
    ) -> Result<Self> {
        #[cfg(windows)]
        {
            if !dll_path.is_file() {
                bail!(
                    "pokerdesk.dll not found at '{}'. Ensure pokerdesk.dll sits next to Bulochka-h5.exe or pass --dll <path>.",
                    dll_path.display()
                );
            }
            ensure_abi_compatible()?;
        }
        #[cfg(not(windows))]
        let api = unix::load_bridge(dll_path)?;

        let payload = serde_json::to_string(&BridgeStartConfig {
            host: &cfg.host,
            port: cfg.port,
            initial_db: &cfg.initial_db,
            ui_dist_dir: &cfg.ui_dist_dir,
            default_h2n_config: &cfg.default_h2n_config,
            dll_path: &cfg.dll_path,
            ui_dist_found,
            config_sqlite_path,
        })?;
        let c_payload = CString::new(payload).context("desktop config contains NUL byte")?;
        let mut handle: *mut c_void = ptr::null_mut();
        #[cfg(windows)]
        let val = {
            let raw_ptr = unsafe { pd_desktop_server_start(c_payload.as_ptr(), &mut handle) };
            unsafe { take_owned_json(raw_ptr) }?
        };
        #[cfg(not(windows))]
        let val = {
            let raw_ptr = unsafe { (api.server_start)(c_payload.as_ptr(), &mut handle) };
            unsafe { unix::take_owned_json(api, raw_ptr) }?
        };
        let parsed: BridgeStartResp =
            serde_json::from_value(val).context("decode bridge start response")?;
        if !parsed.ok {
            let err = parsed
                .error
                .unwrap_or_else(|| "unknown pd_desktop_server_start failure".to_string());
            bail!("{err}");
        }
        if handle.is_null() {
            bail!("pd_desktop_server_start succeeded with NULL server handle");
        }
        let ip: IpAddr = parsed
            .host
            .parse()
            .with_context(|| format!("invalid bound host '{}'", parsed.host))?;
        let bound_addr = SocketAddr::new(ip, parsed.port);
        Ok(Self {
            #[cfg(not(windows))]
            api,
            handle: Some(handle),
            host_ctx: None,
            bound_addr,
            api_token: parsed.api_token,
        })
    }

    pub fn set_host(
        &mut self,
        host: Arc<dyn DesktopWindowHost>,
        proxy: EventLoopProxy<DesktopCommand>,
        runtime_info_path: PathBuf,
    ) {
        let Some(handle) = self.handle else {
            return;
        };
        let mut ctx_box = Box::new(CallbackContext {
            host,
            proxy,
            runtime_info_path,
        });
        let raw_ctx = (&mut *ctx_box as *mut CallbackContext) as *mut c_void;
        let cbs = PdDesktopHostCallbacks {
            ctx: raw_ctx,
            open_hand_window: Some(cb_open_hand_window),
            set_window_always_on_top: Some(cb_set_window_always_on_top),
            resize_window: Some(cb_resize_window),
            get_main_zoom: Some(cb_get_main_zoom),
            set_main_zoom: Some(cb_set_main_zoom),
            request_graceful_exit: Some(cb_request_graceful_exit),
            on_server_stopped: Some(cb_on_server_stopped),
            is_shutdown_requested: Some(cb_is_shutdown_requested),
        };
        let old_ctx = self.host_ctx.replace(ctx_box);
        #[cfg(windows)]
        unsafe {
            pd_desktop_server_set_host(handle, &cbs);
        }
        #[cfg(not(windows))]
        unsafe {
            (self.api.server_set_host)(handle, &cbs);
        }
        drop(old_ctx);
    }

    pub fn shutdown(mut self) -> Option<PathBuf> {
        self.shutdown_inner()
    }

    fn shutdown_inner(&mut self) -> Option<PathBuf> {
        let handle = self.handle.take()?;
        #[cfg(windows)]
        let resp = {
            let ptr = unsafe { pd_desktop_server_shutdown(handle) };
            unsafe { take_owned_json(ptr) }.ok()
        };
        #[cfg(not(windows))]
        let resp = {
            let ptr = unsafe { (self.api.server_shutdown)(handle) };
            unsafe { unix::take_owned_json(self.api, ptr) }.ok()
        };
        if let Some(ref v) = resp {
            if v.get("shutdown_incomplete").and_then(|b| b.as_bool()) == Some(true) {
                eprintln!("warning: Bulochka-h5 shutdown reported incomplete background/WAL cleanup: {v}");
            }
        }
        let active_db = resp.and_then(|v| {
            v.get("active_db")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        });
        // Drop callback context ONLY AFTER `pd_desktop_server_shutdown` stopped Tokio and cleared callbacks.
        self.host_ctx.take();
        active_db
    }
}

impl Drop for BridgeServer {
    fn drop(&mut self) {
        let _ = self.shutdown_inner();
    }
}
