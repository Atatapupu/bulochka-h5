//! Bulochka-h5 launcher version, import library, and Windows resources.

include!("src/icon_gen.rs");

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/icon_gen.rs");
    println!("cargo:rerun-if-changed=../../VERSION");
    println!("cargo:rerun-if-changed=pokerdesk.def");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_OFFLINE");
    let is_offline = env::var_os("CARGO_FEATURE_OFFLINE").is_some();

    // The DLL handshake, CLI, manifest and Explorer must all see the same version.
    let app_ver = include_str!("../../VERSION").trim();
    let [maj, min, pat]: [u16; 3] = app_ver
        .split('.')
        .map(|s| s.parse().expect("invalid VERSION component"))
        .collect::<Vec<_>>()
        .try_into()
        .expect("VERSION must be major.minor.patch");
    println!("cargo:rustc-env=H2N5_APP_VERSION={app_ver}");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let msvc = target_env == "msvc";

    // Reserve an 8 MiB main-thread stack on Windows (default is 1–2 MiB) for deep archive/UI work.
    if msvc {
        println!("cargo:rustc-link-arg-bin=Bulochka-h5=/STACK:8388608");
    } else {
        println!("cargo:rustc-link-arg-bin=Bulochka-h5=-Wl,--stack,8388608");
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR set by cargo"));
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let def_path = manifest_dir.join("pokerdesk.def");

    // Link pokerdesk.dll via a normal PE import library instead of runtime LoadLibraryExW/GetProcAddress.
    if msvc {
        let lib_out = out_dir.join("pokerdesk.lib");
        let st = Command::new("lib.exe")
            .args([
                "/nologo",
                "/machine:x64",
                &format!("/def:{}", def_path.display()),
                &format!("/out:{}", lib_out.display()),
            ])
            .status()
            .expect("invoke lib.exe for pokerdesk.def");
        assert!(st.success(), "lib.exe failed with {st}");
    } else {
        let lib_out = out_dir.join("libpokerdesk.dll.a");
        let st = Command::new("dlltool")
            .args([
                "-d",
                &def_path.to_string_lossy(),
                "-l",
                &lib_out.to_string_lossy(),
            ])
            .status()
            .expect("invoke dlltool for pokerdesk.def");
        assert!(st.success(), "dlltool failed with {st}");
    }
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=dylib=pokerdesk");

    let ico_path = out_dir.join("hand2note5.ico");
    let rc_path = out_dir.join("hand2note5.rc");

    let ico_bytes = build_ico(&[16, 32, 48, 64, 128]);
    fs::write(&ico_path, ico_bytes).expect("write hand2note5.ico");

    // On MSVC and on GNU toolchains without default-manifest.o (such as GitHub Actions windows-latest),
    // embed our full application manifest. Local WinLibs GNU already links default-manifest.o, so
    // adding resource 1 24 there triggers `.rsrc merge failure: multiple non-default manifests`.
    let gnu_has_default_manifest = !msvc
        && Command::new("gcc")
            .arg("-print-file-name=default-manifest.o")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| PathBuf::from(s.trim()).is_file())
            .unwrap_or(false);
    let embed_manifest = msvc || !gnu_has_default_manifest;
    let (manifest_name, product_name, internal_name, file_desc) = if is_offline {
        (
            "Bulochka.h5.Offline",
            "Bulochka-h5 Offline",
            "Bulochka-h5-Offline",
            "Bulochka-h5 Offline - Air-Gapped Local Poker Analytics",
        )
    } else {
        (
            "Bulochka.h5",
            "Bulochka-h5",
            "Bulochka-h5",
            "Bulochka-h5 - Local Offline Poker Analytics",
        )
    };
    let manifest_rc_line = if embed_manifest {
        let manifest = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="{manifest_name}" version="{app_ver}.0" processorArchitecture="*"/>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>
"#
        );
        fs::write(out_dir.join("app.manifest"), manifest).expect("write app.manifest");
        "1 24 \"app.manifest\"\n"
    } else {
        ""
    };

    let rc_text = format!(
        r#"1 ICON "hand2note5.ico"
{manifest_rc_line}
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
            VALUE "FileDescription",  "{file_desc}"
            VALUE "FileVersion",      "{app_ver}.0"
            VALUE "InternalName",     "{internal_name}"
            VALUE "OriginalFilename", "Bulochka-h5.exe"
            VALUE "ProductName",      "{product_name}"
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

    let (compiler, args, resource): (_, &[&str], _) = if msvc {
        (
            "rc.exe".into(),
            &["/nologo", "/fo", "hand2note5.res", "hand2note5.rc"],
            "hand2note5.res",
        )
    } else {
        println!("cargo:rerun-if-env-changed=WINDRES");
        (
            env::var_os("WINDRES").unwrap_or_else(|| "windres".into()),
            &["-O", "coff", "-i", "hand2note5.rc", "-o", "hand2note5_res.o"],
            "hand2note5_res.o",
        )
    };
    let status = Command::new(&compiler)
        .current_dir(&out_dir)
        .args(args)
        .status();
    let failure = match status {
        Ok(s) if s.success() => {
            if msvc {
                // Resource 1 already contains the full application manifest.
                println!("cargo:rustc-link-arg-bin=Bulochka-h5=/MANIFEST:NO");
            }
            println!(
                "cargo:rustc-link-arg-bin=Bulochka-h5={}",
                out_dir.join(resource).display()
            );
            return;
        }
        Ok(s) => format!("{compiler:?} exited with {s}"),
        Err(e) => format!("{compiler:?} unavailable ({e})"),
    };
    if env::var("PROFILE").as_deref() == Ok("release") {
        panic!("{failure}: Bulochka-h5.exe requires its icon, version and manifest");
    }
    println!("cargo:warning={failure}: skipping Windows resources");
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
