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

        let target_path = dest_dir.join(&rel_clean);
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)?;
        }

        // Write to a sibling temporary file first, then atomically replace target so an
        // interrupted extraction (AV lock / disk full / power loss) never corrupts an existing binary.
        let tmp_name = format!(
            ".{}.h2n5tmp",
            target_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file")
        );
        let tmp_path = target_path.with_file_name(tmp_name);
        let write_res: io::Result<()> = (|| {
            let mut out_file = BufWriter::new(File::create(&tmp_path)?);
            while remaining > 0 {
                let chunk = (remaining as usize).min(copy_buf.len());
                decoder.read_exact(&mut copy_buf[..chunk])?;
                out_file.write_all(&copy_buf[..chunk])?;
                remaining -= chunk as u64;
                written_total += chunk as u64;
            }
            out_file.flush()?;
            out_file.into_inner().map_err(|e| e.into_error())?.sync_data()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(rename_err) = fs::rename(&tmp_path, &target_path) {
            // Windows `rename` can fail briefly if target exists and AV scans the temp file;
            // retry cleanly after removing old target.
            let _ = fs::remove_file(&target_path);
            if let Err(retry_err) = fs::rename(&tmp_path, &target_path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(io::Error::new(
                    retry_err.kind(),
                    format!("replace {}: {rename_err} / {retry_err}", target_path.display()),
                ));
            }
        }
        extracted_files.push(rel_str);
        on_progress(
            extracted_files.last().map(|s| s.as_str()).unwrap_or(""),
            written_total,
            total_expected,
        );
    }

    // Drain trailing EOF so Zstd validates the 4-byte XXH64 content checksum!
    let mut trailing = [0u8; 1];
    let extra = decoder.read(&mut trailing)?;
    if extra != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected trailing bytes in installer payload",
        ));
    }

    Ok(ExtractSummary {
        files: extracted_files,
        total_bytes: written_total,
    })
}
