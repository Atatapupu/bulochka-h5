//! Clean release payload packer for `Hand2Note 5`.
//!
//! Strictly whitelists ONLY clean application binaries, built UI assets, clean Python SDK,
//! and (for legacy builds) the uninstaller. Audits both filenames AND raw binary/text contents
//! of every staged file to block databases, secrets, or build-machine home paths.

mod bundle;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

static EMBEDDED_ICO: &[u8] = include_bytes!(env!("H2N5_ICON_PATH"));

const FORBIDDEN_PATH_TOKENS: &[&str] = &[
    ".pddb",
    ".sqlite",
    ".pdpack",
    "__pycache__",
    ".pyc",
    ".pdb",
    ".env",
    ".key",
    ".pem",
];

const FORBIDDEN_BYTE_MARKERS: &[&[u8]] = &[
    b".cargo\\registry",
    b".cargo/registry",
    b".gemini\\antigravity",
    b".gemini/antigravity",
    b"antigravity\\scratch",
    b"antigravity/scratch",
    b"-----begin private key-----",
    b"-----begin openssh private key-----",
    b"h2n5-signing-secret-",
];

const FORBIDDEN_OFFLINE_MARKERS: &[&str] = &[
    "bulochka.gg",
    "api.github.com",
    "github.com/Atatapupu/bulochka-h5",
    "r2.cloudflarestorage.com",
    "/api/bulochka",
    "/api/updates",
    "/api/popups/catalog",
    "/api/windows/bulochka-ask",
    "reqwest",
];

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn find_windows_user_dir_leak(buf: &[u8]) -> Option<String> {
    for suffix in [b":\\users\\" as &[u8], b":/users/"] {
        let pat_len = 1 + suffix.len();
        if buf.len() < pat_len {
            continue;
        }
        for i in 0..=buf.len() - pat_len {
            if buf[i].is_ascii_alphabetic() && &buf[i + 1..i + pat_len] == suffix {
                let end = (i + 48).min(buf.len());
                return Some(String::from_utf8_lossy(&buf[i..end]).into_owned());
            }
        }
    }
    None
}

fn find_unix_home_dir_leak(buf: &[u8]) -> Option<String> {
    for prefix in [b"/users/" as &[u8], b"/home/"] {
        if buf.len() <= prefix.len() + 2 {
            continue;
        }
        for i in 0..=buf.len() - prefix.len() - 2 {
            if &buf[i..i + prefix.len()] != prefix {
                continue;
            }
            // Allow URLs like `https://example.com/users/profile` where `/` follows domain chars.
            if i > 0 {
                let prev = buf[i - 1];
                if !matches!(prev, 0 | b'\n' | b'\r' | b'\t' | b' ' | b'"' | b'\'' | b'=') {
                    continue;
                }
            }
            let rest = &buf[i + prefix.len()..];
            let seg_len = rest
                .iter()
                .take_while(|&&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
                .count();
            if seg_len > 0 && i + prefix.len() + seg_len < buf.len() && rest[seg_len] == b'/' {
                let end = (i + 48).min(buf.len());
                return Some(String::from_utf8_lossy(&buf[i..end]).into_owned());
            }
        }
    }
    None
}

fn scan_lowercased_stream(rel: &str, encoding: &str, buf: &[u8]) -> Result<(), String> {
    if let Some(snippet) = find_windows_user_dir_leak(buf) {
        return Err(format!(
            "AUDIT BLOCKED: host Windows user path ({encoding}) leaked inside '{rel}': {snippet}"
        ));
    }
    if let Some(snippet) = find_unix_home_dir_leak(buf) {
        return Err(format!(
            "AUDIT BLOCKED: host Unix home path ({encoding}) leaked inside '{rel}': {snippet}"
        ));
    }
    for marker in FORBIDDEN_BYTE_MARKERS {
        if contains_subslice(buf, marker) {
            return Err(format!(
                "AUDIT BLOCKED: forbidden marker '{}' ({encoding}) found inside '{rel}'",
                String::from_utf8_lossy(marker)
            ));
        }
    }
    Ok(())
}

fn scan_bytes_for_leaks(rel: &str, bytes: &[u8]) -> Result<(), String> {
    let ascii_low: Vec<u8> = bytes.iter().map(|b| b.to_ascii_lowercase()).collect();
    scan_lowercased_stream(rel, "ascii/utf8", &ascii_low)?;

    // Also scan UTF-16LE strings (both even & odd alignments) inside Windows binaries/scripts.
    for offset in [0usize, 1usize] {
        if bytes.len() <= offset + 1 {
            continue;
        }
        let u16_ascii: Vec<u8> = bytes[offset..]
            .chunks_exact(2)
            .map(|pair| {
                if pair[1] == 0 && pair[0] < 0x80 {
                    pair[0].to_ascii_lowercase()
                } else {
                    0
                }
            })
            .collect();
        scan_lowercased_stream(rel, "utf16le", &u16_ascii)?;
    }

    Ok(())
}

fn collect_dir_recursive(
    root: &Path,
    rel_prefix: &str,
    out: &mut Vec<(String, PathBuf)>,
) -> std::io::Result<()> {
    let mut entries: Vec<PathBuf> = fs::read_dir(root)?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .collect();
    entries.sort();

    for path in entries {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-utf8 filename"))?;
        let rel = if rel_prefix.is_empty() {
            name.to_string()
        } else {
            format!("{rel_prefix}/{name}")
        };
        if path.is_dir() {
            collect_dir_recursive(&path, &rel, out)?;
        } else if path.is_file() {
            out.push((rel, path));
        }
    }
    Ok(())
}

fn scan_lowercased_stream_offline(rel: &str, encoding: &str, buf: &[u8]) -> Result<(), String> {
    for marker in FORBIDDEN_OFFLINE_MARKERS {
        let low = marker.to_ascii_lowercase();
        if contains_subslice(buf, low.as_bytes()) {
            return Err(format!(
                "OFFLINE AIRGAP BLOCKED: forbidden marker '{marker}' ({encoding}) found inside '{rel}'"
            ));
        }
    }
    Ok(())
}

fn scan_bytes_for_offline_leaks(rel: &str, bytes: &[u8]) -> Result<(), String> {
    let ascii_low: Vec<u8> = bytes.iter().map(|b| b.to_ascii_lowercase()).collect();
    scan_lowercased_stream_offline(rel, "ascii/utf8", &ascii_low)?;

    for offset in [0usize, 1usize] {
        if bytes.len() <= offset + 1 {
            continue;
        }
        let u16_ascii: Vec<u8> = bytes[offset..]
            .chunks_exact(2)
            .map(|pair| {
                if pair[1] == 0 && pair[0] < 0x80 {
                    pair[0].to_ascii_lowercase()
                } else {
                    0
                }
            })
            .collect();
        scan_lowercased_stream_offline(rel, "utf16le", &u16_ascii)?;
    }

    Ok(())
}

fn audit_whitelist(entries: &[(String, PathBuf)], offline: bool) -> Result<(), String> {
    for (rel, src) in entries {
        let low_rel = rel.to_ascii_lowercase();
        let low_name = src
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        for bad in FORBIDDEN_PATH_TOKENS {
            if low_rel.contains(bad) || low_name.contains(bad) {
                return Err(format!(
                    "AUDIT BLOCKED: forbidden token '{bad}' matched entry '{rel}' ({})",
                    src.display()
                ));
            }
        }
        let bytes = fs::read(src)
            .map_err(|e| format!("audit read '{}': {e}", src.display()))?;
        scan_bytes_for_leaks(rel, &bytes)?;
        if offline {
            scan_bytes_for_offline_leaks(rel, &bytes)?;
        }
    }
    Ok(())
}

// pd-pack itself is built with GNU even when the launcher is built with MSVC.
// The default must keep the dynamic loader for GNU and legacy installers.
enum WebView2Loader {
    Dll,
    Static,
}

fn desktop_binaries(dist: &Path, loader: WebView2Loader) -> Vec<(String, PathBuf)> {
    let mut names = vec!["Bulochka-h5.exe"];
    if matches!(loader, WebView2Loader::Dll) {
        names.push("WebView2Loader.dll");
    }
    names.push("pokerdesk.dll");
    names
        .into_iter()
        .map(|name| (name.to_owned(), dist.join(name)))
        .collect()
}

fn collect_clean_app_files(
    root: &Path,
    uninstaller: Option<&Path>,
    loader: WebView2Loader,
    offline: bool,
) -> Vec<(String, PathBuf)> {
    let dist = root.join("dist");
    let mut files = desktop_binaries(&dist, loader);
    if let Some(uninst) = uninstaller {
        files.push(("Uninstall Bulochka-h5.exe".to_string(), uninst.to_path_buf()));
    }
    files.push((
        "bindings/python/__init__.py".to_string(),
        root.join("bindings").join("python").join("__init__.py"),
    ));
    files.push((
        "bindings/python/pokerdesk.py".to_string(),
        root.join("bindings").join("python").join("pokerdesk.py"),
    ));
    files.push((
        "docs/AGENT-RESEARCH-AND-STATS-GUIDE.md".to_string(),
        root.join("docs").join("AGENT-RESEARCH-AND-STATS-GUIDE.md"),
    ));
    files.push((
        "LICENSE".to_string(),
        root.join("LICENSE"),
    ));

    let ui_dist = dist.join("ui").join("dist");
    if !ui_dist.join("index.html").is_file() {
        eprintln!("ERROR: built UI missing at {}", ui_dist.display());
        std::process::exit(1);
    }
    collect_dir_recursive(&ui_dist, "ui/dist", &mut files).expect("scan ui/dist");

    for (rel, src) in &files {
        if !src.is_file() {
            eprintln!("ERROR: required whitelisted file missing: {rel} -> {}", src.display());
            std::process::exit(1);
        }
    }

    if let Err(err) = audit_whitelist(&files, offline) {
        eprintln!("{err}");
        std::process::exit(1);
    }

    println!("Clean payload manifest ({} files):", files.len());
    for (rel, src) in &files {
        let len = fs::metadata(src).map(|m| m.len()).unwrap_or(0);
        println!("  - {:48} {:>10} bytes", rel, len);
    }

    files
}

fn fnv1a_64_seeded(seed: u64, data: &[u8]) -> u64 {
    let mut h = seed;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

/// Computes a deterministic RFC-4122-shaped GUID for a staged MSI component.
fn deterministic_msi_guid(rel: &str, offline: bool) -> String {
    let prefix = if offline {
        "bulochka-h5-offline-msi-comp"
    } else {
        "hand2note5-msi-comp"
    };
    let key = format!("{prefix}:{rel}");
    let h1 = fnv1a_64_seeded(0xcbf2_9ce4_8422_2325, key.as_bytes());
    let h2 = fnv1a_64_seeded(0x9e37_79b9_7f4a_7c15, key.as_bytes());
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&h1.to_be_bytes());
    b[8..].copy_from_slice(&h2.to_be_bytes());
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn msi_id(prefix: &str, key: &str) -> String {
    let hash = fnv1a_64_seeded(0xcbf2_9ce4_8422_2325, key.as_bytes()) as u32;
    let mut clean: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(38)
        .collect();
    if clean.is_empty() {
        clean.push_str("item");
    }
    format!("{prefix}_{clean}_{hash:08x}")
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[derive(Default)]
struct MsiDirNode {
    id: String,
    children: BTreeMap<String, MsiDirNode>,
}

fn write_dir_tree_xml(out: &mut String, children: &BTreeMap<String, MsiDirNode>, indent: usize) {
    let pad = " ".repeat(indent);
    for (name, node) in children {
        if node.children.is_empty() {
            let _ = writeln!(
                out,
                "{pad}<Directory Id=\"{}\" Name=\"{}\" />",
                node.id,
                xml_escape(name)
            );
        } else {
            let _ = writeln!(
                out,
                "{pad}<Directory Id=\"{}\" Name=\"{}\">",
                node.id,
                xml_escape(name)
            );
            write_dir_tree_xml(out, &node.children, indent + 2);
            let _ = writeln!(out, "{pad}</Directory>");
        }
    }
}

/// Emits a zero-ICE38/ICE64 declarative WiX v5 fragment for all non-EXE payload files.
fn generate_app_files_wxs(files: &[(String, PathBuf)], wxs_out: &Path, offline: bool) {
    let reg_files_key = if offline {
        "Software\\BulochkaH5Offline\\Files"
    } else {
        "Software\\Hand2Note5\\Files"
    };
    let clean_stale_guid = if offline {
        "D4A8B2E6-9F13-4C57-8B2D-3E7A1F6C9042"
    } else {
        "C8F1A4B2-6D93-5E17-8A4C-91F0B2D3E4A5"
    };
    let cleanup_subdirs_guid = if offline {
        "E7C1F5A9-2B48-4D63-9A0E-5C8B2D4F6173"
    } else {
        "A2C4E6F8-1357-49BD-9ACE-2468ACE01357"
    };
    let mut dir_tree: BTreeMap<String, MsiDirNode> = BTreeMap::new();
    let mut all_dirs: BTreeSet<(usize, String, String)> = BTreeSet::new();

    for (rel, _) in files {
        if rel == "Bulochka-h5.exe" {
            continue;
        }
        if let Some((dir_rel, _)) = rel.rsplit_once('/') {
            let mut cur_map = &mut dir_tree;
            let mut acc = String::new();
            let parts: Vec<&str> = dir_rel.split('/').collect();
            for (depth, seg) in parts.iter().enumerate() {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(seg);
                let id = msi_id("Dir", &acc);
                all_dirs.insert((depth + 1, acc.clone(), id.clone()));
                let entry = cur_map.entry((*seg).to_string()).or_insert_with(|| MsiDirNode {
                    id,
                    children: BTreeMap::new(),
                });
                cur_map = &mut entry.children;
            }
        }
    }

    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Wix xmlns=\"http://wixtoolset.org/schemas/v4/wxs\">\n  <Fragment>\n    <DirectoryRef Id=\"INSTALLFOLDER\">\n",
    );
    write_dir_tree_xml(&mut xml, &dir_tree, 6);
    xml.push_str("    </DirectoryRef>\n\n    <ComponentGroup Id=\"AppPayloadFiles\">\n");

    for (rel, _) in files.iter() {
        if rel == "Bulochka-h5.exe" {
            continue;
        }
        let target_dir = match rel.rsplit_once('/') {
            Some((dir_rel, _)) => msi_id("Dir", dir_rel),
            None => "INSTALLFOLDER".to_string(),
        };
        let comp_id = msi_id("Comp", rel);
        let file_id = msi_id("File", rel);
        let guid = deterministic_msi_guid(rel, offline);
        let win_rel = xml_escape(&rel.replace('/', "\\"));
        let companion_attr = if rel == "WebView2Loader.dll" {
            ""
        } else {
            " CompanionFile=\"Hand2Note5Exe\""
        };
        let _ = writeln!(
            xml,
            "      <Component Id=\"{comp_id}\" Directory=\"{target_dir}\" Guid=\"{guid}\">\n        <File Id=\"{file_id}\" Source=\"$(var.StageDir)\\{win_rel}\" KeyPath=\"no\"{companion_attr} />\n        <RegistryValue Root=\"HKCU\" Key=\"{reg_files_key}\" Name=\"{comp_id}\" Type=\"integer\" Value=\"1\" KeyPath=\"yes\" />\n      </Component>"
        );
    }

    let _ = writeln!(
        xml,
        "      <Component Id=\"CleanStaleOnInstallComponent\" Directory=\"INSTALLFOLDER\" Guid=\"{clean_stale_guid}\" Condition=\"NOT Installed\">"
    );
    if let Some((_, _, assets_dir_id)) = all_dirs.iter().find(|(_, rel, _)| rel == "ui/dist/assets") {
        let _ = writeln!(
            xml,
            "        <RemoveFile Id=\"RmStaleUiAssets\" Directory=\"{assets_dir_id}\" Name=\"*\" On=\"install\" />"
        );
    }
    if !offline {
        xml.push_str(
            "        <RemoveFile Id=\"RmLegacyUninstaller\" Directory=\"INSTALLFOLDER\" Name=\"Uninstall Hand2Note 5.exe\" On=\"install\" />\n        <RemoveFile Id=\"RmLegacyHand2Note5Exe\" Directory=\"INSTALLFOLDER\" Name=\"Hand2Note 5.exe\" On=\"install\" />\n        <RemoveFile Id=\"RmLegacyBulochkaUninstaller\" Directory=\"INSTALLFOLDER\" Name=\"Uninstall Bulochka-h5.exe\" On=\"install\" />\n",
        );
    }
    let _ = writeln!(
        xml,
        "        <RemoveFile Id=\"RmLegacyManifest\" Directory=\"INSTALLFOLDER\" Name=\"install_manifest.txt\" On=\"install\" />\n        <RegistryValue Root=\"HKCU\" Key=\"{reg_files_key}\" Name=\"CleanStaleOnInstall\" Type=\"integer\" Value=\"1\" KeyPath=\"yes\" />\n      </Component>"
    );

    let _ = writeln!(
        xml,
        "      <Component Id=\"CleanupSubdirsComponent\" Directory=\"INSTALLFOLDER\" Guid=\"{cleanup_subdirs_guid}\">"
    );
    for (_, _, dir_id) in all_dirs.iter().rev() {
        let rm_id = format!("Rm_{dir_id}");
        let _ = writeln!(
            xml,
            "        <RemoveFolder Id=\"{rm_id}\" Directory=\"{dir_id}\" On=\"uninstall\" />"
        );
    }
    let _ = writeln!(
        xml,
        "        <RegistryValue Root=\"HKCU\" Key=\"{reg_files_key}\" Name=\"SubdirCleanup\" Type=\"integer\" Value=\"1\" KeyPath=\"yes\" />\n      </Component>\n    </ComponentGroup>\n  </Fragment>\n</Wix>"
    );

    if let Some(parent) = wxs_out.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).expect("create wxs parent directory");
    }
    fs::write(wxs_out, xml).unwrap_or_else(|e| {
        panic!("write wxs '{}': {e}", wxs_out.display());
    });
}

fn run_msi_stage(
    root: &Path,
    stage_dir: &Path,
    ico_out: &Path,
    wxs_out: &Path,
    loader: WebView2Loader,
    offline: bool,
) {
    let files = collect_clean_app_files(root, None, loader, offline);
    if stage_dir.exists() {
        fs::remove_dir_all(stage_dir).expect("remove existing msi_stage directory");
    }
    fs::create_dir_all(stage_dir).expect("create msi_stage directory");

    let mut raw_bytes: u64 = 0;
    for (rel, src) in &files {
        let mut dst = stage_dir.to_path_buf();
        for part in rel.split('/') {
            dst.push(part);
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).expect("create staged parent directory");
        }
        let copied = fs::copy(src, &dst).unwrap_or_else(|e| {
            panic!("copy '{}' -> '{}': {e}", src.display(), dst.display());
        });
        raw_bytes += copied;
    }

    if let Some(parent) = ico_out.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).expect("create ico parent directory");
    }
    fs::write(ico_out, EMBEDDED_ICO).unwrap_or_else(|e| {
        panic!("write icon '{}': {e}", ico_out.display());
    });

    generate_app_files_wxs(&files, wxs_out, offline);
    println!(
        "MSI_STAGE_OK offline={offline} files={} raw_bytes={} wxs={}",
        files.len(),
        raw_bytes,
        wxs_out.display()
    );
}

fn main() {
    const MSI_USAGE: &str =
        "pd-pack --msi-stage <workspace_root> <stage_dir> <ico_out> <wxs_out> [--static-webview2] [--offline]";
    let args: Vec<String> = env::args().collect();
    if args.get(1).map(String::as_str) == Some("--msi-stage") {
        if args.len() < 6 {
            eprintln!("Usage: {MSI_USAGE}");
            std::process::exit(2);
        }
        let mut loader = WebView2Loader::Dll;
        let mut offline = false;
        for flag in &args[6..] {
            match flag.as_str() {
                "--static-webview2" => loader = WebView2Loader::Static,
                "--offline" => offline = true,
                _ => {
                    eprintln!("Unknown flag '{flag}'. Usage: {MSI_USAGE}");
                    std::process::exit(2);
                }
            }
        }
        run_msi_stage(
            Path::new(&args[2]),
            Path::new(&args[3]),
            Path::new(&args[4]),
            Path::new(&args[5]),
            loader,
            offline,
        );
        return;
    }

    if args.len() < 4 {
        eprintln!(
            "Usage:\n  {MSI_USAGE}\n  pd-pack <workspace_root> <uninstaller_exe> <output_payload.pdpk.zst> [zstd_level]"
        );
        std::process::exit(2);
    }

    let root = PathBuf::from(&args[1]);
    let uninstaller = PathBuf::from(&args[2]);
    let output = PathBuf::from(&args[3]);
    let level: i32 = args
        .get(4)
        .and_then(|s| s.parse().ok())
        .unwrap_or(19);

    let files = collect_clean_app_files(&root, Some(&uninstaller), WebView2Loader::Dll, false);

    let (raw_bytes, compressed_bytes) =
        bundle::pack_files(&files, &output, level).expect("pack_files failed");
    let ratio = (compressed_bytes as f64 / raw_bytes.max(1) as f64) * 100.0;
    println!(
        "PACK_OK raw={} bytes ({:.2} MB) -> zstd(L{})={} bytes ({:.2} MB, {:.1}%)",
        raw_bytes,
        raw_bytes as f64 / (1024.0 * 1024.0),
        level,
        compressed_bytes,
        compressed_bytes as f64 / (1024.0 * 1024.0),
        ratio
    );
}

#[cfg(test)]
mod tests {
    use super::{scan_bytes_for_leaks, scan_bytes_for_offline_leaks};

    #[test]
    fn launcher_linkage_selects_only_the_required_desktop_binaries() {
        use super::{desktop_binaries, WebView2Loader};
        let names = |loader| {
            desktop_binaries(std::path::Path::new("dist"), loader)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(WebView2Loader::Dll),
            ["Bulochka-h5.exe", "WebView2Loader.dll", "pokerdesk.dll"]
        );
        assert_eq!(
            names(WebView2Loader::Static),
            ["Bulochka-h5.exe", "pokerdesk.dll"]
        );
    }

    #[test]
    fn detects_windows_user_path_ascii_and_utf16le() {
        let ascii = br"panic at C:\Users\Alice\proj\main.rs:12";
        assert!(scan_bytes_for_leaks("Bulochka-h5.exe", ascii).is_err());

        let wide: Vec<u8> = "D:\\Users\\Bob\\secret.txt"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert!(scan_bytes_for_leaks("Bulochka-h5.exe", &wide).is_err());
        let mut unaligned = vec![0x90u8];
        unaligned.extend_from_slice(&wide);
        assert!(scan_bytes_for_leaks("Bulochka-h5.exe", &unaligned).is_err());
    }

    #[test]
    fn detects_unix_home_cargo_and_signing_secret_markers() {
        assert!(scan_bytes_for_leaks("app.exe", b"\"/Users/dev/src/main.rs\"").is_err());
        assert!(scan_bytes_for_leaks("app.exe", b" /home/runner/work/app/main.rs").is_err());
        assert!(scan_bytes_for_leaks("app.exe", br".cargo\registry\src\crate").is_err());
        let secret = concat!("h2n5-signing-", "secret-v1");
        assert!(scan_bytes_for_leaks("cfg.json", secret.as_bytes()).is_err());
    }

    #[test]
    fn allows_remapped_paths_and_https_urls() {
        let clean = br"/src/crates/pd-server/src/lib.rs /cargo/registry/src/crate C:\Poker\HandHistory https://github.com/Atatapupu/bulochka-h5 https://example.com/users/profile";
        assert!(scan_bytes_for_leaks("Bulochka-h5.exe", clean).is_ok());
    }

    #[test]
    fn generate_app_files_wxs_sets_companion_file_and_cleans_legacy_assets() {
        let tmp = std::env::temp_dir().join(format!("pd_pack_wxs_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let wxs_path = tmp.join("AppFiles.wxs");

        let files = vec![
            ("Bulochka-h5.exe".to_string(), tmp.join("Bulochka-h5.exe")),
            ("WebView2Loader.dll".to_string(), tmp.join("WebView2Loader.dll")),
            ("pokerdesk.dll".to_string(), tmp.join("pokerdesk.dll")),
            ("ui/dist/index.html".to_string(), tmp.join("ui/dist/index.html")),
            (
                "ui/dist/assets/index-XYZ.js".to_string(),
                tmp.join("ui/dist/assets/index-XYZ.js"),
            ),
        ];

        super::generate_app_files_wxs(&files, &wxs_path, false);
        let xml = std::fs::read_to_string(&wxs_path).unwrap();

        let webview_line = xml
            .lines()
            .find(|l| l.contains("WebView2Loader.dll"))
            .expect("WebView2Loader.dll line missing");
        assert!(
            !webview_line.contains("CompanionFile="),
            "versioned WebView2Loader.dll must not set CompanionFile: {webview_line}"
        );

        let index_line = xml
            .lines()
            .find(|l| l.contains("ui\\dist\\index.html"))
            .expect("index.html line missing");
        assert!(
            index_line.contains("CompanionFile=\"Hand2Note5Exe\""),
            "index.html must bind CompanionFile=\"Hand2Note5Exe\": {index_line}"
        );

        let dll_line = xml
            .lines()
            .find(|l| l.contains("Source=\"$(var.StageDir)\\pokerdesk.dll\""))
            .expect("pokerdesk.dll line missing");
        assert!(
            dll_line.contains("CompanionFile=\"Hand2Note5Exe\""),
            "pokerdesk.dll must bind CompanionFile=\"Hand2Note5Exe\": {dll_line}"
        );

        assert!(xml.contains("Id=\"CleanStaleOnInstallComponent\""));
        assert!(xml.contains("Condition=\"NOT Installed\""));
        assert!(xml.contains("<RemoveFile Id=\"RmStaleUiAssets\" Directory=\"Dir_ui_dist_assets_"));
        assert!(xml.contains("Name=\"*\" On=\"install\" />"));
        assert!(xml.contains("<RemoveFile Id=\"RmLegacyUninstaller\" Directory=\"INSTALLFOLDER\" Name=\"Uninstall Hand2Note 5.exe\" On=\"install\" />"));
        assert!(xml.contains("<RemoveFile Id=\"RmLegacyHand2Note5Exe\" Directory=\"INSTALLFOLDER\" Name=\"Hand2Note 5.exe\" On=\"install\" />"));
        assert!(xml.contains("<RemoveFile Id=\"RmLegacyManifest\" Directory=\"INSTALLFOLDER\" Name=\"install_manifest.txt\" On=\"install\" />"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn generate_app_files_wxs_ids_are_order_independent() {
        let tmp = std::env::temp_dir().join(format!("pd_pack_wxs_order_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let wxs_a = tmp.join("a.wxs");
        let wxs_b = tmp.join("b.wxs");

        let files_a = vec![
            ("Bulochka-h5.exe".to_string(), tmp.join("Bulochka-h5.exe")),
            ("pokerdesk.dll".to_string(), tmp.join("pokerdesk.dll")),
            ("ui/dist/index.html".to_string(), tmp.join("ui/dist/index.html")),
        ];
        let files_b = vec![
            ("Bulochka-h5.exe".to_string(), tmp.join("Bulochka-h5.exe")),
            ("ui/dist/assets/chunk-EXTRA.js".to_string(), tmp.join("ui/dist/assets/chunk-EXTRA.js")),
            ("WebView2Loader.dll".to_string(), tmp.join("WebView2Loader.dll")),
            ("pokerdesk.dll".to_string(), tmp.join("pokerdesk.dll")),
            ("ui/dist/index.html".to_string(), tmp.join("ui/dist/index.html")),
        ];

        super::generate_app_files_wxs(&files_a, &wxs_a, false);
        super::generate_app_files_wxs(&files_b, &wxs_b, false);
        let xml_a = std::fs::read_to_string(&wxs_a).unwrap();
        let xml_b = std::fs::read_to_string(&wxs_b).unwrap();

        let line_a = xml_a.lines().find(|l| l.contains("pokerdesk.dll")).unwrap();
        let line_b = xml_b.lines().find(|l| l.contains("pokerdesk.dll")).unwrap();
        assert_eq!(line_a, line_b, "Component/File IDs must depend on relative path only, not slice index");

        let idx_a = xml_a.lines().find(|l| l.contains("ui\\dist\\index.html")).unwrap();
        let idx_b = xml_b.lines().find(|l| l.contains("ui\\dist\\index.html")).unwrap();
        assert_eq!(idx_a, idx_b);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn offline_airgap_scan_blocks_cloud_markers_ascii_and_utf16le() {
        assert!(scan_bytes_for_offline_leaks("bundle.js", b"fetch('/api/bulochka/status')").is_err());
        assert!(scan_bytes_for_offline_leaks("bundle.js", b"https://Bulochka.GG/account").is_err());
        assert!(scan_bytes_for_offline_leaks("bundle.js", b"/api/popups/catalog").is_err());
        assert!(scan_bytes_for_offline_leaks("bundle.js", b"/api/updates/check").is_err());
        let wide: Vec<u8> = "https://api.github.com/repos"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert!(scan_bytes_for_offline_leaks("Bulochka-h5.exe", &wide).is_err());
        assert!(scan_bytes_for_offline_leaks("bundle.js", b"local sqlite analytics /api/stats/catalog").is_ok());
    }

    #[test]
    fn offline_wxs_uses_distinct_guids_and_registry_key() {
        let tmp = std::env::temp_dir().join(format!("pd_pack_wxs_offline_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let wxs_std = tmp.join("std.wxs");
        let wxs_off = tmp.join("off.wxs");
        let files = vec![
            ("Bulochka-h5.exe".to_string(), tmp.join("Bulochka-h5.exe")),
            ("pokerdesk.dll".to_string(), tmp.join("pokerdesk.dll")),
            ("ui/dist/index.html".to_string(), tmp.join("ui/dist/index.html")),
        ];
        super::generate_app_files_wxs(&files, &wxs_std, false);
        super::generate_app_files_wxs(&files, &wxs_off, true);
        let std_xml = std::fs::read_to_string(&wxs_std).unwrap();
        let off_xml = std::fs::read_to_string(&wxs_off).unwrap();
        assert!(off_xml.contains(r"Software\BulochkaH5Offline\Files"));
        assert!(!off_xml.contains(r"Software\Hand2Note5\Files"));
        assert!(!off_xml.contains("Hand2Note 5.exe"));
        let std_dll = std_xml.lines().find(|l| l.contains("Id=\"Comp_pokerdesk_dll_")).unwrap();
        let off_dll = off_xml.lines().find(|l| l.contains("Id=\"Comp_pokerdesk_dll_")).unwrap();
        assert_ne!(std_dll, off_dll, "offline component GUID must differ from standard MSI");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
