//! Desktop CLI flags, path auto-discovery (`ui/dist`, `pokerdesk.dll`, H2N3 Config, `.pddb`),
//! persistent user settings (`last_db_path`), and runtime status file management.

use clap::Parser;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

pub const DEFAULT_H2N_CONFIG_DIR: &str = r"C:\Program Files\Hand2Note\Config";

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub initial_db: Option<PathBuf>,
    pub ui_dist_dir: Option<PathBuf>,
    pub default_h2n_config: PathBuf,
    pub dll_path: Option<PathBuf>,
}

#[cfg(test)]
mod regress_unc_prefix;

#[derive(Parser, Debug, Clone)]
#[command(
    name = "Bulochka-h5",
    version = env!("H2N5_APP_VERSION"),
    about = "Bulochka-h5 — Native Local Offline Poker Analytics Desktop App"
)]
pub struct DesktopCli {
    /// Optional `.pddb` database path to open (or create) on startup.
    #[arg(long = "db", value_name = "PATH")]
    pub db: Option<PathBuf>,

    /// Optional positional `.pddb` path (supports dragging a `.pddb` folder onto Bulochka-h5.exe).
    #[arg(value_name = "DB_PATH")]
    pub positional_db: Option<PathBuf>,

    /// Optional explicit path to built UI assets (`ui/dist/`).
    #[arg(long = "ui-dir", value_name = "DIR")]
    pub ui_dir: Option<PathBuf>,

    /// Optional explicit path to `pokerdesk.dll` for Python research scripts.
    #[arg(long = "dll", value_name = "FILE")]
    pub dll: Option<PathBuf>,

    /// Optional Hand2Note 3 Config folder path (defaults to `C:\Program Files\Hand2Note\Config`).
    #[arg(long = "h2n-config", value_name = "DIR")]
    pub h2n_config: Option<PathBuf>,

    /// Optional local HTTP port (default `0` = ephemeral `127.0.0.1:0`).
    #[arg(long = "port", default_value_t = 0)]
    pub port: u16,

    /// Enable WebView2 developer tools even in Release builds.
    #[arg(long = "devtools")]
    pub devtools: bool,

    /// Passed automatically by Windows Restart Manager when relaunching after an MSI upgrade.
    #[arg(long = "restarted", hide = true)]
    pub restarted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWindowSize {
    pub width: u32,
    pub height: u32,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct DesktopSettings {
    pub last_db_path: Option<String>,
    #[serde(default)]
    pub popout_sizes: HashMap<String, SavedWindowSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_zoom: Option<f64>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub popout_zooms: HashMap<String, f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeInfo {
    pub version: String,
    pub pid: u32,
    pub host: String,
    pub port: u16,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    pub ui_dist_dir: Option<String>,
    pub dll_path: Option<String>,
    pub initial_db: Option<String>,
}

pub struct ResolvedDesktopEnv {
    pub server_config: ServerConfig,
    pub webview_data_dir: PathBuf,
    pub settings_path: PathBuf,
    pub runtime_info_path: PathBuf,
    pub ui_dist_found: bool,
    pub devtools: bool,
}

/// Resolves all paths (`ui/dist`, `pokerdesk.dll`, H2N3 Config, active `.pddb`, WebView2 user data)
/// relative to `PokerDesk.exe`, workspace ancestors, `%LOCALAPPDATA%\PokerDesk`, and CLI overrides.
pub fn resolve_desktop_env(cli: &DesktopCli) -> ResolvedDesktopEnv {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));

    let data_dir = resolve_app_data_dir(&exe_dir);
    resolve_desktop_env_in_dir(cli, &exe_dir, data_dir)
}

pub(crate) fn resolve_desktop_env_in_dir(
    cli: &DesktopCli,
    exe_dir: &Path,
    data_dir: PathBuf,
) -> ResolvedDesktopEnv {
    let _ = fs::create_dir_all(&data_dir);

    let webview_data_dir = if cli.port != 0 {
        data_dir.join(format!("WebView2-{}", cli.port))
    } else {
        data_dir.join("WebView2")
    };
    let _ = fs::create_dir_all(&webview_data_dir);

    let settings_path = data_dir.join("settings.json");
    let runtime_info_path = if cli.port != 0 {
        data_dir.join(format!("runtime-{}.json", cli.port))
    } else {
        data_dir.join("runtime.json")
    };

    let ui_dist_dir = discover_ui_dist(cli.ui_dir.as_deref(), exe_dir);
    let ui_dist_found = ui_dist_dir.is_some();
    let dll_path = discover_dll(cli.dll.as_deref(), exe_dir);
    let default_h2n_config = resolve_h2n_config(cli.h2n_config.as_deref());

    let explicit_db = cli.db.clone().or_else(|| cli.positional_db.clone());
    let initial_db = resolve_initial_db(
        explicit_db,
        exe_dir,
        &data_dir,
        &settings_path,
        dll_path.as_deref(),
    );

    let server_config = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: cli.port,
        initial_db: Some(initial_db),
        ui_dist_dir,
        default_h2n_config,
        dll_path,
    };

    ResolvedDesktopEnv {
        server_config,
        webview_data_dir,
        settings_path,
        runtime_info_path,
        ui_dist_found,
        devtools: cfg!(debug_assertions) || cli.devtools,
    }
}

/// Resolves `%LOCALAPPDATA%\Hand2Note 5\logs\crash.log` (creating `logs/` if needed).
pub fn resolve_crash_log_path() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let logs_dir = resolve_app_data_dir(&exe_dir).join("logs");
    let _ = fs::create_dir_all(&logs_dir);
    logs_dir.join("crash.log")
}

fn resolve_app_data_dir(exe_dir: &Path) -> PathBuf {
    #[cfg(feature = "offline")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let p = PathBuf::from(local).join("Bulochka-h5 Offline");
            if fs::create_dir_all(&p).is_ok() {
                return p;
            }
        }
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            let p = PathBuf::from(xdg).join("bulochka-h5-offline");
            if fs::create_dir_all(&p).is_ok() {
                return p;
            }
        }
        return exe_dir.join(".bulochka_h5_offline_data");
    }
    #[cfg(not(feature = "offline"))]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let p = PathBuf::from(local).join("Hand2Note 5");
            if fs::create_dir_all(&p).is_ok() {
                return p;
            }
        }
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            let p = PathBuf::from(xdg).join("hand2note5");
            if fs::create_dir_all(&p).is_ok() {
                return p;
            }
        }
        exe_dir.join(".hand2note5_data")
    }
}

fn is_valid_ui_dist(dir: &Path) -> bool {
    dir.is_dir() && dir.join("index.html").is_file()
}

/// Auto-discovers `ui/dist/` relative to executable, ancestor workspace dirs, or CWD.
pub fn discover_ui_dist(explicit: Option<&Path>, exe_dir: &Path) -> Option<PathBuf> {
    if let Some(p) = explicit {
        if is_valid_ui_dist(p) {
            return Some(p.canonicalize().unwrap_or_else(|_| p.to_path_buf()));
        }
    }

    let mut candidates: Vec<PathBuf> = vec![
        exe_dir.join("ui").join("dist"),
        exe_dir.join("ui"),
        exe_dir.join("dist"),
    ];

    // Walk up up to 4 parent directories from executable (covers `crates/pd-desktop/target/release` & `dist/`)
    let mut cur = exe_dir.parent();
    for _ in 0..4 {
        if let Some(anc) = cur {
            candidates.push(anc.join("ui").join("dist"));
            cur = anc.parent();
        } else {
            break;
        }
    }

    candidates.push(PathBuf::from("ui/dist"));
    candidates.push(PathBuf::from("../ui/dist"));
    candidates.push(PathBuf::from("../../ui/dist"));

    for c in candidates {
        if is_valid_ui_dist(&c) {
            return Some(c.canonicalize().unwrap_or(c));
        }
    }
    None
}

/// Auto-discovers `pokerdesk.dll` (or platform shared lib).
/// In release (`strict_release = true`), allows ONLY explicit `--dll` or co-located `exe_dir/pokerdesk.dll`.
pub fn discover_dll(explicit: Option<&Path>, exe_dir: &Path) -> Option<PathBuf> {
    discover_dll_with_mode(explicit, exe_dir, cfg!(not(debug_assertions)))
}

pub(crate) fn discover_dll_with_mode(
    explicit: Option<&Path>,
    exe_dir: &Path,
    strict_release: bool,
) -> Option<PathBuf> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Some(p.canonicalize().unwrap_or_else(|_| p.to_path_buf()));
        }
        return Some(p.to_path_buf());
    }

    let lib_names: &[&str] = if cfg!(windows) {
        &["pokerdesk.dll", "pd_ffi.dll"]
    } else if cfg!(target_os = "macos") {
        &["libpokerdesk.dylib"]
    } else {
        &["libpokerdesk.so"]
    };

    // Always prefer co-located DLL next to Bulochka-h5.exe (installed MSI, dist/, root).
    for name in lib_names {
        let local = exe_dir.join(name);
        if local.is_file() {
            return Some(local.canonicalize().unwrap_or(local));
        }
    }

    if strict_release {
        return None;
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut search_roots: Vec<PathBuf> = Vec::new();
    if let Some(ctd) = std::env::var_os("CARGO_TARGET_DIR") {
        let p = PathBuf::from(ctd);
        if !p.as_os_str().is_empty() {
            search_roots.push(p);
        }
    }
    let mut cur = exe_dir.parent();
    for _ in 0..10 {
        if let Some(anc) = cur {
            search_roots.push(anc.to_path_buf());
            cur = anc.parent();
        } else {
            break;
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        search_roots.push(cwd.clone());
        let mut c_cur = cwd.parent();
        for _ in 0..3 {
            if let Some(anc) = c_cur {
                search_roots.push(anc.to_path_buf());
                c_cur = anc.parent();
            } else {
                break;
            }
        }
    } else {
        search_roots.push(PathBuf::from("."));
    }

    for r in &search_roots {
        for name in lib_names {
            candidates.push(r.join("debug").join(name));
            candidates.push(r.join("target").join("debug").join(name));
            if !r.join("Cargo.toml").is_file() {
                candidates.push(r.join(name));
            }
        }
    }
    for r in &search_roots {
        for name in lib_names {
            candidates.push(r.join("release").join(name));
            candidates.push(r.join("target").join("release").join(name));
            candidates.push(r.join("dist").join(name));
            candidates.push(r.join(name));
        }
    }

    for c in candidates {
        if c.is_file() {
            return Some(c.canonicalize().unwrap_or(c));
        }
    }
    None
}

pub(crate) fn resolve_fallback_dll_path() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    discover_dll(None, &exe_dir)
}

fn resolve_h2n_config(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    let default_dir = PathBuf::from(DEFAULT_H2N_CONFIG_DIR);
    if default_dir.is_dir() {
        return default_dir;
    }
    PathBuf::new()
}

pub fn load_settings(settings_path: &Path) -> DesktopSettings {
    fs::read_to_string(settings_path)
        .ok()
        .and_then(|s| serde_json::from_str::<DesktopSettings>(&s).ok())
        .unwrap_or_default()
}

fn write_file_atomic(target_path: &Path, bytes: &[u8]) {
    if let Some(parent) = target_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = target_path.with_extension(format!("{}.json.tmp", std::process::id()));
    if fs::write(&tmp, bytes).is_ok() {
        let mut renamed = false;
        for attempt in 0..3u32 {
            if fs::rename(&tmp, target_path).is_ok() {
                renamed = true;
                break;
            }
            if attempt < 2 {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
        if !renamed {
            let _ = fs::write(target_path, bytes);
            let _ = fs::remove_file(&tmp);
        }
    } else {
        let _ = fs::write(target_path, bytes);
    }
}

fn write_settings_atomic(settings_path: &Path, settings: &DesktopSettings) {
    if let Ok(json) = serde_json::to_vec_pretty(settings) {
        write_file_atomic(settings_path, &json);
    }
}

pub fn save_last_db_path(settings_path: &Path, db_path: &Path) {
    let mut settings = load_settings(settings_path);
    let clean_str = strip_win_verbatim_prefix(db_path);
    settings.last_db_path = Some(clean_str);
    write_settings_atomic(settings_path, &settings);
}

pub(crate) use crate::window_host::normalize_zoom_factor;

pub fn save_popout_sizes(settings_path: &Path, sizes: &HashMap<String, SavedWindowSize>) {
    if sizes.is_empty() {
        return;
    }
    let mut settings = load_settings(settings_path);
    settings.popout_sizes = sizes.clone();
    write_settings_atomic(settings_path, &settings);
}

pub fn save_window_zooms(
    settings_path: &Path,
    main_zoom: Option<f64>,
    popout_zooms: &HashMap<String, f64>,
) {
    let mut settings = load_settings(settings_path);
    settings.main_zoom = main_zoom
        .and_then(normalize_zoom_factor)
        .filter(|z| (*z - 1.0).abs() >= 0.005);
    settings.popout_zooms = popout_zooms
        .iter()
        .filter_map(|(k, &v)| {
            let clean_key = k.trim();
            if clean_key.is_empty() {
                return None;
            }
            normalize_zoom_factor(v).map(|z| (clean_key.to_string(), z))
        })
        .collect();
    write_settings_atomic(settings_path, &settings);
}

fn has_env_config_override() -> bool {
    ["HAND2NOTE5_CONFIG_DIR", "POKERDESK_CONFIG_DIR"]
        .into_iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.to_string_lossy().trim().is_empty()))
}

fn read_config_sqlite_last_db(data_dir: &Path, dll_path: Option<&Path>) -> Option<PathBuf> {
    let cfg_path = data_dir.join("config.sqlite");
    if !cfg_path.is_file() && !has_env_config_override() {
        return None;
    }
    let dll = dll_path?;
    crate::bridge::read_last_db(dll, data_dir)
}

fn resolve_initial_db(
    explicit_db: Option<PathBuf>,
    exe_dir: &Path,
    data_dir: &Path,
    settings_path: &Path,
    dll_path: Option<&Path>,
) -> PathBuf {
    if let Some(p) = explicit_db {
        return p;
    }

    // 1. Live `config.sqlite::last_db_path` (updated immediately on every DB switch, survives reboots/crashes)
    if let Some(p) = read_config_sqlite_last_db(data_dir, dll_path) {
        return p;
    }

    // 2. Fallback to `settings.json::last_db_path` if it still exists on disk
    let settings = load_settings(settings_path);
    if let Some(last) = settings.last_db_path {
        let p = PathBuf::from(last);
        if p.join("manifest.json").is_file() {
            return p;
        }
    }

    // 2. Existing portable `hand2note5.pddb` (or legacy `pokerdesk.pddb`) next to the executable
    let app_local_db = exe_dir.join("hand2note5.pddb");
    if app_local_db.join("manifest.json").is_file() {
        return app_local_db;
    }
    let legacy_local_db = exe_dir.join("pokerdesk.pddb");
    if legacy_local_db.join("manifest.json").is_file() {
        return legacy_local_db;
    }

    // 3. Default to `%LOCALAPPDATA%\Hand2Note 5\databases\main.pddb` so installed app folders stay clean
    let dbs_dir = data_dir.join("databases");
    let _ = fs::create_dir_all(&dbs_dir);
    dbs_dir.join("main.pddb")
}

/// Resolves the primary-instance `runtime.json` path (`%LOCALAPPDATA%\Hand2Note 5\runtime.json`).
pub fn resolve_default_runtime_info_path() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    resolve_app_data_dir(&exe_dir).join("runtime.json")
}

pub fn write_runtime_info(
    path: &Path,
    bound_addr: SocketAddr,
    cfg: &ServerConfig,
    api_token: &str,
) {
    let info = RuntimeInfo {
        version: env!("H2N5_APP_VERSION").to_string(),
        pid: std::process::id(),
        host: bound_addr.ip().to_string(),
        port: bound_addr.port(),
        url: format!("http://{bound_addr}"),
        token: Some(api_token.to_string()),
        ui_dist_dir: cfg.ui_dist_dir.as_deref().map(strip_win_verbatim_prefix),
        dll_path: cfg.dll_path.as_deref().map(strip_win_verbatim_prefix),
        initial_db: cfg.initial_db.as_deref().map(strip_win_verbatim_prefix),
    };
    if let Ok(json) = serde_json::to_vec_pretty(&info) {
        write_file_atomic(path, &json);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
    }
}

pub fn remove_runtime_info(path: &Path) {
    let _ = fs::remove_file(path);
}

pub(crate) fn strip_win_verbatim_prefix(p: &Path) -> String {
    let s = p.display().to_string();
    // `\\?\UNC\srv\share` is the verbatim form of `\\srv\share`.
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_zoom_factor_clamps_rounds_and_rejects_invalid() {
        assert_eq!(normalize_zoom_factor(f64::NAN), None);
        assert_eq!(normalize_zoom_factor(f64::INFINITY), None);
        assert_eq!(normalize_zoom_factor(0.0), None);
        assert_eq!(normalize_zoom_factor(-1.5), None);
        assert_eq!(normalize_zoom_factor(0.1), Some(0.5));
        assert_eq!(normalize_zoom_factor(5.0), Some(2.0));
        assert_eq!(normalize_zoom_factor(0.849), Some(0.85));
        assert_eq!(normalize_zoom_factor(1.124), Some(1.12));
        assert_eq!(normalize_zoom_factor(1.0), Some(1.0));
    }

    #[test]
    fn save_window_zooms_preserves_existing_settings_and_handles_legacy_json() {
        let tmp = std::env::temp_dir().join(format!("pd_cfg_zoom_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let settings_path = tmp.join("settings.json");

        // Legacy settings.json without zoom keys must load cleanly
        fs::write(
            &settings_path,
            r#"{
  "last_db_path": "D:\\db\\main.pddb",
  "popout_sizes": {
    "popup": { "width": 1200, "height": 800 }
  }
}"#,
        )
        .unwrap();
        let legacy = load_settings(&settings_path);
        assert_eq!(legacy.main_zoom, None);
        assert!(legacy.popout_zooms.is_empty());

        let mut popouts = HashMap::new();
        popouts.insert("popup".to_string(), 0.854);
        popouts.insert("table".to_string(), 3.0);
        save_window_zooms(&settings_path, Some(0.849), &popouts);

        let loaded = load_settings(&settings_path);
        assert_eq!(loaded.last_db_path.as_deref(), Some(r"D:\db\main.pddb"));
        assert_eq!(
            loaded.popout_sizes.get("popup").copied(),
            Some(SavedWindowSize {
                width: 1200,
                height: 800
            })
        );
        assert_eq!(loaded.main_zoom, Some(0.85));
        assert_eq!(loaded.popout_zooms.get("popup").copied(), Some(0.85));
        assert_eq!(loaded.popout_zooms.get("table").copied(), Some(2.0));

        // Resetting main_zoom to 1.0 clears main_zoom while retaining popout_zooms
        save_window_zooms(&settings_path, Some(1.0), &popouts);
        let reset = load_settings(&settings_path);
        assert_eq!(reset.main_zoom, None);
        assert_eq!(reset.popout_zooms.get("popup").copied(), Some(0.85));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn strict_release_discover_dll_ignores_parent_or_target_dirs() {
        let tmp = std::env::temp_dir().join(format!("pd_strict_dll_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let exe_dir = tmp.join("sub").join("app");
        let parent_dll = tmp.join("sub").join("pokerdesk.dll");
        let target_debug_dll = tmp.join("target").join("debug").join("pokerdesk.dll");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(target_debug_dll.parent().unwrap()).unwrap();
        fs::write(&parent_dll, b"stale-parent").unwrap();
        fs::write(&target_debug_dll, b"debug-dll").unwrap();

        // strict_release=true MUST NOT fall back to parent or target/debug
        assert_eq!(discover_dll_with_mode(None, &exe_dir, true), None);

        // strict_release=false (dev/test mode) discovers ancestor/target DLLs cleanly
        assert!(discover_dll_with_mode(None, &exe_dir, false).is_some());

        // Co-located DLL next to EXE wins in strict_release mode
        let local_dll = exe_dir.join("pokerdesk.dll");
        fs::write(&local_dll, b"local-dll").unwrap();
        let resolved = discover_dll_with_mode(None, &exe_dir, true).unwrap();
        assert_eq!(
            resolved.canonicalize().ok(),
            local_dll.canonicalize().ok()
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
