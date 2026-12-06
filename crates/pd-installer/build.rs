//! Build script for `pd-installer`:
//! 1. Generates multi-resolution gold spade-5 `.ico` (reusing `pd-desktop`'s `icon_gen.rs`).
//! 2. Compiles Windows PE resources (`ICON` + `VERSIONINFO` + Common Controls v6 `asInvoker` manifest)
//!    via `windres` for both `Hand2Note5Setup` and `UninstallHand2Note5`.
//! 3. Exposes `H2N5_PAYLOAD_PATH` pointing to `payload.pdpk.zst` (or an empty placeholder during
//!    the initial build of `pd-pack` & `UninstallHand2Note5`).

include!("../pd-desktop/src/icon_gen.rs");

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn read_app_version(manifest_dir: &PathBuf) -> (String, u16, u16, u16) {
    let version_file = manifest_dir.join("..").join("..").join("VERSION");
    println!("cargo:rerun-if-changed={}", version_file.display());
    let ver = fs::read_to_string(&version_file)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let mut parts = ver.split('.').map(|p| p.parse::<u16>().unwrap_or(0));
    let maj = parts.next().unwrap_or(5);
    let min = parts.next().unwrap_or(0);
    let pat = parts.next().unwrap_or(0);
    (ver, maj, min, pat)
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../pd-desktop/src/icon_gen.rs");
    println!("cargo:rerun-if-changed=payload.pdpk.zst");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));

    let (app_ver, maj, min, pat) = read_app_version(&manifest_dir);
    println!("cargo:rustc-env=H2N5_APP_VERSION={app_ver}");

    // Expose payload path for `include_bytes!(env!("H2N5_PAYLOAD_PATH"))` inside `setup.rs`
    let real_payload = manifest_dir.join("payload.pdpk.zst");
    let payload_path = if real_payload.is_file() {
        real_payload
    } else {
        let placeholder = out_dir.join("empty_payload.bin");
        fs::write(&placeholder, b"").expect("write empty placeholder");
        placeholder
    };
    println!("cargo:rustc-env=H2N5_PAYLOAD_PATH={}", payload_path.display());

    let ico_path = out_dir.join("hand2note5.ico");
    fs::write(&ico_path, build_ico(&[16, 32, 48, 64, 128])).expect("write hand2note5.ico");
    println!("cargo:rustc-env=H2N5_ICON_PATH={}", ico_path.display());

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let setup_filename = format!("Bulochka-h5-Setup-{app_ver}.exe");
    // Embed icon + VERSIONINFO (avoid duplicate manifest which MinGW CRT already provides).
    compile_rc(
        &out_dir,
        "setup",
        "Hand2Note5Setup",
        "Bulochka-h5 Setup",
        &setup_filename,
        &app_ver,
        (maj, min, pat),
    );
    compile_rc(
        &out_dir,
        "uninstall",
        "UninstallHand2Note5",
        "Bulochka-h5 Uninstaller",
        "Uninstall Bulochka-h5.exe",
        &app_ver,
        (maj, min, pat),
    );
}

fn compile_rc(
    out_dir: &PathBuf,
    stem: &str,
    bin_name: &str,
    desc: &str,
    orig_filename: &str,
    app_ver: &str,
    (maj, min, pat): (u16, u16, u16),
) {
    let rc_name = format!("{stem}.rc");
    let res_name = format!("{stem}_res.o");
    let rc_text = format!(
        r#"1 ICON "hand2note5.ico"

1 VERSIONINFO
FILEVERSION     {maj},{min},{pat},0
PRODUCTVERSION  {maj},{min},{pat},0
FILEFLAGSMASK   0x3fL
FILEFLAGS       0x0L
FILEOS          0x40004L
FILETYPE        0x1L
FILESUBTYPE     0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName",      "Bulochka-h5"
            VALUE "FileDescription",  "{desc}"
            VALUE "FileVersion",      "{app_ver}.0"
            VALUE "InternalName",     "{bin_name}"
            VALUE "OriginalFilename", "{orig_filename}"
            VALUE "ProductName",      "Bulochka-h5"
            VALUE "ProductVersion",   "{app_ver}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
    );
    fs::write(out_dir.join(&rc_name), rc_text).expect("write rc");
    let status = Command::new("windres")
        .current_dir(out_dir)
        .args(["-O", "coff", "-i", &rc_name, "-o", &res_name])
        .status();
    let is_release = env::var("PROFILE").as_deref() == Ok("release");
    match status {
        Ok(s) if s.success() => {
            println!(
                "cargo:rustc-link-arg-bin={bin_name}={}",
                out_dir.join(&res_name).display()
            );
        }
        Ok(s) if is_release => {
            panic!("windres for {bin_name} exited with {s} in release build");
        }
        Err(e) if is_release => {
            panic!("windres unavailable for {bin_name} ({e}) in release build");
        }
        Ok(s) => {
            println!("cargo:warning=windres for {bin_name} exited with {s}");
        }
        Err(e) => {
            println!("cargo:warning=windres unavailable for {bin_name}: {e}");
        }
    }
}

fn build_ico(sizes: &[u32]) -> Vec<u8> {
    let mut dibs: Vec<(u32, Vec<u8>)> = Vec::with_capacity(sizes.len());
    for &sz in sizes {
        let rgba = render_pokerdesk_icon_rgba(sz);
        dibs.push((sz, encode_ico_dib(sz, &rgba)));
    }
    let count = dibs.len() as u16;
    let header_len = 6usize + 16usize * dibs.len();
    let total_len = header_len + dibs.iter().map(|(_, d)| d.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total_len);

    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = header_len as u32;
    for (sz, dib) in &dibs {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        out.push(dim);
        out.push(dim);
        out.push(0);
        out.push(0);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += dib.len() as u32;
    }
    for (_, dib) in dibs {
        out.extend_from_slice(&dib);
    }
    out
}

fn encode_ico_dib(size: u32, rgba: &[u8]) -> Vec<u8> {
    let w = size as usize;
    let h = size as usize;
    let xor_bytes = w * h * 4;
    let and_stride = ((w + 31) / 32) * 4;
    let and_bytes = and_stride * h;
    let mut dib = Vec::with_capacity(40 + xor_bytes + and_bytes);

    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&(size as i32).to_le_bytes());
    dib.extend_from_slice(&((size * 2) as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&((xor_bytes + and_bytes) as u32).to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());

    for y in (0..h).rev() {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            dib.push(rgba[idx + 2]);
            dib.push(rgba[idx + 1]);
            dib.push(rgba[idx]);
            dib.push(rgba[idx + 3]);
        }
    }
    dib.resize(40 + xor_bytes + and_bytes, 0u8);
    dib
}
