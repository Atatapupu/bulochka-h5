//! Build script for `Hand2Note 5.exe`:
//! On Windows, generates a multi-resolution `.ico` (16, 32, 48, 64, 128) and `VERSIONINFO`
//! metadata (`ProductName = "Hand2Note 5"`), compiles them with `windres` into a COFF resource
//! object, and links it directly into the binary so Windows Explorer, Taskbar, and Task Manager
//! display the native Hand2Note 5 icon and product metadata.

include!("src/icon_gen.rs");

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn read_app_version() -> (String, u16, u16, u16) {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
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
    println!("cargo:rerun-if-changed=src/icon_gen.rs");

    let (app_ver, maj, min, pat) = read_app_version();
    println!("cargo:rustc-env=H2N5_APP_VERSION={app_ver}");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    // Reserve an 8 MiB main-thread stack on Windows (default is 1–2 MiB) for deep archive/UI work.
    if target_env == "msvc" {
        println!("cargo:rustc-link-arg-bin=Bulochka-h5=/STACK:8388608");
    } else {
        println!("cargo:rustc-link-arg-bin=Bulochka-h5=-Wl,--stack,8388608");
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR set by cargo"));
    let ico_path = out_dir.join("hand2note5.ico");
    let rc_path = out_dir.join("hand2note5.rc");
    let res_path = out_dir.join("hand2note5_res.o");

    let ico_bytes = build_ico(&[16, 32, 48, 64, 128]);
    fs::write(&ico_path, ico_bytes).expect("write hand2note5.ico");

    // Embed icon + Windows VERSIONINFO (avoid duplicate manifest which ld/CRT already provides).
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
            VALUE "FileDescription",  "Bulochka-h5 - Local Offline Poker Analytics"
            VALUE "FileVersion",      "{app_ver}.0"
            VALUE "InternalName",     "Bulochka-h5"
            VALUE "OriginalFilename", "Bulochka-h5.exe"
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
    fs::write(&rc_path, rc_text).expect("write hand2note5.rc");

    let is_release = env::var("PROFILE").as_deref() == Ok("release");
    if target_env == "msvc" {
        let msvc_res_path = out_dir.join("hand2note5.res");
        let status = Command::new("rc.exe")
            .current_dir(&out_dir)
            .args(["/nologo", "/fo", "hand2note5.res", "hand2note5.rc"])
            .status();
        match status {
            Ok(s) if s.success() => {
                println!(
                    "cargo:rustc-link-arg-bin=Bulochka-h5={}",
                    msvc_res_path.display()
                );
            }
            Ok(s) if is_release => {
                panic!("rc.exe failed with {s} in release build — cannot ship icon-less/versionless Bulochka-h5.exe");
            }
            Err(e) if is_release => {
                panic!("rc.exe unavailable ({e}) in release build — ensure Windows SDK rc.exe is in PATH");
            }
            Ok(s) => {
                println!(
                    "cargo:warning=rc.exe exited with {s}; skipping embedded PE icon/versioninfo"
                );
            }
            Err(e) => {
                println!(
                    "cargo:warning=rc.exe not available ({e}); skipping embedded PE icon/versioninfo"
                );
            }
        }
    } else {
        let status = Command::new("windres")
            .current_dir(&out_dir)
            .args(["-O", "coff", "-i", "hand2note5.rc", "-o", "hand2note5_res.o"])
            .status();
        match status {
            Ok(s) if s.success() => {
                println!("cargo:rustc-link-arg-bin=Bulochka-h5={}", res_path.display());
            }
            Ok(s) if is_release => {
                panic!("windres failed with {s} in release build — cannot ship icon-less/versionless Bulochka-h5.exe");
            }
            Err(e) if is_release => {
                panic!("windres unavailable ({e}) in release build — ensure MinGW windres is in PATH");
            }
            Ok(s) => {
                println!(
                    "cargo:warning=windres exited with {s}; skipping embedded PE icon/versioninfo"
                );
            }
            Err(e) => {
                println!(
                    "cargo:warning=windres not available ({e}); skipping embedded PE icon/versioninfo"
                );
            }
        }
    }
}

/// Encodes multiple RGBA square icon images as a standard Windows `.ico` file (32bpp DIBs).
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

    // ICONDIR
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (ICO)
    out.extend_from_slice(&count.to_le_bytes());

    // ICONDIRENTRY table
    let mut offset = header_len as u32;
    for (sz, dib) in &dibs {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        out.push(dim); // width
        out.push(dim); // height
        out.push(0); // color count
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bit count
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

    // BITMAPINFOHEADER (40 bytes)
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(size as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&((xor_bytes + and_bytes) as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    // Bottom-up BGRA pixel array
    for y in (0..h).rev() {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            dib.push(rgba[idx + 2]); // B
            dib.push(rgba[idx + 1]); // G
            dib.push(rgba[idx]); // R
            dib.push(rgba[idx + 3]); // A
        }
    }

    // AND mask (all zero -> alpha channel controls transparency)
    dib.resize(40 + xor_bytes + and_bytes, 0u8);
    dib
}
