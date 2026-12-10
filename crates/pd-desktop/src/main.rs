//! PokerDesk — Native Standalone Windows Desktop Application (`PokerDesk.exe`).
//!
//! Embeds the system Windows 11 WebView2 engine (`tao` + `wry`) with zero Electron and zero
//! browser chrome, runs `pd-server` in-process on an ephemeral localhost port (`127.0.0.1:0`),
//! applies native dark Windows 11 titlebar styling (`DWMWA_USE_IMMERSIVE_DARK_MODE`),
//! and cleanly shuts down the Tokio runtime & checkpoints SQLite WAL on window close.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod icon;
mod win32;

use anyhow::{Context, Result};
use axum::response::Html;
use axum::routing::get;
use clap::Parser;
use config::{
    load_settings, normalize_zoom_factor, remove_runtime_info, resolve_default_runtime_info_path,
    resolve_desktop_env, save_last_db_path, save_popout_sizes, save_window_zooms,
    write_runtime_info, DesktopCli, ResolvedDesktopEnv, RuntimeInfo, SavedWindowSize,
};
use pd_server::{build_router, AppState, DesktopWindowHost, OpenHandWindowRequest};
use std::cell::RefCell;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::window::{Theme, Window, WindowBuilder, WindowId};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use wry::{NewWindowResponse, PageLoadEvent, WebContext, WebView, WebViewBuilder};

#[cfg(windows)]
use tao::platform::windows::{EventLoopBuilderExtWindows, WindowExtWindows};
#[cfg(windows)]
use webview2_com::ZoomFactorChangedEventHandler;
#[cfg(windows)]
use wry::{WebViewBuilderExtWindows, WebViewExtWindows};

const DEFAULT_WINDOW_WIDTH: f64 = 1480.0;
const DEFAULT_WINDOW_HEIGHT: f64 = 920.0;
const MIN_WINDOW_WIDTH: f64 = 960.0;
const MIN_WINDOW_HEIGHT: f64 = 640.0;

/// Warm graphite `#111315` matching PokerDesk / bulochka.gg surface background.
const GRAPHITE_BG_RGBA: (u8, u8, u8, u8) = (0x11, 0x13, 0x15, 0xff);

/// Owns the in-process Tokio runtime, Axum server task, and `AppState` so closing the native
/// window deterministically drains HTTP traffic, saves last-opened DB, drops all open `.pddb`
/// handles, and checkpoints SQLite WAL to disk before process exit.
struct EmbeddedServer {
    runtime: tokio::runtime::Runtime,
    state: Arc<AppState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server_task: Option<tokio::task::JoinHandle<()>>,
    event_proxy: Arc<Mutex<Option<EventLoopProxy<DesktopCommand>>>>,
    bound_addr: SocketAddr,
    api_token: String,
    settings_path: PathBuf,
    runtime_info_path: PathBuf,
}

/// Preferred stable localhost ports for WebView2 origin stability so `window.localStorage`
/// (selected alias, popup, page, display toggles) persists cleanly across app restarts.
const DESKTOP_PREFERRED_PORTS: [u16; 8] = [47895, 47896, 47897, 47898, 47899, 47900, 47901, 47902];

/// Returns `true` when `uri` is an external `http://` or `https://` website (e.g. `https://bulochka.gg/...`)
/// that should open in the user's default system browser rather than inside WebView2.
fn is_external_http_url(uri: &str) -> bool {
    let trimmed = uri.trim();
    let lower = trimmed.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("https://") {
        r
    } else if let Some(r) = lower.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let host_port = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .unwrap_or("")
            .trim_start_matches('[')
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    !host.is_empty() && host != "127.0.0.1" && host != "localhost" && host != "::1"
}

/// Peeks `active_segments.len()` from `<db_path>/manifest.json` without opening the database.
fn peek_manifest_segment_count(db_path: &Path) -> Option<usize> {
    #[derive(serde::Deserialize)]
    struct ManifestSegmentsOnly {
        #[serde(default)]
        active_segments: Vec<u32>,
    }
    let text = std::fs::read_to_string(db_path.join("manifest.json")).ok()?;
    let parsed: ManifestSegmentsOnly = serde_json::from_str(&text).ok()?;
    Some(parsed.active_segments.len())
}

impl EmbeddedServer {
    fn start(env: &ResolvedDesktopEnv) -> Result<Self> {
        Self::start_with_config_path(env, None)
    }

    fn start_with_config_path(
        env: &ResolvedDesktopEnv,
        config_path: Option<PathBuf>,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_stack_size(8 * 1024 * 1024)
            .thread_name("pd-desktop-srv")
            .enable_all()
            .build()
            .context("failed to build Tokio runtime")?;

        // Open large multi-segment DBs (> 16 segments) asynchronously in the background so the
        // HTTP server, native window, and WebView2 appear in < 200 ms with live open progress.
        // Small DBs (<= 16 segments) and new DBs still open synchronously so startup & tests are ready immediately.
        let mut startup_cfg = env.server_config.clone();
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

        let state = match config_path {
            Some(path) => AppState::new_with_config_path(startup_cfg, path),
            None => AppState::new(startup_cfg),
        }
        .context("failed to initialize PokerDesk AppState")?;
        let api_token = pd_server::generate_api_token();
        state.set_api_token(Some(api_token.clone()));

        let mut router = build_router(state.clone());
        if !env.ui_dist_found {
            router = router.fallback(get(missing_ui_fallback_page));
        }

        let host = env.server_config.host.clone();
        let req_port = env.server_config.port;
        let (listener, bound_addr) = runtime.block_on(async {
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
                        .with_context(|| format!("failed to bind local HTTP server on {host}:0"))?,
                }
            } else {
                let bind_target = format!("{host}:{req_port}");
                TcpListener::bind(&bind_target)
                    .await
                    .with_context(|| format!("failed to bind local HTTP server on {bind_target}"))?
            };
            let addr = listener
                .local_addr()
                .context("failed to query bound local address")?;
            Ok::<_, anyhow::Error>((listener, addr))
        })?;
        state.set_bound_port(bound_addr.port());

        let event_proxy = Arc::new(Mutex::new(None::<EventLoopProxy<DesktopCommand>>));
        let proxy_slot = Arc::clone(&event_proxy);
        let rt_info_bg = env.runtime_info_path.clone();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let auto_state = state.clone();
        let server_task = runtime.spawn(async move {
            pd_server::handlers_auto_import::spawn_auto_import_worker(auto_state);
            let serve_res = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
            if !win32::is_shutdown_requested() {
                remove_runtime_info(&rt_info_bg);
                let reason = match serve_res {
                    Ok(()) => "embedded HTTP server exited unexpectedly".to_string(),
                    Err(err) => format!("embedded HTTP server error: {err}"),
                };
                if let Ok(slot) = proxy_slot.lock() {
                    if let Some(ref proxy) = *slot {
                        let _ = proxy.send_event(DesktopCommand::ServerStopped { reason });
                    }
                }
            }
        });

        write_runtime_info(&env.runtime_info_path, bound_addr, &env.server_config, &api_token);

        if let Some(db_path) = bg_open_db {
            state.start_background_open_db(db_path);
        }

        Ok(Self {
            runtime,
            state,
            shutdown_tx: Some(shutdown_tx),
            server_task: Some(server_task),
            event_proxy,
            bound_addr,
            api_token,
            settings_path: env.settings_path.clone(),
            runtime_info_path: env.runtime_info_path.clone(),
        })
    }

    fn set_event_proxy(&self, proxy: EventLoopProxy<DesktopCommand>) {
        if let Ok(mut slot) = self.event_proxy.lock() {
            *slot = Some(proxy);
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.bound_addr)
    }

    /// Gracefully shuts down Axum + Tokio, persists `last_db_path`, closes all open `.pddb`
    /// handles, and explicitly checkpoints SQLite WAL (`PRAGMA wal_checkpoint(TRUNCATE)`) under
    /// a strict deadline so Restart Manager `WM_ENDSESSION` never stalls.
    fn shutdown(mut self) {
        let deadline = Instant::now() + Duration::from_millis(1500);

        // 0. Cooperatively cancel auto-import, studies, import/compact jobs, and background DB open.
        self.state.signal_shutdown();
        self.state
            .cancel_and_join_background_open_db(Duration::from_millis(400));

        // 1. Persist the currently active database path ONLY if a DB is actually active
        // (closing while a large DB is still opening in background must NOT overwrite `last_db_path`).
        if let Ok((active_path, _)) = self.state.active_db() {
            save_last_db_path(&self.settings_path, &active_path);
        }

        // 2. Collect all opened database paths and shared config path before tearing down AppState
        let config_sqlite_path = self.state.config_path.clone();
        let opened_db_paths: Vec<PathBuf> = self
            .state
            .list_registered_dbs()
            .map(|(_, list)| list.into_iter().map(|(p, _)| p).collect())
            .unwrap_or_default();

        // 3. Signal Axum graceful shutdown and wait briefly for in-flight HTTP requests to drain
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.server_task.take() {
            let _ = self
                .runtime
                .block_on(async { tokio::time::timeout(Duration::from_millis(400), task).await });
        }

        // 4. Shut down Tokio worker pool cleanly
        self.runtime.shutdown_timeout(Duration::from_millis(300));

        // 5. Release every `Database` handle held by `AppState` so SQLite connections close
        if let Ok(mut mgr) = self.state.db_mgr.write() {
            mgr.active_path = None;
            mgr.databases.clear();
        }
        drop(self.state);

        // 6. Explicitly checkpoint & truncate SQLite WAL under shared budget
        for db_dir in opened_db_paths {
            checkpoint_sqlite_file_bounded(&db_dir.join("meta.sqlite"), deadline);
        }
        checkpoint_sqlite_file_bounded(&config_sqlite_path, deadline);

        // 7. Remove ephemeral runtime info file
        remove_runtime_info(&self.runtime_info_path);
    }
}

fn checkpoint_sqlite_file_bounded(sqlite_path: &Path, deadline: Instant) {
    if Instant::now() >= deadline || !sqlite_path.is_file() {
        return;
    }
    if let Ok(conn) = rusqlite::Connection::open(sqlite_path) {
        let _ = conn.busy_timeout(Duration::from_millis(200));
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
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

fn window_hwnd_raw(win: &Window) -> isize {
    #[cfg(windows)]
    {
        win.hwnd()
    }
    #[cfg(not(windows))]
    {
        let _ = win;
        0
    }
}

fn work_area_for_window_or_monitor(
    hwnd_raw: isize,
    monitor: Option<&tao::monitor::MonitorHandle>,
) -> Option<(i32, i32, i32, i32, f64)> {
    let scale = monitor.map(|m| m.scale_factor().max(0.5)).unwrap_or(1.0);
    if let Some(wa) = win32::monitor_work_area_for_hwnd(hwnd_raw) {
        let accept = match monitor {
            Some(m) if hwnd_raw == 0 => {
                let mp = m.position();
                let ms = m.size();
                wa.left >= mp.x
                    && wa.top >= mp.y
                    && wa.left + wa.width <= mp.x + ms.width as i32
                    && wa.top + wa.height <= mp.y + ms.height as i32
            }
            _ => true,
        };
        if accept {
            return Some((wa.left, wa.top, wa.width, wa.height, scale));
        }
    }
    let mon = monitor?;
    let pos = mon.position();
    let sz = mon.size();
    Some((pos.x, pos.y, sz.width as i32, sz.height as i32, scale))
}

fn compute_centered_geometry(
    monitor: Option<tao::monitor::MonitorHandle>,
) -> (LogicalSize<f64>, LogicalSize<f64>, Option<PhysicalPosition<i32>>) {
    let Some((wa_left, wa_top, wa_phys_w, wa_phys_h, scale)) =
        work_area_for_window_or_monitor(0, monitor.as_ref())
    else {
        return (
            LogicalSize::new(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT),
            LogicalSize::new(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT),
            None,
        );
    };

    let wa_log_w = f64::from(wa_phys_w) / scale;
    let wa_log_h = f64::from(wa_phys_h) / scale;

    let min_w = MIN_WINDOW_WIDTH.min((wa_log_w - 24.0).max(640.0));
    let min_h = MIN_WINDOW_HEIGHT.min((wa_log_h - 40.0).max(480.0));

    // Respect default 1480x920 while ensuring window fits comfortably inside usable work area
    let max_w = (wa_log_w - 24.0).max(min_w);
    let max_h = (wa_log_h - 40.0).max(min_h);
    let w = DEFAULT_WINDOW_WIDTH.min(max_w);
    let h = DEFAULT_WINDOW_HEIGHT.min(max_h);

    let phys_w = (w * scale).round() as i32;
    let phys_h = (h * scale).round() as i32;
    let x = wa_left + ((wa_phys_w - phys_w) / 2).max(0);
    let y = wa_top + ((wa_phys_h - phys_h) / 2).max(0);

    (
        LogicalSize::new(w, h),
        LogicalSize::new(min_w, min_h),
        Some(PhysicalPosition::new(x, y)),
    )
}

#[derive(Debug)]
enum DesktopCommand {
    OpenHandWindow {
        window_id: u64,
        req: OpenHandWindowRequest,
    },
    SetAlwaysOnTop {
        window_id: u64,
        on_top: bool,
    },
    Resize {
        window_id: u64,
        width: u32,
        height: u32,
        mode: Option<String>,
        auto_fit: bool,
    },
    SetMainZoom {
        zoom: f64,
    },
    ZoomChanged {
        window_id: Option<u64>,
        zoom: f64,
    },
    ReapplyInitialZoom {
        window_id: Option<u64>,
    },
    ServerStopped {
        reason: String,
    },
    RequestGracefulExit,
}

#[derive(Default, Debug, Clone)]
struct PendingWindowCommands {
    always_on_top: Option<bool>,
    resize: Option<(u32, u32, Option<String>, bool)>,
}

struct TaoWindowHost {
    proxy: EventLoopProxy<DesktopCommand>,
    next_id: AtomicU64,
    live_main_zoom_bits: Arc<AtomicU64>,
}

impl DesktopWindowHost for TaoWindowHost {
    fn open_hand_window(&self, req: OpenHandWindowRequest) -> Result<u64, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.proxy
            .send_event(DesktopCommand::OpenHandWindow { window_id: id, req })
            .map_err(|_| "desktop event loop closed".to_string())?;
        Ok(id)
    }

    fn set_window_always_on_top(&self, window_id: u64, on_top: bool) -> Result<(), String> {
        self.proxy
            .send_event(DesktopCommand::SetAlwaysOnTop { window_id, on_top })
            .map_err(|_| "desktop event loop closed".to_string())
    }

    fn resize_window(
        &self,
        window_id: u64,
        width: u32,
        height: u32,
        mode: Option<String>,
        auto_fit: bool,
    ) -> Result<(), String> {
        self.proxy
            .send_event(DesktopCommand::Resize {
                window_id,
                width,
                height,
                mode,
                auto_fit,
            })
            .map_err(|_| "desktop event loop closed".to_string())
    }

    fn get_main_zoom(&self) -> f64 {
        f64::from_bits(self.live_main_zoom_bits.load(Ordering::Relaxed))
    }

    fn set_main_zoom(&self, zoom: f64) -> Result<f64, String> {
        let norm = normalize_zoom_factor(zoom).unwrap_or(1.0);
        self.live_main_zoom_bits
            .store(norm.to_bits(), Ordering::Relaxed);
        self.proxy
            .send_event(DesktopCommand::SetMainZoom { zoom: norm })
            .map_err(|_| "desktop event loop closed".to_string())?;
        Ok(norm)
    }

    fn request_graceful_exit(&self) -> Result<(), String> {
        self.proxy
            .send_event(DesktopCommand::RequestGracefulExit)
            .map_err(|_| "desktop event loop closed".to_string())
    }
}

struct DetachedWindowEntry {
    app_id: u64,
    mode: String,
    ignore_resize_until: Instant,
    ignore_zoom_until: Instant,
    initial_zoom: f64,
    initial_zoom_pending: bool,
    // IMPORTANT: `webview` MUST be declared before `window` so Rust drops the WebView2 controller
    // strictly before destroying its parent HWND!
    webview: WebView,
    window: Window,
}

struct PendingDetachedOpen {
    app_id: u64,
    mode_key: String,
    child_url: String,
    initial_zoom: f64,
    window: Window,
}

fn begin_graceful_exit(
    settings_path: &Path,
    saved_popout_sizes: &HashMap<String, SavedWindowSize>,
    popout_sizes_dirty: &mut bool,
    window: &Window,
    detached_windows: &RefCell<HashMap<WindowId, DetachedWindowEntry>>,
    control_flow: &mut ControlFlow,
) {
    win32::mark_shutdown_requested();
    if *popout_sizes_dirty {
        save_popout_sizes(settings_path, saved_popout_sizes);
        *popout_sizes_dirty = false;
    }
    window.set_visible(false);
    for entry in detached_windows.borrow().values() {
        entry.window.set_visible(false);
    }
    // Do NOT drop WebView2 controllers inside event handlers (COM `Close()` pumps Win32
    // messages and would re-enter `tao` if `WM_ENDSESSION` arrives mid-teardown).
    *control_flow = ControlFlow::Exit;
}

#[cfg(windows)]
fn read_webview_zoom(webview: &WebView) -> Option<f64> {
    let mut factor = 1.0_f64;
    if unsafe { webview.controller().ZoomFactor(&mut factor) }.is_ok() {
        Some(factor)
    } else {
        None
    }
}

#[cfg(not(windows))]
fn read_webview_zoom(_webview: &WebView) -> Option<f64> {
    None
}

#[cfg(windows)]
fn attach_zoom_listener(
    webview: &WebView,
    proxy: EventLoopProxy<DesktopCommand>,
    window_id: Option<u64>,
) {
    let handler = ZoomFactorChangedEventHandler::create(Box::new(move |sender, _| {
        if let Some(ctrl) = sender {
            let mut factor = 1.0_f64;
            if unsafe { ctrl.ZoomFactor(&mut factor) }.is_ok() {
                let _ = proxy.send_event(DesktopCommand::ZoomChanged {
                    window_id,
                    zoom: factor,
                });
            }
        }
        Ok(())
    }));
    let mut token: i64 = 0;
    unsafe {
        let _ = webview.controller().add_ZoomFactorChanged(&handler, &mut token);
    }
}

#[cfg(not(windows))]
fn attach_zoom_listener(
    _webview: &WebView,
    _proxy: EventLoopProxy<DesktopCommand>,
    _window_id: Option<u64>,
) {
}

fn notify_webview_app_zoom(webview: &WebView, zoom: f64) {
    let script = format!(
        "window.dispatchEvent(new CustomEvent('h2n5:app-zoom-changed',{{detail:{{zoom:{zoom:.2}}}}}));"
    );
    let _ = webview.evaluate_script(&script);
}

struct DeferredQueues {
    opening: Vec<PendingDetachedOpen>,
    closing: Vec<DetachedWindowEntry>,
}

fn build_webview_token_init_script(bound_addr: SocketAddr, token: &str) -> String {
    let port = bound_addr.port();
    let tok_json = serde_json::to_string(token).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(function(){{
  var o = window.location && window.location.origin;
  if (o !== 'http://127.0.0.1:{port}' && o !== 'http://localhost:{port}' && o !== 'http://[::1]:{port}') return;
  try {{
    Object.defineProperty(window, '__H2N5_API_TOKEN__', {{
      value: {tok_json},
      writable: false,
      configurable: false,
      enumerable: false
    }});
  }} catch (_e) {{
    window.__H2N5_API_TOKEN__ = {tok_json};
  }}
}})();"#,
    )
}

fn build_detached_webview(
    ctx: &mut WebContext,
    pending: PendingDetachedOpen,
    devtools_enabled: bool,
    token_init_script: &str,
    proxy: &EventLoopProxy<DesktopCommand>,
) -> Option<DetachedWindowEntry> {
    let PendingDetachedOpen {
        app_id,
        mode_key,
        child_url,
        initial_zoom,
        window: child_win,
    } = pending;
    let load_proxy = proxy.clone();
    let loaded_once = Arc::new(AtomicBool::new(false));
    let mut wvb = WebViewBuilder::new_with_web_context(ctx)
        .with_url(&child_url)
        .with_initialization_script(token_init_script)
        .with_background_color(GRAPHITE_BG_RGBA)
        .with_hotkeys_zoom(true)
        .with_focused(true)
        .with_devtools(devtools_enabled)
        .with_on_page_load_handler(move |ev, _| {
            if matches!(ev, PageLoadEvent::Finished) && !loaded_once.swap(true, Ordering::Relaxed) {
                let _ = load_proxy.send_event(DesktopCommand::ReapplyInitialZoom {
                    window_id: Some(app_id),
                });
            }
        })
        .with_navigation_handler(|uri| {
            if is_external_http_url(&uri) {
                win32::open_external_url(&uri);
                return false;
            }
            true
        })
        .with_new_window_req_handler(|uri, _features| {
            if is_external_http_url(&uri) {
                win32::open_external_url(&uri);
            }
            NewWindowResponse::Deny
        });
    #[cfg(windows)]
    {
        wvb = wvb.with_theme(wry::Theme::Dark);
    }
    let child_wv = wvb.build(&child_win).ok()?;
    if (initial_zoom - 1.0).abs() >= 0.005 {
        let _ = child_wv.zoom(initial_zoom);
    }
    attach_zoom_listener(&child_wv, proxy.clone(), Some(app_id));
    #[cfg(windows)]
    win32::attach_smooth_resize_subclass(child_win.hwnd());
    if win32::is_shutdown_requested() {
        return None;
    }
    child_win.set_visible(true);
    child_win.set_focus();
    Some(DetachedWindowEntry {
        app_id,
        mode: mode_key,
        ignore_resize_until: Instant::now() + Duration::from_millis(400),
        ignore_zoom_until: Instant::now() + Duration::from_millis(600),
        initial_zoom,
        initial_zoom_pending: (initial_zoom - 1.0).abs() >= 0.005,
        webview: child_wv,
        window: child_win,
    })
}

fn mode_min_inner_size(mode: &str) -> (f64, f64) {
    match mode {
        "table" => (520.0, 460.0),
        "both" => (760.0, 480.0),
        "popup" => (680.0, 480.0),
        "bulochka_ask" => (480.0, 420.0),
        _ => (380.0, 400.0),
    }
}

fn compute_detached_position(
    hwnd_raw: isize,
    monitor: Option<&tao::monitor::MonitorHandle>,
    width: f64,
    height: f64,
    cascade_idx: u32,
) -> Option<PhysicalPosition<i32>> {
    let (wa_left, wa_top, wa_phys_w, wa_phys_h, scale) =
        work_area_for_window_or_monitor(hwnd_raw, monitor)?;
    let wa_log_w = f64::from(wa_phys_w) / scale;
    let wa_log_h = f64::from(wa_phys_h) / scale;

    let max_x = (wa_log_w - width - 24.0).max(0.0);
    let max_y = (wa_log_h - height - 48.0).max(0.0);

    // Lay out up to 3-4 compact hand cards OR 2 side-by-side popups cleanly inside rcWork,
    // computing physical pixels directly so mixed-DPI multi-monitor setups NEVER spawn on the wrong screen!
    let (off_x, off_y) = if width > 500.0 && width <= 1250.0 && wa_log_w >= width * 1.95 {
        let col = cascade_idx % 2;
        let row = (cascade_idx / 2) % 4;
        let raw_x = 24.0 + (col as f64) * (width + 18.0) + (row as f64) * 24.0;
        let raw_y = 28.0 + (row as f64) * 28.0;
        (raw_x.min(max_x), raw_y.min(max_y))
    } else {
        let slot = cascade_idx % 4;
        let step_x = if width <= 500.0 && wa_log_w >= width * 2.5 {
            width + 18.0
        } else {
            42.0
        };
        let raw_x = 24.0 + (slot as f64) * step_x;
        let raw_y = 28.0 + ((cascade_idx / 4) as f64 * 36.0) + ((slot % 2) as f64 * 14.0);
        (
            (raw_x % (max_x.max(1.0) + 1.0)).min(max_x),
            (raw_y % (max_y.max(1.0) + 1.0)).min(max_y),
        )
    };
    let phys_x = wa_left + (off_x * scale).round() as i32;
    let phys_y = wa_top + (off_y * scale).round() as i32;
    Some(PhysicalPosition::new(phys_x, phys_y))
}

fn clamp_window_onto_monitor(
    win: &Window,
    monitor: Option<tao::monitor::MonitorHandle>,
    logical_w: f64,
    logical_h: f64,
) {
    let hwnd_raw = window_hwnd_raw(win);
    let Some((wa_left, wa_top, wa_phys_w, wa_phys_h, scale)) =
        work_area_for_window_or_monitor(hwnd_raw, monitor.as_ref())
    else {
        return;
    };
    let Ok(cur_pos) = win.outer_position() else { return };
    let (extra_w, extra_h) = win32::outer_frame_overhead_for_hwnd(hwnd_raw)
        .unwrap_or_else(|| ((16.0 * scale).round() as i32, (44.0 * scale).round() as i32));
    let win_phys_w = (logical_w * scale).round() as i32 + extra_w;
    let win_phys_h = (logical_h * scale).round() as i32 + extra_h;
    let min_x = wa_left;
    let max_x = (wa_left + wa_phys_w - win_phys_w).max(min_x);
    let min_y = wa_top;
    let max_y = (wa_top + wa_phys_h - win_phys_h).max(min_y);
    let nx = cur_pos.x.clamp(min_x, max_x);
    let ny = cur_pos.y.clamp(min_y, max_y);
    if nx != cur_pos.x || ny != cur_pos.y {
        win.set_outer_position(PhysicalPosition::new(nx, ny));
    }
}

fn forward_db_open_to_primary_instance(db_path: &Path) -> bool {
    let rt_path = resolve_default_runtime_info_path();
    let Ok(raw) = std::fs::read(&rt_path) else {
        return false;
    };
    let Ok(info) = serde_json::from_slice::<RuntimeInfo>(&raw) else {
        return false;
    };
    let addr_str = format!("{}:{}", info.host, info.port);
    let Ok(addr) = addr_str.parse::<SocketAddr>() else {
        return false;
    };
    let resolved = std::fs::canonicalize(db_path).unwrap_or_else(|_| db_path.to_path_buf());
    let clean = config::strip_win_verbatim_prefix(&resolved);
    let body = serde_json::json!({
        "path": clean,
        "create_if_missing": true,
        "activate": true
    })
    .to_string();
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(1500))
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(2000)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));
    let token_hdr = info
        .token
        .as_deref()
        .map(|t| format!("X-H2N5-Token: {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "POST /api/databases HTTP/1.1\r\nHost: {addr}\r\n{token_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    if std::io::Write::write_all(&mut stream, req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 256];
    let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]);
    head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
}

struct ServerCleanup(Rc<RefCell<Option<EmbeddedServer>>>);

impl Drop for ServerCleanup {
    fn drop(&mut self) {
        if let Some(srv) = self.0.borrow_mut().take() {
            srv.shutdown();
        }
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

fn compute_ui_cache_fingerprint(app_version: &str, ui_dist_dir: Option<&Path>) -> String {
    if let Some(dir) = ui_dist_dir {
        let index_path = dir.join("index.html");
        if let Ok(bytes) = std::fs::read(&index_path) {
            return format!("{app_version}:{}:{:016x}", bytes.len(), fnv1a_64(&bytes));
        }
    }
    format!("{app_version}:missing")
}

/// Clears disposable WebView2 HTTP/bytecode caches whenever the installed app version or
/// `ui/dist/index.html` fingerprint changes, while strictly preserving `Local Storage`,
/// `IndexedDB`, cookies, and settings.
fn invalidate_webview_http_cache_if_ui_changed(
    webview_data_dir: &Path,
    ui_dist_dir: Option<&Path>,
    app_version: &str,
) -> bool {
    let marker_path = webview_data_dir.join("ui_cache_fingerprint.txt");
    let fp = compute_ui_cache_fingerprint(app_version, ui_dist_dir);
    if let Ok(existing) = std::fs::read_to_string(&marker_path) {
        if existing.trim() == fp {
            return false;
        }
    }

    let profile_default = webview_data_dir.join("EBWebView").join("Default");
    let mut all_removed = true;
    for cache_name in ["Cache", "Code Cache"] {
        let dir = profile_default.join(cache_name);
        if dir.exists() {
            if let Err(err) = std::fs::remove_dir_all(&dir) {
                if dir.exists() {
                    all_removed = false;
                    eprintln!(
                        "[pd-desktop] warning: could not clear WebView2 '{}' at '{}': {err}",
                        cache_name,
                        dir.display()
                    );
                }
            }
        }
    }

    if all_removed {
        let _ = std::fs::create_dir_all(webview_data_dir);
        let _ = std::fs::write(&marker_path, format!("{fp}\n"));
    }
    true
}

fn run() -> Result<()> {
    let cli = DesktopCli::parse();
    let _single_guard: Option<win32::SingleInstanceGuard> = if cli.port == 0 {
        match win32::acquire_single_instance_or_focus() {
            Some(g) => Some(g),
            None => {
                if let Some(db_path) = cli.db.as_ref().or(cli.positional_db.as_ref()) {
                    let _ = forward_db_open_to_primary_instance(db_path);
                }
                return Ok(());
            }
        }
    } else {
        None
    };
    #[cfg(windows)]
    {
        let _ = win32::register_application_restart();
    }
    let env = resolve_desktop_env(&cli);

    // Ensure embedded HTTP server is bound and ready before opening the native window
    let server = EmbeddedServer::start(&env)?;
    let url = server.url();
    let token_init_script = build_webview_token_init_script(server.bound_addr, &server.api_token);

    let mut event_loop_builder = EventLoopBuilder::<DesktopCommand>::with_user_event();
    #[cfg(windows)]
    {
        event_loop_builder.with_theme(Some(Theme::Dark));
    }
    let mut event_loop = event_loop_builder.build();

    let loaded_settings = load_settings(&env.settings_path);
    let mut saved_popout_sizes: HashMap<String, SavedWindowSize> = loaded_settings.popout_sizes;
    let mut saved_main_zoom: Option<f64> = loaded_settings
        .main_zoom
        .and_then(normalize_zoom_factor)
        .filter(|z| (*z - 1.0).abs() >= 0.005);
    let mut saved_popout_zooms: HashMap<String, f64> = loaded_settings
        .popout_zooms
        .into_iter()
        .filter_map(|(k, v)| normalize_zoom_factor(v).map(|z| (k, z)))
        .collect();
    let initial_main_zoom = saved_main_zoom.unwrap_or(1.0);
    let live_main_zoom_bits = Arc::new(AtomicU64::new(initial_main_zoom.to_bits()));
    let mut main_ignore_zoom_until = Instant::now() + Duration::from_millis(600);
    let mut main_initial_zoom_pending = (initial_main_zoom - 1.0).abs() >= 0.005;

    let proxy = event_loop.create_proxy();
    server.set_event_proxy(proxy.clone());
    server.state.set_window_host(Arc::new(TaoWindowHost {
        proxy: proxy.clone(),
        next_id: AtomicU64::new(1),
        live_main_zoom_bits: Arc::clone(&live_main_zoom_bits),
    }));
    let server_guard = Rc::new(RefCell::new(Some(server)));
    let _server_cleanup = ServerCleanup(Rc::clone(&server_guard));

    let (win_size, min_size, win_pos) = compute_centered_geometry(event_loop.primary_monitor());
    let titlebar_icon = icon::build_window_icon(32);
    let taskbar_icon = icon::build_window_icon(64);

    let mut window_builder = WindowBuilder::new()
        .with_title(format!("Bulochka-h5 · v{}", env!("H2N5_APP_VERSION")))
        .with_inner_size(win_size)
        .with_min_inner_size(min_size)
        .with_resizable(true)
        .with_theme(Some(Theme::Dark))
        .with_visible(false);

    if let Some(pos) = win_pos {
        window_builder = window_builder.with_position(pos);
    }
    if let Some(ic) = titlebar_icon {
        window_builder = window_builder.with_window_icon(Some(ic));
    }

    let window = window_builder
        .build(&event_loop)
        .context("failed to create native Bulochka-h5 window")?;
    let main_window_id = window.id();
    #[cfg(windows)]
    let main_hwnd: isize = window.hwnd();
    #[cfg(not(windows))]
    let main_hwnd: isize = 0;

    #[cfg(windows)]
    {
        if let Some(ic) = taskbar_icon {
            window.set_taskbar_icon(Some(ic));
        }
        win32::apply_dark_titlebar(window.hwnd());
    }
    #[cfg(not(windows))]
    let _ = taskbar_icon;

    // Purge disposable WebView2 HTTP/bytecode cache on app upgrade or UI bundle change while preserving Local Storage
    let _ = invalidate_webview_http_cache_if_ui_changed(
        &env.webview_data_dir,
        env.server_config.ui_dist_dir.as_deref(),
        env!("H2N5_APP_VERSION"),
    );

    // Keep WebView2 user data inside `%LOCALAPPDATA%\Hand2Note 5\WebView2` so the app folder stays clean
    let mut web_context = WebContext::new(Some(env.webview_data_dir.clone()));
    let main_load_proxy = proxy.clone();
    let main_loaded_once = Arc::new(AtomicBool::new(false));
    let mut webview_builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_url(&url)
        .with_initialization_script(&token_init_script)
        .with_background_color(GRAPHITE_BG_RGBA)
        .with_hotkeys_zoom(true)
        .with_focused(true)
        .with_devtools(env.devtools)
        .with_on_page_load_handler(move |ev, _| {
            if matches!(ev, PageLoadEvent::Finished)
                && !main_loaded_once.swap(true, Ordering::Relaxed)
            {
                let _ = main_load_proxy.send_event(DesktopCommand::ReapplyInitialZoom {
                    window_id: None,
                });
            }
        })
        .with_navigation_handler(|uri| {
            if is_external_http_url(&uri) {
                win32::open_external_url(&uri);
                return false;
            }
            true
        })
        .with_new_window_req_handler(|uri, _features| {
            if is_external_http_url(&uri) {
                win32::open_external_url(&uri);
            }
            NewWindowResponse::Deny
        });

    #[cfg(windows)]
    {
        webview_builder = webview_builder.with_theme(wry::Theme::Dark);
    }

    let webview = webview_builder.build(&window).context(
        "failed to initialize Windows WebView2 (ensure Microsoft Edge WebView2 Runtime is installed)",
    )?;
    if (initial_main_zoom - 1.0).abs() >= 0.005 {
        let _ = webview.zoom(initial_main_zoom);
    }
    attach_zoom_listener(&webview, proxy.clone(), None);
    #[cfg(windows)]
    win32::attach_smooth_resize_subclass(window.hwnd());

    // Reveal the window only after dark titlebar & graphite WebView2 surface are ready (zero flash)
    window.set_visible(true);
    window.set_focus();

    let base_url = url;
    let devtools_enabled = env.devtools;
    let settings_path = env.settings_path.clone();
    let mut popout_sizes_dirty = false;
    let detached_windows = Rc::new(RefCell::new(HashMap::<WindowId, DetachedWindowEntry>::new()));
    let app_id_to_wid = Rc::new(RefCell::new(HashMap::<u64, WindowId>::new()));
    let pending_window_cmds = Rc::new(RefCell::new(HashMap::<u64, PendingWindowCommands>::new()));
    let in_flight_open_id = Rc::new(std::cell::Cell::new(None::<u64>));
    let deferred_queues = Rc::new(RefCell::new(DeferredQueues {
        opening: Vec::new(),
        closing: Vec::new(),
    }));
    let mut cascade_idx: u32 = 0;

    let mut webview_slot = Some(webview);
    let web_context_rc = Rc::new(RefCell::new(Some(web_context)));
    let mut single_guard_slot = _single_guard;

    #[cfg(windows)]
    {
        let q_rc = Rc::clone(&deferred_queues);
        let wc_rc = Rc::clone(&web_context_rc);
        let dw_rc = Rc::clone(&detached_windows);
        let map_rc = Rc::clone(&app_id_to_wid);
        let pwc_rc = Rc::clone(&pending_window_cmds);
        let inflight_rc = Rc::clone(&in_flight_open_id);
        let replay_proxy = proxy.clone();
        let detached_init_script = token_init_script.clone();
        win32::set_deferred_ops_handler(Some(Rc::new(move || {
            let to_close = {
                let mut q = q_rc.borrow_mut();
                std::mem::take(&mut q.closing)
            };
            drop(to_close);
            loop {
                if win32::is_shutdown_requested() {
                    break;
                }
                let next_open = {
                    let mut q = q_rc.borrow_mut();
                    if q.opening.is_empty() {
                        None
                    } else {
                        Some(q.opening.remove(0))
                    }
                };
                let Some(pending) = next_open else {
                    break;
                };
                let pending_id = pending.app_id;
                let Some(mut ctx) = wc_rc.borrow_mut().take() else {
                    if !win32::is_shutdown_requested() {
                        q_rc.borrow_mut().opening.insert(0, pending);
                    }
                    break;
                };
                inflight_rc.set(Some(pending_id));
                let built = build_detached_webview(
                    &mut ctx,
                    pending,
                    devtools_enabled,
                    &detached_init_script,
                    &replay_proxy,
                );
                *wc_rc.borrow_mut() = Some(ctx);
                if let Some(entry) = built {
                    let app_id = entry.app_id;
                    let wid = entry.window.id();
                    map_rc.borrow_mut().insert(app_id, wid);
                    dw_rc.borrow_mut().insert(wid, entry);
                    inflight_rc.set(None);
                    if let Some(cmds) = pwc_rc.borrow_mut().remove(&app_id) {
                        if let Some(on_top) = cmds.always_on_top {
                            let _ = replay_proxy.send_event(DesktopCommand::SetAlwaysOnTop {
                                window_id: app_id,
                                on_top,
                            });
                        }
                        if let Some((width, height, mode, auto_fit)) = cmds.resize {
                            let _ = replay_proxy.send_event(DesktopCommand::Resize {
                                window_id: app_id,
                                width,
                                height,
                                mode,
                                auto_fit,
                            });
                        }
                    }
                } else {
                    inflight_rc.set(None);
                    pwc_rc.borrow_mut().remove(&pending_id);
                }
            }
        })));
    }

    let exit_code = event_loop.run_return(|event, target, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::UserEvent(DesktopCommand::OpenHandWindow { window_id, req }) => {
                if win32::is_shutdown_requested() {
                    return;
                }
                let monitor = window
                    .current_monitor()
                    .or_else(|| target.primary_monitor());
                let main_hwnd_raw = window_hwnd_raw(&window);
                let (max_mon_w, max_mon_h) =
                    work_area_for_window_or_monitor(main_hwnd_raw, monitor.as_ref())
                        .map(|(_, _, w, h, s)| {
                            let lw = f64::from(w) / s;
                            let lh = f64::from(h) / s;
                            ((lw - 24.0).max(400.0), (lh - 48.0).max(420.0))
                        })
                        .unwrap_or((1800.0, 1000.0));

                let mode_key = req.mode.clone();
                let saved_for_mode = saved_popout_sizes.get(&mode_key).copied();
                let (raw_w, raw_h) = match saved_for_mode {
                    Some(sz) => (f64::from(sz.width), f64::from(sz.height)),
                    None => (f64::from(req.width), f64::from(req.height)),
                };
                let w = raw_w.clamp(340.0, max_mon_w.min(3200.0));
                let h = raw_h.clamp(360.0, max_mon_h.min(2000.0));
                let pos = compute_detached_position(
                    main_hwnd_raw,
                    monitor.as_ref(),
                    w,
                    h,
                    cascade_idx,
                );
                cascade_idx = cascade_idx.wrapping_add(1);

                let (mode_min_w, mode_min_h) = mode_min_inner_size(&mode_key);
                let eff_min_w = f64::from(req.min_width).max(mode_min_w).clamp(340.0, w);
                let eff_min_h = f64::from(req.min_height).max(mode_min_h).clamp(360.0, h);
                let mut wb = WindowBuilder::new()
                    .with_title(&req.title)
                    .with_inner_size(LogicalSize::new(w, h))
                    .with_min_inner_size(LogicalSize::new(eff_min_w, eff_min_h))
                    .with_resizable(true)
                    .with_theme(Some(Theme::Dark))
                    .with_visible(false);
                if let Some(p) = pos {
                    wb = wb.with_position(p);
                }
                if let Some(ic) = icon::build_window_icon(32) {
                    wb = wb.with_window_icon(Some(ic));
                }

                let Ok(child_win) = wb.build(target) else {
                    return;
                };

                #[cfg(windows)]
                {
                    if let Some(ic) = icon::build_window_icon(64) {
                        child_win.set_taskbar_icon(Some(ic));
                    }
                    win32::apply_dark_titlebar(child_win.hwnd());
                }

                let saved_flag = if saved_for_mode.is_some() {
                    "&saved_size=1"
                } else {
                    ""
                };
                let mut saved_modes_vec: Vec<&str> = saved_popout_sizes
                    .keys()
                    .map(String::as_str)
                    .filter(|k| {
                        !k.is_empty()
                            && k.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                    })
                    .collect();
                saved_modes_vec.sort_unstable();
                let saved_modes_csv = saved_modes_vec.join(",");
                let saved_modes_q = if saved_modes_csv.is_empty() {
                    String::new()
                } else {
                    format!("&saved_modes={saved_modes_csv}")
                };
                let child_url = format!(
                    "{base_url}/?{}&win_id={window_id}{saved_flag}{saved_modes_q}",
                    req.url_query
                );
                let initial_zoom = saved_popout_zooms
                    .get(&mode_key)
                    .copied()
                    .or(saved_main_zoom)
                    .unwrap_or(1.0);
                let pending = PendingDetachedOpen {
                    app_id: window_id,
                    mode_key,
                    child_url,
                    initial_zoom,
                    window: child_win,
                };
                if cfg!(windows) {
                    deferred_queues.borrow_mut().opening.push(pending);
                    win32::post_deferred_ops(main_hwnd);
                } else {
                    let built = {
                        let mut ctx_guard = web_context_rc.borrow_mut();
                        ctx_guard.as_mut().and_then(|ctx| {
                            build_detached_webview(
                                ctx,
                                pending,
                                devtools_enabled,
                                &token_init_script,
                                &proxy,
                            )
                        })
                    };
                    if let Some(entry) = built {
                        let wid = entry.window.id();
                        app_id_to_wid.borrow_mut().insert(window_id, wid);
                        detached_windows.borrow_mut().insert(wid, entry);
                    }
                }
            }
            Event::UserEvent(DesktopCommand::SetAlwaysOnTop { window_id, on_top }) => {
                let wid_opt = app_id_to_wid.borrow().get(&window_id).copied();
                if let Some(wid) = wid_opt {
                    if let Some(entry) = detached_windows.borrow().get(&wid) {
                        entry.window.set_always_on_top(on_top);
                    }
                } else if in_flight_open_id.get() == Some(window_id)
                    || deferred_queues
                        .borrow()
                        .opening
                        .iter()
                        .any(|p| p.app_id == window_id)
                {
                    pending_window_cmds
                        .borrow_mut()
                        .entry(window_id)
                        .or_default()
                        .always_on_top = Some(on_top);
                }
            }
            Event::UserEvent(DesktopCommand::Resize {
                window_id,
                width,
                height,
                mode,
                auto_fit,
            }) => {
                let wid_opt = app_id_to_wid.borrow().get(&window_id).copied();
                if let Some(wid) = wid_opt {
                    if let Some(entry) = detached_windows.borrow_mut().get_mut(&wid) {
                        let mode_changed = mode
                            .as_deref()
                            .is_some_and(|m| !m.is_empty() && m != entry.mode);
                        if let Some(m) = mode.filter(|s| !s.is_empty()) {
                            entry.mode = m;
                        }
                        // Never let delayed auto_fit clobber a user's saved size for the active mode!
                        if auto_fit && saved_popout_sizes.contains_key(&entry.mode) {
                            return;
                        }
                        let cur_mon = entry
                            .window
                            .current_monitor()
                            .or_else(|| target.primary_monitor());
                        let (max_w, max_h) = work_area_for_window_or_monitor(
                            window_hwnd_raw(&entry.window),
                            cur_mon.as_ref(),
                        )
                        .map(|(_, _, w, h, s)| {
                            let lw = f64::from(w) / s;
                            let lh = f64::from(h) / s;
                            ((lw - 24.0).max(400.0), (lh - 48.0).max(400.0))
                        })
                        .unwrap_or((1800.0, 1000.0));
                        let (target_w, target_h) = if mode_changed && !auto_fit {
                            if let Some(saved) = saved_popout_sizes.get(&entry.mode) {
                                (f64::from(saved.width), f64::from(saved.height))
                            } else {
                                (f64::from(width), f64::from(height))
                            }
                        } else {
                            (f64::from(width), f64::from(height))
                        };
                        let clamped_w = target_w.clamp(340.0, max_w.min(3200.0));
                        let clamped_h = target_h.clamp(360.0, max_h.min(2000.0));
                        if mode_changed {
                            let (min_w, min_h) = mode_min_inner_size(&entry.mode);
                            entry.window.set_min_inner_size(Some(LogicalSize::new(
                                min_w.clamp(340.0, clamped_w),
                                min_h.clamp(360.0, clamped_h),
                            )));
                        }
                        entry.ignore_resize_until = Instant::now() + Duration::from_millis(380);
                        entry
                            .window
                            .set_inner_size(LogicalSize::new(clamped_w, clamped_h));
                        clamp_window_onto_monitor(&entry.window, cur_mon, clamped_w, clamped_h);
                        if mode_changed && !auto_fit {
                            if let Some(&target_z) = saved_popout_zooms.get(&entry.mode) {
                                entry.ignore_zoom_until = Instant::now() + Duration::from_millis(350);
                                let _ = entry.webview.zoom(target_z);
                                notify_webview_app_zoom(&entry.webview, target_z);
                            }
                        }
                    }
                } else if in_flight_open_id.get() == Some(window_id)
                    || deferred_queues
                        .borrow()
                        .opening
                        .iter()
                        .any(|p| p.app_id == window_id)
                {
                    pending_window_cmds
                        .borrow_mut()
                        .entry(window_id)
                        .or_default()
                        .resize = Some((width, height, mode, auto_fit));
                }
            }
            Event::UserEvent(DesktopCommand::ReapplyInitialZoom { window_id }) => {
                match window_id {
                    None => {
                        if main_initial_zoom_pending {
                            main_initial_zoom_pending = false;
                            let target = saved_main_zoom.unwrap_or(1.0);
                            if let Some(ref wv) = webview_slot {
                                let needs_reapply = read_webview_zoom(wv)
                                    .is_none_or(|cur| (cur - target).abs() >= 0.005);
                                if needs_reapply && (target - 1.0).abs() >= 0.005 {
                                    main_ignore_zoom_until =
                                        Instant::now() + Duration::from_millis(350);
                                    let _ = wv.zoom(target);
                                }
                                notify_webview_app_zoom(wv, target);
                            }
                        }
                    }
                    Some(app_id) => {
                        if let Some(wid) = app_id_to_wid.borrow().get(&app_id).copied() {
                            if let Some(entry) = detached_windows.borrow_mut().get_mut(&wid) {
                                if entry.initial_zoom_pending {
                                    entry.initial_zoom_pending = false;
                                    let target = entry.initial_zoom;
                                    let needs_reapply = read_webview_zoom(&entry.webview)
                                        .is_none_or(|cur| (cur - target).abs() >= 0.005);
                                    if needs_reapply && (target - 1.0).abs() >= 0.005 {
                                        entry.ignore_zoom_until =
                                            Instant::now() + Duration::from_millis(350);
                                        let _ = entry.webview.zoom(target);
                                    }
                                    notify_webview_app_zoom(&entry.webview, target);
                                }
                            }
                        }
                    }
                }
            }
            Event::UserEvent(DesktopCommand::SetMainZoom { zoom }) => {
                let z = normalize_zoom_factor(zoom).unwrap_or(1.0);
                live_main_zoom_bits.store(z.to_bits(), Ordering::Relaxed);
                main_initial_zoom_pending = false;
                main_ignore_zoom_until = Instant::now() + Duration::from_millis(350);
                if let Some(ref wv) = webview_slot {
                    let _ = wv.zoom(z);
                    notify_webview_app_zoom(wv, z);
                }
                saved_main_zoom = if (z - 1.0).abs() < 0.005 {
                    None
                } else {
                    Some(z)
                };
                save_window_zooms(&settings_path, saved_main_zoom, &saved_popout_zooms);
            }
            Event::UserEvent(DesktopCommand::ZoomChanged { window_id, zoom }) => {
                if let Some(z) = normalize_zoom_factor(zoom) {
                    match window_id {
                        None => {
                            if Instant::now() >= main_ignore_zoom_until {
                                let prev = saved_main_zoom.unwrap_or(1.0);
                                live_main_zoom_bits.store(z.to_bits(), Ordering::Relaxed);
                                if (z - prev).abs() >= 0.005 {
                                    saved_main_zoom = if (z - 1.0).abs() < 0.005 {
                                        None
                                    } else {
                                        Some(z)
                                    };
                                    save_window_zooms(
                                        &settings_path,
                                        saved_main_zoom,
                                        &saved_popout_zooms,
                                    );
                                }
                                if let Some(ref wv) = webview_slot {
                                    notify_webview_app_zoom(wv, z);
                                }
                            }
                        }
                        Some(app_id) => {
                            if let Some(wid) = app_id_to_wid.borrow().get(&app_id).copied() {
                                if let Some(entry) = detached_windows.borrow().get(&wid) {
                                    if Instant::now() >= entry.ignore_zoom_until {
                                        let prev = saved_popout_zooms.get(&entry.mode).copied();
                                        if prev.is_none_or(|p| (p - z).abs() >= 0.005) {
                                            saved_popout_zooms.insert(entry.mode.clone(), z);
                                            save_window_zooms(
                                                &settings_path,
                                                saved_main_zoom,
                                                &saved_popout_zooms,
                                            );
                                        }
                                        notify_webview_app_zoom(&entry.webview, z);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Event::UserEvent(DesktopCommand::ServerStopped { reason }) => {
                if !win32::is_shutdown_requested() {
                    win32::mark_shutdown_requested();
                    window.set_visible(false);
                    for entry in detached_windows.borrow().values() {
                        entry.window.set_visible(false);
                    }
                    let msg = format!(
                        "Bulochka-h5 local server stopped unexpectedly / локальный сервер неожиданно остановился:\n\n{reason}\n\nThe application will now close / Приложение будет закрыто."
                    );
                    win32::show_error_dialog("Bulochka-h5 — Server Stopped", &msg);
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(DesktopCommand::RequestGracefulExit) => {
                if !win32::is_shutdown_requested() {
                    begin_graceful_exit(
                        &settings_path,
                        &saved_popout_sizes,
                        &mut popout_sizes_dirty,
                        &window,
                        &detached_windows,
                        control_flow,
                    );
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::ScaleFactorChanged { .. },
                ..
            } => {
                // Cross-monitor DPI transitions trigger a synthetic Resized event; never mistake it
                // for a manual user resize!
                if let Some(entry) = detached_windows.borrow_mut().get_mut(&window_id) {
                    entry.ignore_resize_until = Instant::now() + Duration::from_millis(500);
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::Resized(phys_size),
                ..
            } => {
                if window_id != main_window_id && phys_size.width > 0 && phys_size.height > 0 {
                    if let Some(entry) = detached_windows.borrow().get(&window_id) {
                        if !entry.window.is_maximized()
                            && Instant::now() >= entry.ignore_resize_until
                        {
                            let scale = entry.window.scale_factor().max(0.5);
                            let logical: LogicalSize<u32> = phys_size.to_logical(scale);
                            if logical.width >= 340 && logical.height >= 360 {
                                saved_popout_sizes.insert(
                                    entry.mode.clone(),
                                    SavedWindowSize {
                                        width: logical.width.clamp(340, 3200),
                                        height: logical.height.clamp(360, 2000),
                                    },
                                );
                                popout_sizes_dirty = true;
                            }
                        }
                    }
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if window_id != main_window_id {
                    // Close ONLY this floating hand window; defer WebView2 drop outside tao's
                    // event_handler on Windows so COM message pumping never re-enters tao.
                    let removed = detached_windows.borrow_mut().remove(&window_id);
                    if let Some(entry) = removed {
                        app_id_to_wid.borrow_mut().remove(&entry.app_id);
                        pending_window_cmds.borrow_mut().remove(&entry.app_id);
                        entry.window.set_visible(false);
                        if cfg!(windows) {
                            deferred_queues.borrow_mut().closing.push(entry);
                            win32::post_deferred_ops(main_hwnd);
                        } else {
                            drop(entry);
                        }
                    }
                    if popout_sizes_dirty {
                        save_popout_sizes(&settings_path, &saved_popout_sizes);
                        popout_sizes_dirty = false;
                    }
                    return;
                }
                begin_graceful_exit(
                    &settings_path,
                    &saved_popout_sizes,
                    &mut popout_sizes_dirty,
                    &window,
                    &detached_windows,
                    control_flow,
                );
            }
            Event::LoopDestroyed => {
                win32::mark_shutdown_requested();
                win32::set_deferred_ops_handler(None);
                if popout_sizes_dirty {
                    save_popout_sizes(&settings_path, &saved_popout_sizes);
                    popout_sizes_dirty = false;
                }
                window.set_visible(false);
                for entry in detached_windows.borrow().values() {
                    entry.window.set_visible(false);
                }
                // Pure-Rust server shutdown (flushes SQLite WAL, persists `last_db_path`, removes
                // `runtime.json`) with ZERO Win32 COM message pumping.
                // Keep `single_guard_slot` until after WebView2 teardown (or OS process exit on WM_ENDSESSION).
                if let Some(srv) = server_guard.borrow_mut().take() {
                    srv.shutdown();
                }
            }
            _ => {}
        }
    });

    // Clean WebView2 teardown strictly outside `tao`'s event handler (on Restart Manager
    // `WM_ENDSESSION`, `tao` calls `std::process::exit(0)` right after `Event::LoopDestroyed`).
    win32::set_deferred_ops_handler(None);
    {
        let mut q = deferred_queues.borrow_mut();
        q.closing.clear();
        q.opening.clear();
    }
    pending_window_cmds.borrow_mut().clear();
    app_id_to_wid.borrow_mut().clear();
    detached_windows.borrow_mut().clear();
    let _ = webview_slot.take();
    let _ = web_context_rc.borrow_mut().take();
    if let Some(srv) = server_guard.borrow_mut().take() {
        srv.shutdown();
    }
    drop(_server_cleanup);
    let _ = single_guard_slot.take();
    drop(window);

    if exit_code != 0 {
        std::process::exit(exit_code);
    }
    Ok(())
}

fn install_crash_diagnostics(crash_log_path: PathBuf) {
    win32::install_unhandled_exception_filter(&crash_log_path);

    let log_for_hook = crash_log_path;
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("unnamed");
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mem = win32::system_memory_summary();
        let bt = std::backtrace::Backtrace::force_capture();
        let ver = env!("H2N5_APP_VERSION");
        let entry = format!(
            "\n=== RUST PANIC (v{ver}, unix={ts}, pid={}, thread={thread_name}) ===\nLocation: {loc}\nMessage:  {payload}\nMemory:   {mem}\nBacktrace:\n{bt}\n========================================================\n",
            std::process::id()
        );
        if let Some(parent) = log_for_hook.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_for_hook)
        {
            let _ = std::io::Write::write_all(&mut f, entry.as_bytes());
        }
        if (thread_name == "main" || thread_name.starts_with("pd-desktop-srv"))
            && !win32::is_shutdown_requested()
        {
            let msg = format!(
                "Bulochka-h5 v{ver} encountered an internal error / столкнулся с внутренней ошибкой:\n\n{payload}\n({loc})\n\nCrash log saved to / Лог сохранён в:\n{}",
                log_for_hook.display()
            );
            win32::show_error_dialog("Bulochka-h5 — Unexpected Error", &msg);
        }
    }));
}

fn main() {
    let crash_log_path = config::resolve_crash_log_path();
    install_crash_diagnostics(crash_log_path);

    if let Err(err) = run() {
        let msg = format!("{err:#}");
        win32::show_error_dialog("Bulochka-h5 — Startup Error", &msg);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    #[test]
    fn programmatic_icon_has_gold_spade_five_and_transparent_corners() {
        let rgba = icon::render_icon_rgba_for_test(64);
        assert_eq!(rgba.len(), 64 * 64 * 4);
        // Outer corner (0, 0) must be transparent due to rounded badge
        assert_eq!(rgba[3], 0, "top-left corner should be transparent");
        // Left spade lobe pixel (u = -0.31 -> px = 22, v = 0.0 -> py = 32) must be warm gold
        let spade_idx = (32 * 64 + 22) * 4;
        assert_eq!(rgba[spade_idx + 3], 255, "spade pixel should be opaque");
        assert!(
            rgba[spade_idx] > 180 && rgba[spade_idx + 1] > 130 && rgba[spade_idx] > rgba[spade_idx + 2],
            "spade pixel should be warm gold, got RGBA=({}, {}, {}, {})",
            rgba[spade_idx],
            rgba[spade_idx + 1],
            rgba[spade_idx + 2],
            rgba[spade_idx + 3]
        );
        // Right numeral "5" top bar pixel (u = +0.35 -> px = 43, v = -0.40 -> py = 19) must be champagne gold
        let five_idx = (19 * 64 + 43) * 4;
        assert_eq!(rgba[five_idx + 3], 255, "numeral 5 pixel should be opaque");
        assert!(
            rgba[five_idx] > 200 && rgba[five_idx + 1] > 160 && rgba[five_idx] > rgba[five_idx + 2],
            "numeral 5 pixel should be champagne gold, got RGBA=({}, {}, {}, {})",
            rgba[five_idx],
            rgba[five_idx + 1],
            rgba[five_idx + 2],
            rgba[five_idx + 3]
        );
    }

    #[test]
    fn embedded_server_ephemeral_port_health_and_graceful_wal_shutdown() {
        let tmp = std::env::temp_dir().join(format!("pd_desktop_unit_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let db_path = tmp.join("unit_test.pddb");
        let ui_dir = tmp.join("ui_dist");
        fs::create_dir_all(&ui_dir).unwrap();
        fs::write(ui_dir.join("index.html"), "<!doctype html><title>PokerDesk</title>").unwrap();

        let env = ResolvedDesktopEnv {
            server_config: pd_server::ServerConfig {
                host: "127.0.0.1".into(),
                port: 0,
                initial_db: Some(db_path.clone()),
                ui_dist_dir: Some(ui_dir),
                default_h2n_config: PathBuf::from(pd_server::DEFAULT_H2N_CONFIG_DIR),
                dll_path: None,
            },
            webview_data_dir: tmp.join("wv2"),
            settings_path: tmp.join("settings.json"),
            runtime_info_path: tmp.join("runtime.json"),
            ui_dist_found: true,
            devtools: false,
        };

        let server = EmbeddedServer::start_with_config_path(&env, Some(tmp.join("config.sqlite")))
            .expect("embedded server should start");
        assert!(server.bound_addr.port() > 0);
        assert!(env.runtime_info_path.is_file());

        // 1. Direct HTTP without token must fail with 401
        let mut s_unauth = TcpStream::connect(server.bound_addr).expect("connect unauth");
        s_unauth
            .write_all(
                format!(
                    "GET /api/health HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                    server.bound_addr
                )
                .as_bytes(),
            )
            .unwrap();
        let mut resp_unauth = String::new();
        s_unauth.read_to_string(&mut resp_unauth).unwrap();
        assert!(
            resp_unauth.starts_with("HTTP/1.1 401"),
            "expected 401 without token, got: {resp_unauth}"
        );

        // 2. Wrong Host port must fail with 403 even with valid token
        let rt_raw = fs::read_to_string(&env.runtime_info_path).expect("read runtime.json");
        let rt_info: RuntimeInfo = serde_json::from_str(&rt_raw).expect("parse runtime.json");
        let tok = rt_info.token.expect("runtime.json must contain token");
        assert_eq!(tok.len(), 64);
        assert!(tok.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

        let mut s_bad_port = TcpStream::connect(server.bound_addr).expect("connect bad port");
        s_bad_port
            .write_all(
                format!(
                    "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:9999\r\nX-H2N5-Token: {tok}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        let mut resp_bad_port = String::new();
        s_bad_port.read_to_string(&mut resp_bad_port).unwrap();
        assert!(
            resp_bad_port.starts_with("HTTP/1.1 403"),
            "expected 403 on wrong Host port, got: {resp_bad_port}"
        );

        // 3. Valid X-H2N5-Token + exact bound port succeeds with 200 OK
        let mut stream = TcpStream::connect(server.bound_addr).expect("connect to embedded server");
        stream
            .write_all(
                format!(
                    "GET /api/health HTTP/1.1\r\nHost: {}\r\nX-H2N5-Token: {tok}\r\nConnection: close\r\n\r\n",
                    server.bound_addr
                )
                .as_bytes(),
            )
            .unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "unexpected response: {resp}");
        assert!(resp.contains("\"status\":\"ok\""), "missing status ok: {resp}");

        // Graceful shutdown must persist settings.json, clean runtime.json, and flush SQLite WAL
        server.shutdown();
        assert!(!env.runtime_info_path.exists());
        assert!(env.settings_path.is_file());
        let wal_path = db_path.join("meta.sqlite-wal");
        let wal_len = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert_eq!(wal_len, 0, "SQLite WAL should be flushed & truncated on shutdown");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn external_url_classifier_handles_bulochka_and_local_origins() {
        assert!(is_external_http_url("https://bulochka.gg/account#keys"));
        assert!(is_external_http_url("https://bulochka.gg/connect?token=abc"));
        assert!(is_external_http_url("http://example.com/path"));
        assert!(!is_external_http_url("http://127.0.0.1:47895/?hand_uid=42"));
        assert!(!is_external_http_url("http://localhost:47895/"));
        assert!(!is_external_http_url("http://[::1]:47895/"));
        assert!(!is_external_http_url("javascript:alert(1)"));
        assert!(!is_external_http_url("file:///C:/Windows/win.ini"));
    }

    #[test]
    fn restart_manager_cli_flag_and_registration_work() {
        let cli = DesktopCli::try_parse_from(["Bulochka-h5.exe", "--restarted"])
            .expect("--restarted CLI flag should be accepted");
        assert!(cli.restarted);
        #[cfg(windows)]
        assert!(
            win32::register_application_restart(),
            "RegisterApplicationRestart should succeed on Windows"
        );
    }

    #[test]
    fn wave4_shutdown_flag_and_bounded_server_shutdown() {
        let tmp = std::env::temp_dir().join(format!("pd_desktop_wave4_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let db_path = tmp.join("wave4_shutdown.pddb");
        let ui_dir = tmp.join("ui_dist");
        fs::create_dir_all(&ui_dir).unwrap();
        fs::write(ui_dir.join("index.html"), "<!doctype html><title>PokerDesk</title>").unwrap();

        let env = ResolvedDesktopEnv {
            server_config: pd_server::ServerConfig {
                host: "127.0.0.1".into(),
                port: 0,
                initial_db: Some(db_path),
                ui_dist_dir: Some(ui_dir),
                default_h2n_config: PathBuf::from(pd_server::DEFAULT_H2N_CONFIG_DIR),
                dll_path: None,
            },
            webview_data_dir: tmp.join("wv2"),
            settings_path: tmp.join("settings.json"),
            runtime_info_path: tmp.join("runtime.json"),
            ui_dist_found: true,
            devtools: false,
        };

        let server = EmbeddedServer::start_with_config_path(&env, Some(tmp.join("config.sqlite")))
            .expect("embedded server should start");
        assert!(env.runtime_info_path.is_file());

        let t0 = std::time::Instant::now();
        server.shutdown();
        let elapsed = t0.elapsed();
        assert!(
            elapsed.as_millis() < 1500,
            "bounded shutdown took too long: {elapsed:?}"
        );
        assert!(!env.runtime_info_path.exists());

        {
            let _guard = win32::SHUTDOWN_FLAG_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            win32::mark_shutdown_requested();
            assert!(win32::is_shutdown_requested());
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn popup_mode_min_size_and_port_isolated_desktop_paths() {
        assert_eq!(mode_min_inner_size("popup"), (680.0, 480.0));
        assert_eq!(mode_min_inner_size("bulochka_ask"), (480.0, 420.0));

        let tmp = std::env::temp_dir().join(format!("pd_desktop_env_paths_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let cli_isolated = DesktopCli::try_parse_from(["Bulochka-h5.exe", "--port", "49123"])
            .expect("--port should parse");
        let env_isolated = config::resolve_desktop_env_in_dir(&cli_isolated, &tmp, tmp.clone());
        assert_eq!(
            env_isolated
                .webview_data_dir
                .file_name()
                .and_then(|s| s.to_str()),
            Some("WebView2-49123")
        );
        assert_eq!(
            env_isolated
                .runtime_info_path
                .file_name()
                .and_then(|s| s.to_str()),
            Some("runtime-49123.json")
        );

        let cli_default =
            DesktopCli::try_parse_from(["Bulochka-h5.exe"]).expect("default CLI should parse");
        let env_default = config::resolve_desktop_env_in_dir(&cli_default, &tmp, tmp.clone());
        assert_eq!(
            env_default
                .webview_data_dir
                .file_name()
                .and_then(|s| s.to_str()),
            Some("WebView2")
        );
        assert_eq!(
            env_default
                .runtime_info_path
                .file_name()
                .and_then(|s| s.to_str()),
            Some("runtime.json")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn webview_http_cache_invalidation_clears_cache_on_version_or_index_change_and_preserves_local_storage(
    ) {
        let tmp = std::env::temp_dir().join(format!(
            "pd_desktop_wv2_cache_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let wv2_dir = tmp.join("WebView2");
        let ui_dir = tmp.join("ui_dist");
        let default_profile = wv2_dir.join("EBWebView").join("Default");
        let cache_dir = default_profile.join("Cache");
        let code_cache_dir = default_profile.join("Code Cache");
        let local_storage_dir = default_profile.join("Local Storage");
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(&code_cache_dir).unwrap();
        fs::create_dir_all(&local_storage_dir).unwrap();
        fs::create_dir_all(&ui_dir).unwrap();
        fs::write(&cache_dir.join("data_0"), b"stale-http").unwrap();
        fs::write(&code_cache_dir.join("js.bin"), b"stale-js").unwrap();
        fs::write(&local_storage_dir.join("keep.ldb"), b"user-prefs").unwrap();
        fs::write(ui_dir.join("index.html"), b"<html>v45</html>").unwrap();

        assert!(invalidate_webview_http_cache_if_ui_changed(
            &wv2_dir,
            Some(&ui_dir),
            "5.0.45"
        ));
        assert!(!cache_dir.exists());
        assert!(!code_cache_dir.exists());
        assert!(local_storage_dir.join("keep.ldb").is_file());
        assert!(wv2_dir.join("ui_cache_fingerprint.txt").is_file());

        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(&cache_dir.join("f1"), b"fresh").unwrap();
        assert!(!invalidate_webview_http_cache_if_ui_changed(
            &wv2_dir,
            Some(&ui_dir),
            "5.0.45"
        ));
        assert!(cache_dir.join("f1").is_file());

        assert!(invalidate_webview_http_cache_if_ui_changed(
            &wv2_dir,
            Some(&ui_dir),
            "5.0.46"
        ));
        assert!(!cache_dir.exists());
        assert!(local_storage_dir.join("keep.ldb").is_file());

        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(&cache_dir.join("f2"), b"same-ver-new-ui").unwrap();
        fs::write(ui_dir.join("index.html"), b"<html>v46-rebuilt</html>").unwrap();
        assert!(invalidate_webview_http_cache_if_ui_changed(
            &wv2_dir,
            Some(&ui_dir),
            "5.0.46"
        ));
        assert!(!cache_dir.exists());
        assert!(local_storage_dir.join("keep.ldb").is_file());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tao_window_host_dispatches_request_graceful_exit() {
        let mut builder = EventLoopBuilder::<DesktopCommand>::with_user_event();
        #[cfg(windows)]
        {
            builder.with_any_thread(true);
        }
        let mut event_loop = builder.build();
        let host = TaoWindowHost {
            proxy: event_loop.create_proxy(),
            next_id: AtomicU64::new(1),
            live_main_zoom_bits: Arc::new(AtomicU64::new(1.0_f64.to_bits())),
        };
        host.request_graceful_exit()
            .expect("TaoWindowHost::request_graceful_exit should send event");

        let mut saw_exit = false;
        let mut ticks = 0u32;
        event_loop.run_return(|ev, _, control_flow| {
            *control_flow = ControlFlow::Wait;
            match ev {
                Event::UserEvent(DesktopCommand::RequestGracefulExit) => {
                    saw_exit = true;
                    *control_flow = ControlFlow::Exit;
                }
                Event::MainEventsCleared => {
                    ticks += 1;
                    if ticks > 20 {
                        *control_flow = ControlFlow::Exit;
                    }
                }
                _ => {}
            }
        });
        assert!(
            saw_exit,
            "EventLoop should receive DesktopCommand::RequestGracefulExit"
        );
    }
}
