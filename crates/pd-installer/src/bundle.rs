//! Compact deterministic solid Zstd bundle format (`H2N5PK01`) shared by `pd-pack` and `Hand2Note5Setup`.
//!
//! Format before Zstd compression:
//! - Magic: `[u8; 8] = *b"H2N5PK01"`
//! - `file_count: u32` (little-endian)
//! - `total_uncompressed_bytes: u64` (little-endian)
//! - Repeated `file_count` times:
//!   - `rel_path_len: u32` (LE)
//!   - `rel_path_utf8: [u8; rel_path_len]` (strictly forward-slashed relative path, no `..`)
//!   - `data_len: u64` (LE)
//!   - `data: [u8; data_len]`

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};

pub const MAGIC: &[u8; 8] = b"H2N5PK01";
pub const ZSTD_WINDOW_LOG: u32 = 27; // 128 MiB LDM window deduplicates shared code across Rust bins

/// Validates that a bundle entry path is strictly relative and free of traversal components.
pub fn sanitize_rel_path(raw: &str) -> io::Result<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "empty/nul archive path"));
    }
    let normalized = raw.replace('\\', "/");
    let p = Path::new(&normalized);
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsafe archive path component in '{raw}'"),
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "empty sanitized path"));
    }
    Ok(clean)
}

#[allow(dead_code)]
pub fn pack_files(entries: &[(String, PathBuf)], out_path: &Path, level: i32) -> io::Result<(u64, u64)> {
    let mut total_raw: u64 = 0;
    for (rel, src) in entries {
        let _ = sanitize_rel_path(rel)?;
        let meta = fs::metadata(src)?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a regular file: {}", src.display()),
            ));
        }
        total_raw += meta.len();
    }

    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let out_file = File::create(out_path)?;
    let mut encoder = zstd::stream::write::Encoder::new(BufWriter::new(out_file), level)?;
    encoder.include_checksum(true)?;
    let _ = encoder.long_distance_matching(true);
    let _ = encoder.window_log(ZSTD_WINDOW_LOG);

    encoder.write_all(MAGIC)?;
    encoder.write_all(&(entries.len() as u32).to_le_bytes())?;
    encoder.write_all(&total_raw.to_le_bytes())?;

    let mut buf = vec![0u8; 256 * 1024];
    for (rel, src) in entries {
        let rel_bytes = rel.as_bytes();
        let file_len = fs::metadata(src)?.len();
        encoder.write_all(&(rel_bytes.len() as u32).to_le_bytes())?;
        encoder.write_all(rel_bytes)?;
        encoder.write_all(&file_len.to_le_bytes())?;

        let mut reader = BufReader::new(File::open(src)?);
        let mut copied: u64 = 0;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            encoder.write_all(&buf[..n])?;
            copied += n as u64;
        }
        if copied != file_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("size changed while packing {}", src.display()),
            ));
        }
    }

    let inner = encoder.finish()?;
    inner.into_inner()?.sync_all()?;
    let compressed_len = fs::metadata(out_path)?.len();
    Ok((total_raw, compressed_len))
}

#[allow(dead_code)]
pub fn peek_payload_uncompressed_bytes(compressed: &[u8]) -> Option<u64> {
    if compressed.is_empty() {
        return None;
    }
    let mut decoder = zstd::stream::read::Decoder::new(Cursor::new(compressed)).ok()?;
    let _ = decoder.window_log_max(ZSTD_WINDOW_LOG);
    let mut magic = [0u8; 8];
    decoder.read_exact(&mut magic).ok()?;
    if &magic != MAGIC {
        return None;
    }
    let mut u32_buf = [0u8; 4];
    let mut u64_buf = [0u8; 8];
    decoder.read_exact(&mut u32_buf).ok()?;
    decoder.read_exact(&mut u64_buf).ok()?;
    Some(u64::from_le_bytes(u64_buf))
}

#[allow(dead_code)]
pub struct ExtractSummary {
    pub files: Vec<String>,
    pub total_bytes: u64,
}

#[allow(dead_code)]
pub fn replace_file_atomic(tmp_path: &Path, target_path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(
                lp_existing_file_name: *const u16,
                lp_new_file_name: *const u16,
                dw_flags: u32,
            ) -> i32;
        }
        let src_w: Vec<u16> = tmp_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_w: Vec<u16> = target_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp_path, target_path)
    }
}

struct StageCleanupGuard(PathBuf);

impl Drop for StageCleanupGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[allow(dead_code)]
pub fn extract_payload<F>(
    compressed: &[u8],
    dest_dir: &Path,
    mut on_progress: F,
) -> io::Result<ExtractSummary>
where
    F: FnMut(&str, u64, u64),
{
    if compressed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "installer payload is empty (rebuild after running pd-pack)",
        ));
    }

    let mut decoder = zstd::stream::read::Decoder::new(Cursor::new(compressed))?;
    let _ = decoder.window_log_max(ZSTD_WINDOW_LOG);

    let mut magic = [0u8; 8];
    decoder.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "corrupted installer payload header",
        ));
    }

    let mut u32_buf = [0u8; 4];
    let mut u64_buf = [0u8; 8];
    decoder.read_exact(&mut u32_buf)?;
    let file_count = u32::from_le_bytes(u32_buf) as usize;
    decoder.read_exact(&mut u64_buf)?;
    let total_expected = u64::from_le_bytes(u64_buf).max(1);

    fs::create_dir_all(dest_dir)?;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let staging_dir = dest_dir.join(format!(".h2n5_stage_{}_{stamp}", std::process::id()));
    fs::create_dir_all(&staging_dir)?;
    let _stage_guard = StageCleanupGuard(staging_dir.clone());

    let mut staged_entries: Vec<(String, PathBuf, PathBuf)> = Vec::with_capacity(file_count);
    let mut extracted_files = Vec::with_capacity(file_count);
    let mut written_total: u64 = 0;
    let mut copy_buf = vec![0u8; 128 * 1024];

    for _ in 0..file_count {
        decoder.read_exact(&mut u32_buf)?;
        let path_len = u32::from_le_bytes(u32_buf) as usize;
        if path_len == 0 || path_len > 4096 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid path length"));
        }
        let mut path_bytes = vec![0u8; path_len];
        decoder.read_exact(&mut path_bytes)?;
        let rel_str = String::from_utf8(path_bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-utf8 archive path"))?;
        let rel_clean = sanitize_rel_path(&rel_str)?;

        decoder.read_exact(&mut u64_buf)?;
        let mut remaining = u64::from_le_bytes(u64_buf);

        on_progress(&rel_str, written_total, total_expected);

        let staged_path = staging_dir.join(&rel_clean);
        if let Some(parent) = staged_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out_file = BufWriter::new(File::create(&staged_path)?);
        while remaining > 0 {
            let chunk = (remaining as usize).min(copy_buf.len());
            decoder.read_exact(&mut copy_buf[..chunk])?;
            out_file.write_all(&copy_buf[..chunk])?;
            remaining -= chunk as u64;
            written_total += chunk as u64;
        }
        out_file.flush()?;
        out_file.into_inner().map_err(|e| e.into_error())?.sync_data()?;

        let target_path = dest_dir.join(&rel_clean);
        staged_entries.push((rel_str.clone(), staged_path, target_path));
        extracted_files.push(rel_str);
        on_progress(
            extracted_files.last().map(|s| s.as_str()).unwrap_or(""),
            written_total,
            total_expected,
        );
    }

    // Drain trailing EOF BEFORE touching any file in dest_dir so Zstd validates
    // the 4-byte XXH64 content checksum across the entire solid archive first.
    let mut trailing = [0u8; 1];
    let extra = decoder.read(&mut trailing)?;
    if extra != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected trailing bytes in installer payload",
        ));
    }

    for (_rel, staged_path, target_path) in staged_entries {
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)?;
        }
        replace_file_atomic(&staged_path, &target_path).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("replace {}: {e}", target_path.display()),
            )
        })?;
    }

    Ok(ExtractSummary {
        files: extracted_files,
        total_bytes: written_total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p1_17_corrupt_checksum_leaves_existing_files_untouched() {
        let base = std::env::temp_dir().join(format!("pd_inst_bundle_{}", std::process::id()));
        let src_dir = base.join("src");
        let dst_dir = base.join("dst");
        let pack_path = base.join("payload.pk");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        let new_bytes = b"new-binary-content-v2";
        fs::write(src_dir.join("Bulochka-h5.exe"), new_bytes).unwrap();
        pack_files(
            &[("Bulochka-h5.exe".to_string(), src_dir.join("Bulochka-h5.exe"))],
            &pack_path,
            3,
        )
        .unwrap();

        let existing_bytes = b"existing-working-v1";
        fs::write(dst_dir.join("Bulochka-h5.exe"), existing_bytes).unwrap();

        // Corrupt last byte (part of Zstd 4-byte XXH64 content checksum)
        let mut corrupt = fs::read(&pack_path).unwrap();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xFF;

        let err = extract_payload(&corrupt, &dst_dir, |_, _, _| {});
        assert!(err.is_err(), "corrupted Zstd checksum must fail extraction");
        assert_eq!(
            fs::read(dst_dir.join("Bulochka-h5.exe")).unwrap(),
            existing_bytes,
            "existing target file must stay byte-for-byte untouched on payload checksum failure"
        );

        let valid = fs::read(&pack_path).unwrap();
        let ok = extract_payload(&valid, &dst_dir, |_, _, _| {}).unwrap();
        assert_eq!(ok.files, vec!["Bulochka-h5.exe".to_string()]);
        assert_eq!(fs::read(dst_dir.join("Bulochka-h5.exe")).unwrap(), new_bytes);

        let _ = fs::remove_dir_all(&base);
    }
}
