//! C ABI desktop server host bridge exported by `pokerdesk.dll` for `Bulochka-h5.exe`.
//!
//! Keeps `pd-server`, `axum`, `tokio`, `rusqlite`, and all poker engine crates compiled strictly
//! once inside `pokerdesk.dll` (`opt-level = 3`), eliminating binary duplication in the MSI
//! while preserving exact startup (< 200 ms async open for large `.pddb`), token auth, detached
//! window callbacks, and bounded 1500 ms WAL-truncating shutdown behavior.

use crate::{cstr_to_opt_str, err_json, ffi_guard_i32, ffi_guard_json, ok_value};
use axum::response::Html;
use axum::routing::get;
use pd_server::{build_router, AppState, DesktopWindowHost, OpenHandWindowRequest, ServerConfig};
use std::ffi::{c_char, c_void, CString};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

pub const PD_DESKTOP_ABI_VERSION: u32 = 1;

/// Preferred stable localhost ports for WebView2 origin stability so `window.localStorage`
/// persists cleanly across restarts.
const DESKTOP_PREFERRED_PORTS: [u16; 8] = [47895, 47896, 47897, 47898, 47899, 47900, 47901, 47902];

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PdDesktopHostCallbacks {
    pub ctx: *mut c_void,
    pub open_hand_window: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            req_json_utf8: *const c_char,
            out_window_id: *mut u64,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> i32,
    >,
    pub set_window_always_on_top: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            window_id: u64,
            on_top: u8,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> i32,
    >,
    pub resize_window: Option<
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
    pub get_main_zoom: Option<unsafe extern "C" fn(ctx: *mut c_void) -> f64>,
    pub set_main_zoom: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            zoom: f64,
            out_norm_zoom: *mut f64,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> i32,
    >,
    pub request_graceful_exit: Option<
        unsafe extern "C" fn(ctx: *mut c_void, err_buf: *mut c_char, err_cap: usize) -> i32,
    >,
    pub on_server_stopped:
        Option<unsafe extern "C" fn(ctx: *mut c_void, reason_utf8: *const c_char)>,
    pub is_shutdown_requested: Option<unsafe extern "C" fn(ctx: *mut c_void) -> u8>,
}

#[derive(Default)]
struct CallbackHostState {
    callbacks: Option<PdDesktopHostCallbacks>,
    early_stop_reason: Option<String>,
}

struct CallbackHostSlot {
    state: RwLock<CallbackHostState>,
}

// SAFETY: Host callbacks and `ctx` are thread-safe (`TaoWindowHost` uses `EventLoopProxy` + atomics)
// and `pd_desktop_server_shutdown` clears `callbacks` under the write lock before returning.
unsafe impl Send for CallbackHostSlot {}
unsafe impl Sync for CallbackHostSlot {}

impl CallbackHostSlot {
    fn new() -> Self {
        Self {
            state: RwLock::new(CallbackHostState::default()),
        }
    }

    fn install(&self, cb: PdDesktopHostCallbacks) -> Option<String> {
        let mut g = self.state.write().unwrap_or_else(|e| e.into_inner());
        g.callbacks = Some(cb);
        g.early_stop_reason.take()
    }

    fn clear_callbacks(&self) {
        let mut g = self.state.write().unwrap_or_else(|e| e.into_inner());
        g.callbacks = None;
    }

    fn is_shutdown_requested(&self) -> bool {
        let g = self.state.read().unwrap_or_else(|e| e.into_inner());
        let Some(ref cb) = g.callbacks else {
            return false;
        };
        let Some(f) = cb.is_shutdown_requested else {
            return false;
        };
        unsafe { f(cb.ctx) != 0 }
    }

    fn notify_server_stopped(&self, reason: &str) {
        let g = self.state.read().unwrap_or_else(|e| e.into_inner());
        let Some(ref cb) = g.callbacks else {
            return;
        };
        let Some(f) = cb.on_server_stopped else {
            return;
        };
        let clean = reason.replace('\0', " ");
        if let Ok(c) = CString::new(clean) {
            unsafe { f(cb.ctx, c.as_ptr()) };
        }
    }

    fn record_or_notify_stop(&self, reason: String) {
        let should_notify = {
            let mut g = self.state.write().unwrap_or_else(|e| e.into_inner());
            if g.callbacks.is_some() {
                true
            } else {
                g.early_stop_reason.get_or_insert(reason.clone());
                false
            }
        };
        if should_notify {
            self.notify_server_stopped(&reason);
        }
    }
}

struct BridgeWindowHost {
    slot: Arc<CallbackHostSlot>,
}

fn decode_c_err(buf: &[c_char], fallback: &str) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    if bytes.is_empty() {
        fallback.to_string()
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

fn sanitize_c_string(s: String) -> Result<CString, String> {
    let clean = if s.contains('\0') {
        s.replace('\0', " ")
    } else {
        s
    };
    CString::new(clean).map_err(|e| format!("CString encode error: {e}"))
}

impl DesktopWindowHost for BridgeWindowHost {
    fn open_hand_window(&self, req: OpenHandWindowRequest) -> Result<u64, String> {
        let json =
            serde_json::to_string(&req).map_err(|e| format!("serialize OpenHandWindowRequest: {e}"))?;
        let c_req = sanitize_c_string(json)?;
        let g = self.slot.state.read().unwrap_or_else(|e| e.into_inner());
        let cb = g
            .callbacks
            .as_ref()
            .ok_or_else(|| "desktop host closed".to_string())?;
        let f = cb
            .open_hand_window
            .ok_or_else(|| "open_hand_window callback missing".to_string())?;
        let mut out_id: u64 = 0;
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            f(
                cb.ctx,
                c_req.as_ptr(),
                &mut out_id,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc == 0 {
            Ok(out_id)
        } else {
            Err(decode_c_err(&err_buf, "open_hand_window failed"))
        }
    }

    fn set_window_always_on_top(&self, window_id: u64, on_top: bool) -> Result<(), String> {
        let g = self.slot.state.read().unwrap_or_else(|e| e.into_inner());
        let cb = g
            .callbacks
            .as_ref()
            .ok_or_else(|| "desktop host closed".to_string())?;
        let f = cb
            .set_window_always_on_top
            .ok_or_else(|| "set_window_always_on_top callback missing".to_string())?;
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            f(
                cb.ctx,
                window_id,
                u8::from(on_top),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(decode_c_err(&err_buf, "set_window_always_on_top failed"))
        }
    }

    fn resize_window(
        &self,
        window_id: u64,
        width: u32,
        height: u32,
        mode: Option<String>,
        auto_fit: bool,
    ) -> Result<(), String> {
        let c_mode = match mode {
            Some(m) => Some(sanitize_c_string(m)?),
            None => None,
        };
        let g = self.slot.state.read().unwrap_or_else(|e| e.into_inner());
        let cb = g
            .callbacks
            .as_ref()
            .ok_or_else(|| "desktop host closed".to_string())?;
        let f = cb
            .resize_window
            .ok_or_else(|| "resize_window callback missing".to_string())?;
        let mut err_buf = [0 as c_char; 512];
        let mode_ptr = c_mode.as_ref().map_or(ptr::null(), |s| s.as_ptr());
        let rc = unsafe {
            f(
                cb.ctx,
                window_id,
                width,
                height,
                mode_ptr,
                u8::from(auto_fit),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(decode_c_err(&err_buf, "resize_window failed"))
        }
    }

    fn get_main_zoom(&self) -> f64 {
        let g = self.slot.state.read().unwrap_or_else(|e| e.into_inner());
        let Some(ref cb) = g.callbacks else {
            return 1.0;
        };
        let Some(f) = cb.get_main_zoom else {
            return 1.0;
        };
        let z = unsafe { f(cb.ctx) };
        if z.is_finite() && z > 0.0 {
            z
        } else {
            1.0
        }
    }

    fn set_main_zoom(&self, zoom: f64) -> Result<f64, String> {
        let g = self.slot.state.read().unwrap_or_else(|e| e.into_inner());
        let cb = g
            .callbacks
            .as_ref()
            .ok_or_else(|| "desktop host closed".to_string())?;
        let Some(f) = cb.set_main_zoom else {
            return Ok(zoom);
        };
        let mut out_norm = zoom;
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            f(
                cb.ctx,
                zoom,
                &mut out_norm,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc == 0 {
            Ok(out_norm)
        } else {
            Err(decode_c_err(&err_buf, "set_main_zoom failed"))
        }
    }

    fn request_graceful_exit(&self) -> Result<(), String> {
        let g = self.slot.state.read().unwrap_or_else(|e| e.into_inner());
        let cb = g
            .callbacks
            .as_ref()
            .ok_or_else(|| "desktop host closed".to_string())?;
        let Some(f) = cb.request_graceful_exit else {
            return Ok(());
        };
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe { f(cb.ctx, err_buf.as_mut_ptr(), err_buf.len()) };
        if rc == 0 {
            Ok(())
        } else {
            Err(decode_c_err(&err_buf, "request_graceful_exit failed"))
        }
    }
}

pub struct PdDesktopServerHandle {
    runtime: tokio::runtime::Runtime,
    state: Arc<AppState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server_task: Option<tokio::task::JoinHandle<()>>,
    host_slot: Arc<CallbackHostSlot>,
    explicit_shutdown: Arc<AtomicBool>,
}

struct StartServerConfigDto {
    host: String,
    port: u16,
    initial_db: Option<PathBuf>,
    ui_dist_dir: Option<PathBuf>,
    default_h2n_config: PathBuf,
    dll_path: Option<PathBuf>,
    ui_dist_found: bool,
    config_sqlite_path: Option<PathBuf>,
}

impl StartServerConfigDto {
    fn from_json(s: &str) -> Result<Self, String> {
        let v: serde_json::Value =
            serde_json::from_str(s).map_err(|e| format!("invalid desktop server config JSON: {e}"))?;
        let opt_path = |key: &str| -> Option<PathBuf> {
            v.get(key)
                .and_then(|x| x.as_str())
                .filter(|x| !x.is_empty())
                .map(PathBuf::from)
        };
        let host = v
            .get("host")
            .and_then(|x| x.as_str())
            .filter(|x| !x.is_empty())
            .unwrap_or("127.0.0.1")
            .to_string();
        let port = v
            .get("port")
            .and_then(|x| x.as_u64())
            .and_then(|p| u16::try_from(p).ok())
            .ok_or_else(|| "invalid or missing 'port' in desktop server config".to_string())?;
        let default_h2n_config = v
            .get("default_h2n_config")
            .and_then(|x| x.as_str())
            .map(PathBuf::from)
            .unwrap_or_default();
        Ok(Self {
            host,
            port,
            initial_db: opt_path("initial_db"),
            ui_dist_dir: opt_path("ui_dist_dir"),
            default_h2n_config,
            dll_path: opt_path("dll_path"),
            ui_dist_found: v
                .get("ui_dist_found")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            config_sqlite_path: opt_path("config_sqlite_path"),
        })
    }
}

fn peek_manifest_segment_count(db_path: &Path) -> Option<usize> {
    let text = std::fs::read_to_string(db_path.join("manifest.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("active_segments")
        .and_then(|s| s.as_array())
        .map(|a| a.len())
}

fn has_env_config_override() -> bool {
    ["HAND2NOTE5_CONFIG_DIR", "POKERDESK_CONFIG_DIR"]
        .into_iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.to_string_lossy().trim().is_empty()))
}

fn resolve_desktop_config_sqlite_path(data_dir_opt: Option<&str>) -> PathBuf {
    if has_env_config_override() {
        return ServerConfig::default().resolve_config_path();
    }
    match data_dir_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => Path::new(dir).join("config.sqlite"),
        None => ServerConfig::default().resolve_config_path(),
    }
}

fn remaining_capped(deadline: Instant, max_ms: u64) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_millis(max_ms))
}

fn checkpoint_sqlite_file_bounded(
    sqlite_path: &Path,
    deadline: Instant,
    workers_idle: bool,
) -> (bool, serde_json::Value) {
    let path_str = sqlite_path.to_string_lossy().into_owned();
    if !workers_idle {
        return (
            false,
            serde_json::json!({
                "path": path_str,
                "ok": false,
                "busy": 1,
                "log": -1,
                "checkpointed": -1,
                "error": "skipped checkpoint: background worker did not stop before deadline",
            }),
        );
    }
    if !sqlite_path.is_file() {
        return (
            true,
            serde_json::json!({
                "path": path_str,
                "ok": true,
                "busy": 0,
                "log": 0,
                "checkpointed": 0,
                "skipped": true,
            }),
        );
    }

    loop {
        let now = Instant::now();
        if now >= deadline {
            return (
                false,
                serde_json::json!({
                    "path": path_str,
                    "ok": false,
                    "busy": 1,
                    "log": -1,
                    "checkpointed": -1,
                    "error": "shutdown deadline expired before WAL checkpoint",
                }),
            );
        }
        let rem = deadline.saturating_duration_since(now);
        match rusqlite::Connection::open(sqlite_path) {
            Ok(conn) => {
                let _ = conn.busy_timeout(rem.min(Duration::from_millis(120)));
                match conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
                    Ok((r.get::<_, i32>(0)?, r.get::<_, i32>(1)?, r.get::<_, i32>(2)?))
                }) {
                    Ok((busy, log, ckpt)) if busy == 0 => {
                        return (
                            true,
                            serde_json::json!({
                                "path": path_str,
                                "ok": true,
                                "busy": 0,
                                "log": log,
                                "checkpointed": ckpt,
                            }),
                        );
                    }
                    Ok((busy, log, ckpt)) => {
                        if Instant::now() >= deadline {
                            return (
                                false,
                                serde_json::json!({
                                    "path": path_str,
                                    "ok": false,
                                    "busy": busy,
                                    "log": log,
                                    "checkpointed": ckpt,
                                    "error": "WAL checkpoint reported busy=1",
                                }),
                            );
                        }
                    }
                    Err(e) => {
                        if Instant::now() >= deadline {
                            return (
                                false,
                                serde_json::json!({
                                    "path": path_str,
                                    "ok": false,
                                    "busy": 1,
                                    "log": -1,
                                    "checkpointed": -1,
                                    "error": e.to_string(),
                                }),
                            );
                        }
                    }
                }
            }
            Err(e) => {
                if Instant::now() >= deadline {
                    return (
                        false,
                        serde_json::json!({
                            "path": path_str,
                            "ok": false,
                            "busy": 1,
                            "log": -1,
                            "checkpointed": -1,
                            "error": e.to_string(),
                        }),
                    );
                }
            }
        }
        let sleep_rem = deadline.saturating_duration_since(Instant::now());
        if sleep_rem.is_zero() {
            continue;
        }
        std::thread::sleep(sleep_rem.min(Duration::from_millis(25)));
    }
}

async fn missing_ui_fallback_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<title>Bulochka-h5</title>
<style>
  html, body {
    margin: 0; height: 100%; background: #111315; color: #efebe4;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    display: flex; align-items: center; justify-content: center;
  }
  .card {
    max-width: 520px; padding: 28px 32px; border-radius: 12px;
    background: #1a1d20; border: 1px solid #2b3036;
  }
  h1 { margin: 0 0 12px; color: #e8b873; font-size: 20px; }
  p { margin: 8px 0; line-height: 1.5; color: #c7c1b8; font-size: 14px; }
  code { background: #111315; padding: 2px 6px; border-radius: 4px; color: #e8b873; }
</style>
</head>
<body>
  <div class="card">
    <h1>Bulochka-h5 UI bundle not found</h1>
    <p>The local Bulochka-h5 backend server is running, but built frontend assets (<code>ui/dist/index.html</code>) were not found next to <code>Bulochka-h5.exe</code>.</p>
    <p>Run <code>npm run build</code> inside <code>ui/</code> or pass <code>--ui-dir &lt;path&gt;</code>.</p>
  </div>
</body>
</html>"#,
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_desktop_abi_version() -> u32 {
    PD_DESKTOP_ABI_VERSION
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_desktop_app_version() -> *const c_char {
    concat!(env!("H2N5_APP_VERSION"), "\0").as_ptr() as *const c_char
}

fn path_is_default_main_db(candidate: &Path, data_dir: Option<&Path>) -> bool {
    let Some(dir) = data_dir else {
        return false;
    };
    let default_main = dir.join("databases").join("main.pddb");
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('/', "\\");
        let stripped = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else {
            s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
        };
        stripped.trim_end_matches('\\').to_string()
    };
    #[cfg(windows)]
    {
        norm(candidate).eq_ignore_ascii_case(&norm(&default_main))
    }
    #[cfg(not(windows))]
    {
        norm(candidate) == norm(&default_main)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_desktop_read_last_db_json(data_dir_utf8: *const c_char) -> *mut c_char {
    ffi_guard_json("pd_desktop_read_last_db_json", || {
        let dir_opt = match cstr_to_opt_str(data_dir_utf8, "data_dir") {
            Ok(v) => v,
            Err(e) => return err_json(e),
        };
        let cfg_path = resolve_desktop_config_sqlite_path(dir_opt);
        if !cfg_path.is_file() {
            return ok_value(serde_json::json!({ "ok": true, "path": null }));
        }
        let data_dir_for_default = cfg_path
            .parent()
            .map(Path::to_path_buf)
            .or_else(|| dir_opt.map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from));
        let resolved: Option<String> = (|| {
            let conn = rusqlite::Connection::open_with_flags(
                &cfg_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .ok()?;
            let _ = conn.busy_timeout(Duration::from_millis(2000));
            let val: Option<String> = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = 'last_db_path'",
                    [],
                    |r| r.get(0),
                )
                .ok();
            if let Some(found) = val.and_then(|s| {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return None;
                }
                let p = Path::new(trimmed);
                p.join("manifest.json")
                    .is_file()
                    .then(|| trimmed.to_string())
            }) {
                return Some(found);
            }

            // Fallback when `last_db_path` points to a missing/deleted `.pddb`: recover the
            // most recent existing DB from `recent_dbs`, strictly preferring non-empty DBs
            // (custom non-empty -> default non-empty -> custom empty -> default empty).
            let recent_raw: Option<String> = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = 'recent_dbs'",
                    [],
                    |r| r.get(0),
                )
                .ok();
            let recent: Vec<String> = recent_raw
                .as_deref()
                .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                .unwrap_or_default();
            let existing: Vec<String> = recent
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && Path::new(s).join("manifest.json").is_file())
                .collect();
            let mut non_default_non_empty: Option<String> = None;
            let mut default_non_empty: Option<String> = None;
            let mut non_default_empty: Option<String> = None;
            let mut default_empty: Option<String> = None;
            for s in existing {
                let p = Path::new(s.as_str());
                let is_default = path_is_default_main_db(p, data_dir_for_default.as_deref());
                let is_non_empty = peek_manifest_segment_count(p).unwrap_or(0) > 0;
                match (is_default, is_non_empty) {
                    (false, true) if non_default_non_empty.is_none() => {
                        non_default_non_empty = Some(s);
                    }
                    (true, true) if default_non_empty.is_none() => {
                        default_non_empty = Some(s);
                    }
                    (false, false) if non_default_empty.is_none() => {
                        non_default_empty = Some(s);
                    }
                    (true, false) if default_empty.is_none() => {
                        default_empty = Some(s);
                    }
                    _ => {}
                }
            }
            non_default_non_empty
                .or(default_non_empty)
                .or(non_default_empty)
                .or(default_empty)
        })();
        ok_value(serde_json::json!({ "ok": true, "path": resolved }))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_desktop_server_start(
    config_json_utf8: *const c_char,
    out_handle: *mut *mut PdDesktopServerHandle,
) -> *mut c_char {
    ffi_guard_json("pd_desktop_server_start", || {
        if out_handle.is_null() {
            return err_json("pd_desktop_server_start: null out_handle");
        }
        unsafe { *out_handle = ptr::null_mut() };

        let cfg_str = match cstr_to_opt_str(config_json_utf8, "config_json") {
            Ok(Some(s)) if !s.trim().is_empty() => s,
            Ok(_) => return err_json("pd_desktop_server_start: missing config_json"),
            Err(e) => return err_json(e),
        };
        let cfg = match StartServerConfigDto::from_json(cfg_str) {
            Ok(c) => c,
            Err(e) => return err_json(e),
        };

        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_stack_size(8 * 1024 * 1024)
            .thread_name("pd-desktop-srv")
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => return err_json(format!("failed to build Tokio runtime: {e}")),
        };

        let mut startup_cfg = ServerConfig {
            host: cfg.host.clone(),
            port: cfg.port,
            initial_db: cfg.initial_db,
            ui_dist_dir: cfg.ui_dist_dir,
            default_h2n_config: cfg.default_h2n_config,
            dll_path: cfg.dll_path,
        };

        // Open large multi-segment DBs (> 16 segments) asynchronously in the background so the
        // HTTP server, native window, and WebView2 appear in < 200 ms with live open progress.
        let bg_open_db: Option<PathBuf> = startup_cfg.initial_db.as_ref().and_then(|db_path| {
            let segs = peek_manifest_segment_count(db_path).unwrap_or(0);
            if segs > 16 {
                Some(db_path.clone())
            } else {
                None
            }
        });
        if bg_open_db.is_some() {
            startup_cfg.initial_db = None;
        }

        let state_res = match cfg.config_sqlite_path {
            Some(ref path) => AppState::new_with_config_path(startup_cfg, path.clone()),
            None => AppState::new(startup_cfg),
        };
        let state = match state_res {
            Ok(s) => s,
            Err(e) => return err_json(format!("failed to initialize PokerDesk AppState: {e:#}")),
        };

        let api_token = pd_server::generate_api_token();
        state.set_api_token(Some(api_token.clone()));

        let mut router = build_router(state.clone());
        if !cfg.ui_dist_found {
            router = router.fallback(get(missing_ui_fallback_page));
        }

        let host = cfg.host;
        let req_port = cfg.port;
        let bind_res: Result<(TcpListener, SocketAddr), String> = runtime.block_on(async {
            let listener = if req_port == 0 {
                let mut bound: Option<TcpListener> = None;
                for p in DESKTOP_PREFERRED_PORTS {
                    if let Ok(l) = TcpListener::bind(format!("{host}:{p}")).await {
                        bound = Some(l);
                        break;
                    }
                }
                match bound {
                    Some(l) => l,
                    None => TcpListener::bind(format!("{host}:0"))
                        .await
                        .map_err(|e| format!("failed to bind local HTTP server on {host}:0: {e}"))?,
                }
            } else {
                let bind_target = format!("{host}:{req_port}");
                TcpListener::bind(&bind_target)
                    .await
                    .map_err(|e| format!("failed to bind local HTTP server on {bind_target}: {e}"))?
            };
            let addr = listener
                .local_addr()
                .map_err(|e| format!("failed to query bound local address: {e}"))?;
            Ok((listener, addr))
        });
        let (listener, bound_addr) = match bind_res {
            Ok(pair) => pair,
            Err(e) => return err_json(e),
        };
        state.set_bound_port(bound_addr.port());

        let host_slot = Arc::new(CallbackHostSlot::new());
        let slot_for_task = Arc::clone(&host_slot);
        let explicit_shutdown = Arc::new(AtomicBool::new(false));
        let explicit_for_task = Arc::clone(&explicit_shutdown);

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let auto_state = state.clone();
        let server_task = runtime.spawn(async move {
            pd_server::handlers_auto_import::spawn_auto_import_worker(auto_state);
            let inner = tokio::spawn(async move {
                axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                    })
                    .await
            });
            let join_res = inner.await;
            if !explicit_for_task.load(Ordering::Acquire) && !slot_for_task.is_shutdown_requested()
            {
                let reason = match join_res {
                    Ok(Ok(())) => "embedded HTTP server exited unexpectedly".to_string(),
                    Ok(Err(err)) => format!("embedded HTTP server error: {err}"),
                    Err(join_err) => format!("embedded HTTP server task failed: {join_err}"),
                };
                slot_for_task.record_or_notify_stop(reason);
            }
        });

        if let Some(db_path) = bg_open_db {
            state.start_background_open_db(db_path);
        }

        let handle = Box::new(PdDesktopServerHandle {
            runtime,
            state,
            shutdown_tx: Some(shutdown_tx),
            server_task: Some(server_task),
            host_slot,
            explicit_shutdown,
        });
        unsafe { *out_handle = Box::into_raw(handle) };

        ok_value(serde_json::json!({
            "ok": true,
            "host": bound_addr.ip().to_string(),
            "port": bound_addr.port(),
            "url": format!("http://{bound_addr}"),
            "api_token": api_token,
        }))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_desktop_server_set_host(
    handle: *mut PdDesktopServerHandle,
    callbacks: *const PdDesktopHostCallbacks,
) -> i32 {
    ffi_guard_i32("pd_desktop_server_set_host", || {
        if handle.is_null() || callbacks.is_null() {
            crate::set_last_error("pd_desktop_server_set_host: null handle or callbacks");
            return -1;
        }
        let srv = unsafe { &*handle };
        let cb = unsafe { *callbacks };
        let pending_stop = srv.host_slot.install(cb);
        srv.state.set_window_host(Arc::new(BridgeWindowHost {
            slot: Arc::clone(&srv.host_slot),
        }));
        if let Some(reason) = pending_stop {
            if !srv.explicit_shutdown.load(Ordering::Acquire) && !srv.host_slot.is_shutdown_requested()
            {
                srv.host_slot.notify_server_stopped(&reason);
            }
        }
        0
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pd_desktop_server_shutdown(handle: *mut PdDesktopServerHandle) -> *mut c_char {
    ffi_guard_json("pd_desktop_server_shutdown", || {
        if handle.is_null() {
            return ok_value(serde_json::json!({
                "ok": true,
                "active_db": null,
                "workers_idle": true,
                "shutdown_incomplete": false,
            }));
        }
        let mut srv = unsafe { Box::from_raw(handle) };
        let deadline = Instant::now() + Duration::from_millis(1500);

        srv.explicit_shutdown.store(true, Ordering::Release);
        srv.state.signal_shutdown();

        // Capture active DB ONLY when actually open (never clobber `last_db_path` if background open did not finish).
        let active_db = srv
            .state
            .active_db()
            .ok()
            .map(|(p, _)| p.to_string_lossy().into_owned());

        let config_sqlite_path = srv.state.config_path.clone();
        let opened_db_paths: Vec<PathBuf> = srv
            .state
            .list_registered_dbs()
            .map(|(_, list)| list.into_iter().map(|(p, _)| p).collect())
            .unwrap_or_default();

        if let Some(tx) = srv.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = srv.server_task.take() {
            let drain_budget = remaining_capped(deadline, 350);
            if !drain_budget.is_zero() {
                let _ = srv
                    .runtime
                    .block_on(async { tokio::time::timeout(drain_budget, task).await });
            }
        }

        let rt_budget = remaining_capped(deadline, 250);
        srv.runtime.shutdown_timeout(rt_budget);

        // Wait for all background workers (DB open, inactive metadata refresh, auto-import, active DB writers)
        // under shared deadline BEFORE releasing C callbacks, clearing DB handles, or checkpointing SQLite WAL.
        let mut workers_idle = srv.state.cancel_and_join_background_workers_by(deadline);

        srv.host_slot.clear_callbacks();
        if let Ok(mut wh) = srv.state.window_host.write() {
            *wh = None;
        }

        if workers_idle {
            loop {
                let state_alone = Arc::strong_count(&srv.state) == 1;
                let dbs_alone = srv
                    .state
                    .db_mgr
                    .read()
                    .map(|mgr| mgr.databases.values().all(|arc| Arc::strong_count(arc) == 1))
                    .unwrap_or(false);
                if state_alone && dbs_alone {
                    break;
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    workers_idle = false;
                    break;
                }
                std::thread::sleep(rem.min(Duration::from_millis(10)));
            }
        }

        if let Ok(mut mgr) = srv.state.db_mgr.write() {
            mgr.active_path = None;
            mgr.databases.clear();
        }
        drop(srv.state);

        let mut all_checkpoints_ok = workers_idle;
        let mut meta_checkpoints = Vec::with_capacity(opened_db_paths.len());
        for db_dir in opened_db_paths {
            let (ok, entry) =
                checkpoint_sqlite_file_bounded(&db_dir.join("meta.sqlite"), deadline, workers_idle);
            if !ok {
                all_checkpoints_ok = false;
            }
            meta_checkpoints.push(entry);
        }
        let (cfg_ok, cfg_entry) =
            checkpoint_sqlite_file_bounded(&config_sqlite_path, deadline, workers_idle);
        if !cfg_ok {
            all_checkpoints_ok = false;
        }

        let shutdown_incomplete = !workers_idle || !all_checkpoints_ok;
        ok_value(serde_json::json!({
            "ok": true,
            "active_db": active_db,
            "workers_idle": workers_idle,
            "shutdown_incomplete": shutdown_incomplete,
            "checkpoints": {
                "meta": meta_checkpoints,
                "config": cfg_entry,
            },
        }))
    })
}

/// Forwards a `.pddb` open request to an already-running primary desktop instance over loopback
/// HTTP using the session token in `runtime.json`. Returns `1` on HTTP 200, `0` otherwise.
/// Keeps `WS2_32.dll` TCP client code inside `pokerdesk.dll` rather than the thin launcher EXE.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pd_desktop_forward_db_open(
    runtime_json_path_utf8: *const c_char,
    db_path_utf8: *const c_char,
) -> i32 {
    ffi_guard_i32("pd_desktop_forward_db_open", || {
        let Ok(Some(rt_str)) = cstr_to_opt_str(runtime_json_path_utf8, "runtime_json_path_utf8")
        else {
            return 0;
        };
        let Ok(Some(db_str)) = cstr_to_opt_str(db_path_utf8, "db_path_utf8") else {
            return 0;
        };
        let Ok(raw) = std::fs::read(rt_str.trim()) else {
            return 0;
        };
        let Ok(info) = serde_json::from_slice::<serde_json::Value>(&raw) else {
            return 0;
        };
        let Some(host) = info.get("host").and_then(|v| v.as_str()) else {
            return 0;
        };
        let Some(port) = info.get("port").and_then(|v| v.as_u64()).and_then(|p| u16::try_from(p).ok()) else {
            return 0;
        };
        let addr_str = format!("{host}:{port}");
        let Ok(addr) = addr_str.parse::<SocketAddr>() else {
            return 0;
        };
        let db_path = Path::new(db_str.trim());
        let resolved = std::fs::canonicalize(db_path).unwrap_or_else(|_| db_path.to_path_buf());
        let disp = resolved.display().to_string();
        let clean = if let Some(rest) = disp.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else {
            disp.strip_prefix(r"\\?\").unwrap_or(&disp).to_string()
        };
        let body = serde_json::json!({
            "path": clean,
            "create_if_missing": true,
            "activate": true
        })
        .to_string();
        let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(1500)) else {
            return 0;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(2000)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));
        let token_hdr = info
            .get("token")
            .and_then(|v| v.as_str())
            .filter(|t| !t.is_empty())
            .map(|t| format!("X-H2N5-Token: {t}\r\n"))
            .unwrap_or_default();
        let req = format!(
            "POST /api/databases HTTP/1.1\r\nHost: {addr}\r\n{token_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        if std::io::Write::write_all(&mut stream, req.as_bytes()).is_err() {
            return 0;
        }
        let mut buf = [0u8; 256];
        let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
        let head = String::from_utf8_lossy(&buf[..n]);
        if head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200") {
            1
        } else {
            0
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pd_free_string;
    use std::ffi::CStr;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::atomic::AtomicU64;
    use std::sync::Mutex;

    static ENV_CFG_TEST_LOCK: Mutex<()> = Mutex::new(());

    unsafe fn take_json(ptr: *mut c_char) -> serde_json::Value {
        assert!(!ptr.is_null());
        let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
        pd_free_string(ptr);
        serde_json::from_str(&s).unwrap()
    }

    struct TestCallbackState {
        last_zoom_bits: AtomicU64,
        exit_called: AtomicBool,
    }

    unsafe extern "C" fn test_get_zoom(ctx: *mut c_void) -> f64 {
        let st = unsafe { &*(ctx as *const TestCallbackState) };
        f64::from_bits(st.last_zoom_bits.load(Ordering::Acquire))
    }

    unsafe extern "C" fn test_set_zoom(
        ctx: *mut c_void,
        zoom: f64,
        out_norm: *mut f64,
        _err_buf: *mut c_char,
        _err_cap: usize,
    ) -> i32 {
        let st = unsafe { &*(ctx as *const TestCallbackState) };
        let norm = (zoom.clamp(0.5, 2.0) * 100.0).round() / 100.0;
        st.last_zoom_bits.store(norm.to_bits(), Ordering::Release);
        unsafe { *out_norm = norm };
        0
    }

    unsafe extern "C" fn test_request_exit(
        ctx: *mut c_void,
        _err_buf: *mut c_char,
        _err_cap: usize,
    ) -> i32 {
        let st = unsafe { &*(ctx as *const TestCallbackState) };
        st.exit_called.store(true, Ordering::Release);
        0
    }

    #[test]
    fn desktop_host_start_auth_callbacks_and_bounded_wal_shutdown() {
        assert_eq!(pd_desktop_abi_version(), PD_DESKTOP_ABI_VERSION);
        let ver_ptr = pd_desktop_app_version();
        assert!(!ver_ptr.is_null());
        let app_ver = unsafe { CStr::from_ptr(ver_ptr) }.to_str().unwrap();
        assert_eq!(app_ver, env!("H2N5_APP_VERSION"));

        let tmp = std::env::temp_dir().join(format!("pd_ffi_desktop_host_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let db_path = tmp.join("bridge_unit.pddb");
        let ui_dir = tmp.join("ui_dist");
        std::fs::create_dir_all(&ui_dir).unwrap();
        std::fs::write(ui_dir.join("index.html"), "<!doctype html><title>Bulochka</title>").unwrap();

        let cfg_sqlite = tmp.join("config.sqlite");
        let cfg_json = serde_json::json!({
            "host": "127.0.0.1",
            "port": 0,
            "initial_db": db_path,
            "ui_dist_dir": ui_dir,
            "default_h2n_config": tmp.join("no_h2n"),
            "dll_path": null,
            "ui_dist_found": true,
            "config_sqlite_path": cfg_sqlite,
        })
        .to_string();
        let c_cfg = CString::new(cfg_json).unwrap();
        let mut handle: *mut PdDesktopServerHandle = ptr::null_mut();

        let start_res = unsafe { take_json(pd_desktop_server_start(c_cfg.as_ptr(), &mut handle)) };
        assert_eq!(start_res["ok"], true, "start failed: {start_res}");
        assert!(!handle.is_null());

        let port = start_res["port"].as_u64().unwrap() as u16;
        let tok = start_res["api_token"].as_str().unwrap().to_string();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

        let cb_state = Box::new(TestCallbackState {
            last_zoom_bits: AtomicU64::new(1.25_f64.to_bits()),
            exit_called: AtomicBool::new(false),
        });
        let cbs = PdDesktopHostCallbacks {
            ctx: (&*cb_state as *const TestCallbackState) as *mut c_void,
            open_hand_window: None,
            set_window_always_on_top: None,
            resize_window: None,
            get_main_zoom: Some(test_get_zoom),
            set_main_zoom: Some(test_set_zoom),
            request_graceful_exit: Some(test_request_exit),
            on_server_stopped: None,
            is_shutdown_requested: None,
        };
        assert_eq!(pd_desktop_server_set_host(handle, &cbs), 0);

        let srv_ref = unsafe { &*handle };
        let wh = srv_ref.state.window_host.read().unwrap().clone().unwrap();
        assert!((wh.get_main_zoom() - 1.25).abs() < 1e-6);
        assert!((wh.set_main_zoom(1.148).unwrap() - 1.15).abs() < 1e-6);
        wh.request_graceful_exit().unwrap();
        assert!(cb_state.exit_called.load(Ordering::Acquire));
        drop(wh);

        let mut s_unauth = TcpStream::connect(addr).unwrap();
        s_unauth
            .write_all(
                format!("GET /api/health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .unwrap();
        let mut resp_unauth = String::new();
        s_unauth.read_to_string(&mut resp_unauth).unwrap();
        assert!(resp_unauth.starts_with("HTTP/1.1 401"), "{resp_unauth}");

        let mut s_ok = TcpStream::connect(addr).unwrap();
        s_ok.write_all(
            format!(
                "GET /api/health HTTP/1.1\r\nHost: {addr}\r\nX-H2N5-Token: {tok}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .unwrap();
        let mut resp_ok = String::new();
        s_ok.read_to_string(&mut resp_ok).unwrap();
        assert!(resp_ok.starts_with("HTTP/1.1 200"), "{resp_ok}");
        assert!(resp_ok.contains("\"status\":\"ok\""), "{resp_ok}");

        // Bounded shutdown verifies WAL checkpoints (meta + config) cleanly
        let shut_res = unsafe { take_json(pd_desktop_server_shutdown(handle)) };
        assert_eq!(shut_res["ok"], true, "{shut_res}");
        assert_eq!(shut_res["workers_idle"], true, "{shut_res}");
        assert_eq!(shut_res["shutdown_incomplete"], false, "{shut_res}");
        assert_eq!(shut_res["checkpoints"]["config"]["ok"], true, "{shut_res}");
        assert_eq!(shut_res["checkpoints"]["config"]["busy"], 0, "{shut_res}");
        assert!(
            shut_res["active_db"].as_str().is_some(),
            "expected active_db in shutdown JSON: {shut_res}"
        );
        let wal_len = std::fs::metadata(db_path.join("meta.sqlite-wal"))
            .map(|m| m.len())
            .unwrap_or(0);
        assert_eq!(wal_len, 0);

        {
            let _env_guard = ENV_CFG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let c_data = CString::new(tmp.to_string_lossy().as_ref()).unwrap();
            let last_res = unsafe { take_json(pd_desktop_read_last_db_json(c_data.as_ptr())) };
            assert_eq!(last_res["ok"], true);
            let got = last_res["path"].as_str().map(PathBuf::from);
            assert_eq!(
                got.as_deref().and_then(|p| p.canonicalize().ok()),
                db_path.canonicalize().ok(),
                "expected persisted db_path from config.sqlite: {last_res}"
            );

            let c_missing =
                CString::new(tmp.join("missing_subdir").to_string_lossy().as_ref()).unwrap();
            let missing_res =
                unsafe { take_json(pd_desktop_read_last_db_json(c_missing.as_ptr())) };
            assert_eq!(missing_res["ok"], true);
            assert!(missing_res["path"].is_null());
        }

        unsafe {
            let p = pd_desktop_read_last_db_json(ptr::null());
            let _ = take_json(p);
            pd_free_string(ptr::null_mut());
            let s = pd_desktop_server_shutdown(ptr::null_mut());
            let j = take_json(s);
            assert_eq!(j["ok"], true);
            assert_eq!(j["shutdown_incomplete"], false);
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn desktop_read_last_db_honors_config_dir_env_override() {
        let _env_guard = ENV_CFG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp =
            std::env::temp_dir().join(format!("pd_ffi_env_cfg_override_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let default_dir = tmp.join("default_data");
        let override_dir = tmp.join("override_cfg");
        let override_db = tmp.join("override.pddb");
        std::fs::create_dir_all(&default_dir).unwrap();
        std::fs::create_dir_all(&override_dir).unwrap();
        std::fs::create_dir_all(&override_db).unwrap();
        std::fs::write(override_db.join("manifest.json"), "{}").unwrap();

        let mut store =
            pd_storage::GlobalConfigStore::open_or_create(&override_dir.join("config.sqlite"))
                .unwrap();
        store
            .set_setting(
                pd_storage::SETTING_LAST_DB_PATH,
                &override_db.to_string_lossy(),
            )
            .unwrap();
        drop(store);

        struct EnvRestore {
            prev_h2n: Option<std::ffi::OsString>,
            prev_pd: Option<std::ffi::OsString>,
        }
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                unsafe {
                    match &self.prev_h2n {
                        Some(v) => std::env::set_var("HAND2NOTE5_CONFIG_DIR", v),
                        None => std::env::remove_var("HAND2NOTE5_CONFIG_DIR"),
                    }
                    match &self.prev_pd {
                        Some(v) => std::env::set_var("POKERDESK_CONFIG_DIR", v),
                        None => std::env::remove_var("POKERDESK_CONFIG_DIR"),
                    }
                }
            }
        }
        let _restore = EnvRestore {
            prev_h2n: std::env::var_os("HAND2NOTE5_CONFIG_DIR"),
            prev_pd: std::env::var_os("POKERDESK_CONFIG_DIR"),
        };
        unsafe {
            std::env::remove_var("HAND2NOTE5_CONFIG_DIR");
            std::env::set_var("POKERDESK_CONFIG_DIR", &override_dir);
        }

        let c_def = CString::new(default_dir.to_string_lossy().as_ref()).unwrap();
        let res = unsafe { take_json(pd_desktop_read_last_db_json(c_def.as_ptr())) };
        assert_eq!(res["ok"], true);
        let got = res["path"].as_str().map(PathBuf::from);
        assert_eq!(
            got.as_deref().and_then(|p| p.canonicalize().ok()),
            override_db.canonicalize().ok(),
            "expected override config last_db_path, got: {res}"
        );

        drop(_restore);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn desktop_shutdown_skips_wal_checkpoint_when_active_db_writer_blocks_past_deadline() {
        let tmp =
            std::env::temp_dir().join(format!("pd_ffi_writer_block_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let db_path = tmp.join("writer_block.pddb");
        let ui_dir = tmp.join("ui_dist");
        std::fs::create_dir_all(&ui_dir).unwrap();
        std::fs::write(ui_dir.join("index.html"), "<!doctype html><title>Bulochka</title>")
            .unwrap();

        let cfg_sqlite = tmp.join("config.sqlite");
        let cfg_json = serde_json::json!({
            "host": "127.0.0.1",
            "port": 0,
            "initial_db": db_path,
            "ui_dist_dir": ui_dir,
            "default_h2n_config": tmp.join("no_h2n"),
            "dll_path": null,
            "ui_dist_found": true,
            "config_sqlite_path": cfg_sqlite,
        })
        .to_string();
        let c_cfg = CString::new(cfg_json).unwrap();
        let mut handle: *mut PdDesktopServerHandle = ptr::null_mut();

        let start_res = unsafe { take_json(pd_desktop_server_start(c_cfg.as_ptr(), &mut handle)) };
        assert_eq!(start_res["ok"], true, "start failed: {start_res}");
        assert!(!handle.is_null());

        let writer_guard = unsafe { &*handle }
            .state
            .try_acquire_import_lock(&db_path)
            .unwrap();

        let shut_res = unsafe { take_json(pd_desktop_server_shutdown(handle)) };
        assert_eq!(shut_res["ok"], true, "{shut_res}");
        assert_eq!(shut_res["workers_idle"], false, "{shut_res}");
        assert_eq!(shut_res["shutdown_incomplete"], true, "{shut_res}");
        assert_eq!(shut_res["checkpoints"]["config"]["ok"], false, "{shut_res}");
        assert_eq!(shut_res["checkpoints"]["config"]["busy"], 1, "{shut_res}");
        assert!(
            shut_res["checkpoints"]["config"]["error"]
                .as_str()
                .unwrap_or("")
                .contains("skipped checkpoint"),
            "{shut_res}"
        );
        assert_eq!(shut_res["checkpoints"]["meta"][0]["ok"], false, "{shut_res}");
        assert_eq!(shut_res["checkpoints"]["meta"][0]["busy"], 1, "{shut_res}");
        assert!(
            shut_res["checkpoints"]["meta"][0]["error"]
                .as_str()
                .unwrap_or("")
                .contains("skipped checkpoint"),
            "{shut_res}"
        );

        drop(writer_guard);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn desktop_read_last_db_recovers_recent_live_db_when_last_db_missing() {
        let _env_guard = ENV_CFG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!(
            "pd_ffi_recent_fallback_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let data_dir = tmp.join("data");
        let empty_main = data_dir.join("databases").join("main.pddb");
        let empty_custom = tmp.join("empty_custom.pddb");
        let deleted_tmp = tmp.join("deleted_smoke.pddb");
        let live_real = tmp.join("2026.pddb");

        std::fs::create_dir_all(&empty_main).unwrap();
        std::fs::create_dir_all(&empty_custom).unwrap();
        std::fs::create_dir_all(&live_real).unwrap();
        std::fs::write(
            empty_main.join("manifest.json"),
            r#"{"active_segments":[]}"#,
        )
        .unwrap();
        std::fs::write(
            empty_custom.join("manifest.json"),
            r#"{"active_segments":[]}"#,
        )
        .unwrap();
        std::fs::write(
            live_real.join("manifest.json"),
            r#"{"active_segments":[1,2]}"#,
        )
        .unwrap();

        let mut store =
            pd_storage::GlobalConfigStore::open_or_create(&data_dir.join("config.sqlite")).unwrap();
        store
            .set_setting(
                pd_storage::SETTING_LAST_DB_PATH,
                &deleted_tmp.to_string_lossy(),
            )
            .unwrap();
        store
            .set_setting(
                pd_storage::SETTING_RECENT_DBS,
                &serde_json::json!([
                    deleted_tmp.to_string_lossy(),
                    empty_main.to_string_lossy(),
                    empty_custom.to_string_lossy(),
                    live_real.to_string_lossy(),
                ])
                .to_string(),
            )
            .unwrap();
        drop(store);

        struct ClearEnv {
            prev_h2n: Option<std::ffi::OsString>,
            prev_pd: Option<std::ffi::OsString>,
        }
        impl Drop for ClearEnv {
            fn drop(&mut self) {
                unsafe {
                    match &self.prev_h2n {
                        Some(v) => std::env::set_var("HAND2NOTE5_CONFIG_DIR", v),
                        None => std::env::remove_var("HAND2NOTE5_CONFIG_DIR"),
                    }
                    match &self.prev_pd {
                        Some(v) => std::env::set_var("POKERDESK_CONFIG_DIR", v),
                        None => std::env::remove_var("POKERDESK_CONFIG_DIR"),
                    }
                }
            }
        }
        let _restore = ClearEnv {
            prev_h2n: std::env::var_os("HAND2NOTE5_CONFIG_DIR"),
            prev_pd: std::env::var_os("POKERDESK_CONFIG_DIR"),
        };
        unsafe {
            std::env::remove_var("HAND2NOTE5_CONFIG_DIR");
            std::env::remove_var("POKERDESK_CONFIG_DIR");
        }

        let c_dir = CString::new(data_dir.to_string_lossy().as_ref()).unwrap();
        let res = unsafe { take_json(pd_desktop_read_last_db_json(c_dir.as_ptr())) };
        assert_eq!(res["ok"], true, "{res}");
        let got = res["path"].as_str().map(PathBuf::from);
        assert_eq!(
            got.as_deref().and_then(|p| p.canonicalize().ok()),
            live_real.canonicalize().ok(),
            "must skip missing last_db_path and empty default main.pddb in favor of live 2026.pddb: {res}"
        );

        drop(_restore);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn desktop_forward_db_open_returns_zero_on_missing_runtime_and_one_on_live_server() {
        let tmp = std::env::temp_dir().join(format!("pd_ffi_fwd_db_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let missing_rt = CString::new(tmp.join("missing.json").to_string_lossy().as_ref()).unwrap();
        let db_a = tmp.join("a.pddb");
        let db_b = tmp.join("b.pddb");
        let c_db_b = CString::new(db_b.to_string_lossy().as_ref()).unwrap();
        assert_eq!(unsafe { pd_desktop_forward_db_open(missing_rt.as_ptr(), c_db_b.as_ptr()) }, 0);

        let ui_dir = tmp.join("ui_dist");
        std::fs::create_dir_all(&ui_dir).unwrap();
        std::fs::write(ui_dir.join("index.html"), "<!doctype html><title>Bulochka</title>").unwrap();
        let cfg_json = serde_json::json!({
            "host": "127.0.0.1",
            "port": 0,
            "initial_db": db_a,
            "ui_dist_dir": ui_dir,
            "default_h2n_config": tmp.join("no_h2n"),
            "dll_path": null,
            "ui_dist_found": true,
            "config_sqlite_path": tmp.join("config.sqlite"),
        })
        .to_string();
        let c_cfg = CString::new(cfg_json).unwrap();
        let mut handle: *mut PdDesktopServerHandle = ptr::null_mut();
        let start_res = unsafe { take_json(pd_desktop_server_start(c_cfg.as_ptr(), &mut handle)) };
        assert_eq!(start_res["ok"], true, "{start_res}");

        let rt_path = tmp.join("runtime.json");
        std::fs::write(
            &rt_path,
            serde_json::json!({
                "host": start_res["host"],
                "port": start_res["port"],
                "token": start_res["api_token"],
            })
            .to_string(),
        )
        .unwrap();
        let c_rt = CString::new(rt_path.to_string_lossy().as_ref()).unwrap();
        assert_eq!(unsafe { pd_desktop_forward_db_open(c_rt.as_ptr(), c_db_b.as_ptr()) }, 1);

        let _ = unsafe { take_json(pd_desktop_server_shutdown(handle)) };
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
