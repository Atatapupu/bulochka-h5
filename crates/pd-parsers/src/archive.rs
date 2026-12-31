//! Streaming archive reader and universal hand splitter across all 10+ poker room formats.
//!
//! Supports `.txt`, `.xml`, `.hh`, `.log`, `.gz`, and `.zip` (including nested `.zip` archives),
//! auto-detecting UTF-8 / UTF-8 BOM / UTF-16LE / UTF-16BE / Windows-1252 and normalizing
//! `\r\n` / `\r` to `\n` without loading huge files into RAM.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufReader, Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

use crate::tournament_meta::{
    parse_gg_summary_block, parse_ipoker_xml_tournament_summary, parse_ots_summary,
    parse_pt4_summary_block, ParsedTournamentSummary,
};
use encoding_rs::{Encoding, UTF_16BE, UTF_16LE, UTF_8, WINDOWS_1252};
use flate2::read::MultiGzDecoder;
use memchr::{memchr, memmem};
use pd_model::{QuarantineReason, RawParsedHand};
use rayon::prelude::*;
use sevenz_rust2::{ArchiveReader as SevenZArchiveReader, EntryDecision, Password as SevenZPassword};
use zip::ZipArchive;

/// Origin metadata for a hand streamed from a file or archive.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceRef {
    pub container_path: PathBuf,
    pub inner_path: Option<String>,
}

impl SourceRef {
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            container_path: path.into(),
            inner_path: None,
        }
    }

    pub fn archive_entry(container: impl Into<PathBuf>, inner: impl Into<String>) -> Self {
        Self {
            container_path: container.into(),
            inner_path: Some(inner.into()),
        }
    }
}

/// Detected text encoding for a byte stream.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum DetectedEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Windows1252,
}

/// Sniff BOM and encoding from the initial bytes of a stream.
/// Returns `(encoding, bom_bytes_to_skip)`.
fn sniff_encoding(sample: &[u8]) -> (DetectedEncoding, usize) {
    if sample.len() >= 3 && sample[0] == 0xEF && sample[1] == 0xBB && sample[2] == 0xBF {
        return (DetectedEncoding::Utf8, 3);
    }
    if sample.len() >= 2 && sample[0] == 0xFF && sample[1] == 0xFE {
        return (DetectedEncoding::Utf16Le, 2);
    }
    if sample.len() >= 2 && sample[0] == 0xFE && sample[1] == 0xFF {
        return (DetectedEncoding::Utf16Be, 2);
    }

    // Heuristic UTF-16 detection without BOM (ASCII-heavy poker hand histories have NUL on odd or even bytes).
    let check_len = sample.len().min(256);
    if check_len >= 4 {
        let mut even_nuls = 0usize;
        let mut odd_nuls = 0usize;
        for (i, &b) in sample[..check_len].iter().enumerate() {
            if b == 0 {
                if i % 2 == 0 {
                    even_nuls += 1;
                } else {
                    odd_nuls += 1;
                }
            }
        }
        let pairs = check_len / 2;
        if odd_nuls * 3 >= pairs && even_nuls * 4 < pairs {
            return (DetectedEncoding::Utf16Le, 0);
        }
        if even_nuls * 3 >= pairs && odd_nuls * 4 < pairs {
            return (DetectedEncoding::Utf16Be, 0);
        }
    }

    // Validate UTF-8 on sample (ignoring an incomplete trailing UTF-8 sequence at the slice boundary).
    if is_valid_utf8_prefix(sample) {
        (DetectedEncoding::Utf8, 0)
    } else {
        (DetectedEncoding::Windows1252, 0)
    }
}

fn is_valid_utf8_prefix(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none(),
    }
}

/// Decode an in-memory byte buffer into UTF-8 with normalized `\n` line endings and no leading BOM.
pub fn decode_text_bytes(bytes: &[u8]) -> String {
    let (enc, skip) = sniff_encoding(bytes);
    let body = &bytes[skip.min(bytes.len())..];
    let raw = match enc {
        DetectedEncoding::Utf8 => match std::str::from_utf8(body) {
            Ok(s) => s.to_owned(),
            Err(_) => {
                // Fallback to Windows-1252 if invalid UTF-8 occurs later in the buffer.
                let (cow, _, _) = WINDOWS_1252.decode(body);
                cow.into_owned()
            }
        },
        DetectedEncoding::Utf16Le => {
            let (cow, _, _) = UTF_16LE.decode(body);
            cow.into_owned()
        }
        DetectedEncoding::Utf16Be => {
            let (cow, _, _) = UTF_16BE.decode(body);
            cow.into_owned()
        }
        DetectedEncoding::Windows1252 => {
            let (cow, _, _) = WINDOWS_1252.decode(body);
            cow.into_owned()
        }
    };
    normalize_newlines_owned(raw)
}

fn normalize_newlines_owned(s: String) -> String {
    let bytes = s.as_bytes();
    if memchr(b'\r', bytes).is_none() && !s.starts_with('\u{FEFF}') {
        return s;
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.trim_start_matches('\u{FEFF}').chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

/// Hard safety cap for a single line in a text/XML hand history stream (128 KiB).
/// Prevents corrupted/binary files without newlines from causing unbounded RAM growth / OOM.
const MAX_SINGLE_LINE_BYTES: usize = 128 * 1024;

/// Hard safety cap for a single buffered hand block (512 KiB).
/// Even the longest 10-max deep MTT / iPoker XML hand is < 15 KiB; capping protects against
/// corrupt files that start with a valid header and then contain megabytes of junk without boundaries.
const MAX_SINGLE_HAND_BYTES: usize = 512 * 1024;

/// Hard safety cap for an iPoker `<general>...</general>` header block (256 KiB).
const MAX_XML_GENERAL_BYTES: usize = 256 * 1024;

/// Hard safety cap for any single decompressed archive entry (default 64 GiB, overridable via
/// `POKERDESK_MAX_ARCHIVE_ENTRY_BYTES`) + anti-zip-bomb expansion ratio.
pub const DEFAULT_MAX_DECOMPRESSED_ENTRY_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_DECOMPRESSION_RATIO: u64 = 256;
const MAX_DECOMPRESSION_RATIO_FLOOR: u64 = 64 * 1024 * 1024;

pub fn max_decompressed_entry_bytes() -> u64 {
    std::env::var("POKERDESK_MAX_ARCHIVE_ENTRY_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_MAX_DECOMPRESSED_ENTRY_BYTES)
}

struct BoundedRead<R: Read> {
    inner: R,
    compressed_hint: u64,
    total_read: u64,
    max_bytes: u64,
}

impl<R: Read> BoundedRead<R> {
    fn new(inner: R, compressed_hint: u64) -> Self {
        Self {
            inner,
            compressed_hint,
            total_read: 0,
            max_bytes: max_decompressed_entry_bytes(),
        }
    }
}

impl<R: Read> Read for BoundedRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.total_read = self.total_read.saturating_add(n as u64);
            if self.total_read > self.max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "decompressed archive entry exceeded {} byte safety limit (override via POKERDESK_MAX_ARCHIVE_ENTRY_BYTES)",
                        self.max_bytes
                    ),
                ));
            }
            if self.compressed_hint > 0
                && self.total_read > MAX_DECOMPRESSION_RATIO_FLOOR
                && self.total_read > self.compressed_hint.saturating_mul(MAX_DECOMPRESSION_RATIO)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "decompressed archive entry exceeded safety expansion ratio limit",
                ));
            }
        }
        Ok(n)
    }
}

fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Wraps a stream and records whether any non-whitespace, non-NUL content beyond BOM bytes was seen.
struct NonWsSniffRead<R> {
    inner: R,
    head: [u8; 4],
    head_len: usize,
    saw_non_ws_after_head: bool,
}

impl<R> NonWsSniffRead<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            head: [0u8; 4],
            head_len: 0,
            saw_non_ws_after_head: false,
        }
    }

    fn saw_meaningful_bytes(&self) -> bool {
        let h = &self.head[..self.head_len];
        let bom_len = if h.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
            || h.starts_with(&[0xFF, 0xFE, 0x00, 0x00])
        {
            4
        } else if h.starts_with(&[0xEF, 0xBB, 0xBF]) {
            3
        } else if h.starts_with(&[0xFF, 0xFE]) || h.starts_with(&[0xFE, 0xFF]) {
            2
        } else {
            0
        };
        self.saw_non_ws_after_head
            || h[bom_len..]
                .iter()
                .any(|&b| !b.is_ascii_whitespace() && b != 0)
    }
}

impl<R: Read> Read for NonWsSniffRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        let mut idx = 0usize;
        if self.head_len < 4 {
            let take = (4 - self.head_len).min(n);
            self.head[self.head_len..self.head_len + take].copy_from_slice(&buf[..take]);
            self.head_len += take;
            idx = take;
        }
        if !self.saw_non_ws_after_head
            && idx < n
            && buf[idx..n].iter().any(|&b| !b.is_ascii_whitespace() && b != 0)
        {
            self.saw_non_ws_after_head = true;
        }
        Ok(n)
    }
}

fn split_sniffed_archive_stream<R: Read, F, FS, FE>(
    inner: R,
    container_path: &Path,
    full_inner: &str,
    on_hand: &mut F,
    on_summary: &mut FS,
    on_entry_err: &mut FE,
) -> io::Result<usize>
where
    F: FnMut(&SourceRef, String),
    FS: FnMut(ParsedTournamentSummary),
    FE: FnMut(&str, &io::Error),
{
    let src_ref = SourceRef::archive_entry(container_path, full_inner.to_owned());
    let mut sniff = NonWsSniffRead::new(inner);
    let mut entry_summaries = 0usize;
    let res = split_hands_and_summaries_stream(
        &mut sniff,
        |h| on_hand(&src_ref, h),
        |s| {
            entry_summaries += 1;
            on_summary(s.with_buyin_from_file_name(full_inner));
        },
    );
    if matches!(res, Ok(0)) && entry_summaries == 0 && sniff.saw_meaningful_bytes() {
        on_entry_err(
            full_inner,
            &io::Error::new(
                io::ErrorKind::InvalidData,
                "unrecognized hand history format in archive entry",
            ),
        );
    }
    res
}

/// Nested `.zip` / `.7z` / `.zip.gz` streams up to 16 MiB decode purely in RAM; larger ones spill
/// automatically to a self-cleaning temp file inside `extract_base_dir` (never causing multi-GB RAM spikes).
const NESTED_ARCHIVE_INMEM_LIMIT: usize = 16 * 1024 * 1024;

/// Streaming line reader supporting UTF-8, UTF-16LE/BE, Windows-1252, and `\r\n`/`\r`/`\n`.
struct StreamingLineReader<R: Read> {
    reader: R,
    raw_buf: Vec<u8>,
    pending_raw: Vec<u8>,
    encoding: Option<DetectedEncoding>,
    decoder: Option<encoding_rs::Decoder>,
    text_buf: String,
    text_pos: usize,
    pending_cr: bool,
    eof: bool,
}

impl<R: Read> StreamingLineReader<R> {
    const CHUNK_SIZE: usize = 64 * 1024;

    fn new(reader: R) -> Self {
        Self {
            reader,
            raw_buf: vec![0u8; Self::CHUNK_SIZE],
            pending_raw: Vec::new(),
            encoding: None,
            decoder: None,
            text_buf: String::with_capacity(Self::CHUNK_SIZE),
            text_pos: 0,
            pending_cr: false,
            eof: false,
        }
    }

    fn init_encoding(&mut self, first_chunk: &[u8]) -> usize {
        let (enc, skip) = sniff_encoding(first_chunk);
        self.encoding = Some(enc);
        let rs_enc: &'static Encoding = match enc {
            DetectedEncoding::Utf8 => UTF_8,
            DetectedEncoding::Utf16Le => UTF_16LE,
            DetectedEncoding::Utf16Be => UTF_16BE,
            DetectedEncoding::Windows1252 => WINDOWS_1252,
        };
        self.decoder = Some(rs_enc.new_decoder_without_bom_handling());
        skip
    }

    fn refill(&mut self) -> io::Result<bool> {
        if self.eof {
            return Ok(false);
        }

        // Compact remaining unread text.
        if self.text_pos > 0 {
            if self.text_pos >= self.text_buf.len() {
                self.text_buf.clear();
            } else {
                self.text_buf.drain(..self.text_pos);
            }
            self.text_pos = 0;
        }

        loop {
            let n = self.reader.read(&mut self.raw_buf)?;
            if n == 0 {
                self.eof = true;
                if !self.pending_raw.is_empty() {
                    let tail = std::mem::take(&mut self.pending_raw);
                    self.decode_slice(&tail, true);
                } else if self.decoder.is_some() {
                    self.decode_slice(&[], true);
                }
                return Ok(self.text_pos < self.text_buf.len());
            }

            if self.encoding.is_none() {
                // Wait until we have at least 4 bytes (or EOF) before sniffing.
                self.pending_raw.extend_from_slice(&self.raw_buf[..n]);
                if self.pending_raw.len() < 4 {
                    continue;
                }
                let data = std::mem::take(&mut self.pending_raw);
                let skip = self.init_encoding(&data);
                let slice = &data[skip..];
                let is_binary_junk = matches!(
                    self.encoding,
                    Some(DetectedEncoding::Utf8 | DetectedEncoding::Windows1252)
                ) && slice.len() >= 256
                    && memchr::memchr_iter(0, slice).nth(15).is_some();
                if is_binary_junk {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "binary data detected inside text stream (NUL bytes)",
                    ));
                }
                self.decode_slice(slice, false);
                return Ok(true);
            }

            let before = self.text_buf.len();
            // Swap `raw_buf` out temporarily to avoid allocating a 64 KiB temporary Vec per refill.
            let raw_buf = std::mem::take(&mut self.raw_buf);
            let is_binary_junk = matches!(
                self.encoding,
                Some(DetectedEncoding::Utf8 | DetectedEncoding::Windows1252)
            ) && n >= 256
                && memchr::memchr_iter(0, &raw_buf[..n]).nth(15).is_some();
            if is_binary_junk {
                self.raw_buf = raw_buf;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "binary data detected inside text stream (NUL bytes)",
                ));
            }
            self.decode_slice(&raw_buf[..n], false);
            self.raw_buf = raw_buf;
            if self.text_buf.len() > before {
                return Ok(true);
            }
        }
    }

    fn decode_slice(&mut self, mut src: &[u8], last: bool) {
        if self.encoding.is_none() {
            if src.is_empty() {
                return;
            }
            let skip = self.init_encoding(src);
            src = &src[skip.min(src.len())..];
        }

        // If stream sniffed as UTF-8 but encounters invalid UTF-8 later, decode that invalid byte via Windows-1252.
        if self.encoding == Some(DetectedEncoding::Utf8) {
            let mut combined;
            let bytes = if !self.pending_raw.is_empty() {
                combined = std::mem::take(&mut self.pending_raw);
                combined.extend_from_slice(src);
                combined.as_slice()
            } else {
                src
            };
            let mut offset = 0usize;
            while offset < bytes.len() {
                match std::str::from_utf8(&bytes[offset..]) {
                    Ok(valid) => {
                        self.push_normalized(valid);
                        offset = bytes.len();
                    }
                    Err(e) => {
                        let valid_up_to = e.valid_up_to();
                        if valid_up_to > 0 {
                            let valid = &bytes[offset..offset + valid_up_to];
                            // SAFETY: validated by `from_utf8`.
                            let s = unsafe { std::str::from_utf8_unchecked(valid) };
                            self.push_normalized(s);
                            offset += valid_up_to;
                        }
                        if let Some(err_len) = e.error_len() {
                            // Decode invalid UTF-8 bytes as Windows-1252 instead of emitting U+FFFD.
                            let bad = &bytes[offset..offset + err_len];
                            let (cow, _, _) = WINDOWS_1252.decode(bad);
                            self.push_normalized(&cow);
                            offset += err_len;
                        } else if !last {
                            self.pending_raw.extend_from_slice(&bytes[offset..]);
                            break;
                        } else {
                            let bad = &bytes[offset..];
                            let (cow, _, _) = WINDOWS_1252.decode(bad);
                            self.push_normalized(&cow);
                            break;
                        }
                    }
                }
            }
            return;
        }

        let Some(mut decoder) = self.decoder.take() else {
            return;
        };
        let mut tmp = String::with_capacity(src.len().saturating_mul(2).max(64));
        let mut read_off = 0usize;
        loop {
            let (res, read, _) = decoder.decode_to_string(&src[read_off..], &mut tmp, last);
            read_off += read;
            if !tmp.is_empty() {
                self.push_normalized(&tmp);
                tmp.clear();
            }
            match res {
                encoding_rs::CoderResult::InputEmpty => break,
                encoding_rs::CoderResult::OutputFull => {
                    tmp.reserve(Self::CHUNK_SIZE);
                }
            }
        }
        self.decoder = Some(decoder);
    }

    fn push_normalized(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        let mut start = 0usize;
        let bytes = s.as_bytes();
        if self.pending_cr {
            self.pending_cr = false;
            if bytes[0] == b'\n' {
                start = 1;
            }
        }
        let mut i = start;
        while i < bytes.len() {
            if let Some(rel) = memchr(b'\r', &bytes[i..]) {
                let cr = i + rel;
                if cr > i {
                    self.text_buf.push_str(&s[i..cr]);
                }
                self.text_buf.push('\n');
                if cr + 1 < bytes.len() {
                    if bytes[cr + 1] == b'\n' {
                        i = cr + 2;
                    } else {
                        i = cr + 1;
                    }
                } else {
                    self.pending_cr = true;
                    i = bytes.len();
                }
            } else {
                self.text_buf.push_str(&s[i..]);
                break;
            }
        }
    }

    fn unread(&self) -> &str {
        &self.text_buf[self.text_pos..]
    }

    /// Consume Open Tournament Summary JSON at the start of the stream. A summary keeps all its
    /// players on one line, which can be longer than `MAX_SINGLE_LINE_BYTES`. Any other stream, and
    /// whatever follows the JSON, stays unread.
    fn take_ots_summaries<FS: FnMut(ParsedTournamentSummary)>(
        &mut self,
        on_summary: &mut FS,
    ) -> io::Result<()> {
        const HEAD_BYTES: usize = 4 * 1024;
        const MAX_SUMMARY_BYTES: usize = 8 * 1024 * 1024;

        loop {
            let unread = self
                .unread()
                .trim_start_matches('\u{FEFF}')
                .as_bytes()
                .trim_ascii_start();
            let head = &unread[..unread.len().min(HEAD_BYTES)];
            // Open Hand History JSON has a `spec_version` too, inside the key `"ohh"`.
            let is_ohh = memmem::find_iter(head, b"\"ohh\"")
                .any(|at| head[at + 5..].trim_ascii_start().starts_with(b":"));
            if is_ohh || head.first().is_some_and(|&b| b != b'{') {
                return Ok(());
            }
            if memmem::find(head, b"\"spec_version\"").is_some() {
                break;
            }
            if self.unread().len() >= HEAD_BYTES || !self.refill()? {
                return Ok(());
            }
        }

        loop {
            while self.unread().len() < MAX_SUMMARY_BYTES && self.refill()? {}
            let json = self.unread().trim_start_matches('\u{FEFF}');
            let start = self.text_buf.len() - json.len();
            let mut consumed = 0;
            let mut objects = serde_json::Deserializer::from_str(json)
                .into_iter::<serde_json::Map<String, serde_json::Value>>();
            while let Some(Ok(object)) = objects.next() {
                consumed = objects.byte_offset();
                if let Some(summary) = parse_ots_summary(&object) {
                    on_summary(summary);
                }
            }
            if consumed == 0 {
                return Ok(());
            }
            self.text_pos = start + consumed;
        }
    }

    /// Borrow a complete line from the decoder buffer. Only copy into scratch
    /// storage when a line crosses a refill or the final newline is absent.
    fn read_line<'a>(&'a mut self, out: &'a mut String) -> io::Result<Option<&'a str>> {
        out.clear();
        loop {
            if self.text_pos < self.text_buf.len() {
                let rem = &self.text_buf.as_bytes()[self.text_pos..];
                if let Some(nl) = memchr::memchr(b'\n', rem) {
                    if out.len().saturating_add(nl) > MAX_SINGLE_LINE_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "line exceeds 128 KiB safety limit (binary or corrupted file)",
                        ));
                    }
                    let line = &self.text_buf[self.text_pos..self.text_pos + nl];
                    self.text_pos += nl + 1;
                    if out.is_empty() {
                        return Ok(Some(line));
                    }
                    out.push_str(line);
                    return Ok(Some(out));
                } else {
                    let avail = self.text_buf.len() - self.text_pos;
                    if out.len().saturating_add(avail) > MAX_SINGLE_LINE_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "line exceeds 128 KiB safety limit (binary or corrupted file)",
                        ));
                    }
                    out.push_str(&self.text_buf[self.text_pos..]);
                    self.text_pos = self.text_buf.len();
                }
            }
            if !self.refill()? {
                return Ok((!out.is_empty()).then_some(out.as_str()));
            }
        }
    }
}

/// Identified hand boundary kind for streaming splitting.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum BoundaryKind {
    P888GameNo,
    P888Banner,
    ClubGgBanner,
    ClubGgDetail,
    ClubGgTitle,
    ClubGgRound,
    Standard,
}

fn is_numeric_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

// Positive structural checks for ClubGG ROUND headers (`ROUND #<id>: <game> - YYYY-MM-DD HH:MM:SS`)
// and player action/event suffix checks for ClubGG title lines (`#<id> · <table>`).
fn looks_like_clubgg_round_body(game: &str) -> bool {
    game.contains(" - ") && crate::group_b::common::parse_timestamp_utc(game) > 0
}

fn looks_like_player_action_line(after_id: &str) -> bool {
    let trimmed = after_id.trim_start();
    if let Some((_, rhs)) = trimmed.split_once(':') {
        let rhs = rhs.trim_start();
        let verb = rhs.split_whitespace().next().unwrap_or("");
        if matches!(
            verb,
            "posts"
                | "folds"
                | "checks"
                | "bets"
                | "calls"
                | "raises"
                | "shows"
                | "mucks"
                | "collected"
                | "cashed"
                | "doesn't"
                | "sits"
                | "is"
                | "has"
                | "leaves"
                | "discards"
                | "wins"
                | "finished"
                | "did"
                | "STRADDLE"
                | "ALLIN"
                | "RETURN"
                | "Fold"
                | "Check"
                | "Call"
                | "Bet"
                | "Raise"
                | "Post"
                | "said,"
        ) {
            return true;
        }
    }
    const UNCOLONED_TAILS: &[&str] = &[
        " posts ",
        " folds",
        " checks",
        " bets ",
        " raises ",
        " shows ",
        " mucks",
        " collected ",
        " cashed out",
        " doesn't show",
        " sits out",
        " is sitting out",
        " has timed out",
        " is disconnected",
        " leaves the table",
        " discards",
        " finished the tournament",
        " did not show",
        " is all-In",
        " showed ",
        " mucked",
        " wins ",
        " won ",
        " said,",
    ];
    UNCOLONED_TAILS.iter().any(|p| after_id.contains(p))
}

/// Check if a line starts a new text-format hand across all 10+ supported rooms.
#[inline]
fn detect_text_boundary(raw_line: &str) -> Option<(BoundaryKind, Option<&str>)> {
    detect_text_boundary_hint(raw_line, None)
}

/// Fast path for [`detect_text_boundary`] when the caller already scanned `line[1..]` for `#`.
#[inline]
fn find_ascii_ci_after(haystack: &str, needle_lower: &[u8]) -> Option<usize> {
    let hb = haystack.as_bytes();
    let nl = needle_lower.len();
    if nl == 0 || hb.len() < nl {
        return None;
    }
    hb.windows(nl)
        .position(|w| w.eq_ignore_ascii_case(needle_lower))
        .map(|idx| idx + nl)
}

#[inline]
fn is_xml_tag_start(s: &str, tag: &str) -> bool {
    s.strip_prefix(tag).is_some_and(|after| {
        after
            .as_bytes()
            .first()
            .is_none_or(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'>'))
    })
}

#[inline]
fn is_xml_game_start(s: &str) -> bool {
    is_xml_tag_start(s, "<game")
}

fn find_xml_game_open(rest: &str) -> Option<usize> {
    let mut from = 0usize;
    while let Some(rel) = rest[from..].find("<game") {
        let pos = from + rel;
        if is_xml_game_start(&rest[pos..]) {
            return Some(pos);
        }
        from = pos + 5;
    }
    None
}

/// First tag that cannot occur inside a `<game>`: whatever game is still open has been cut off there.
fn find_xml_game_cut(s: &str) -> Option<usize> {
    memchr::memchr_iter(b'<', s.as_bytes()).find(|&pos| {
        let tag = &s[pos..];
        is_xml_game_start(tag)
            || is_xml_tag_start(tag, "<session")
            || ["<root>", "</root>", "</session>", "<?xml"]
                .iter()
                .any(|t| tag.starts_with(t))
    })
}

fn detect_text_boundary_hint(
    raw_line: &str,
    has_mid_hash: Option<bool>,
) -> Option<(BoundaryKind, Option<&str>)> {
    let line = raw_line.trim_start_matches('\u{FEFF}');
    if line.is_empty() {
        return None;
    }

    // 888poker: "#Game No : 12345" or "***** 888poker Hand History for Game 12345 *****"
    if let Some(rest) = line.strip_prefix("#Game No") {
        let rest = rest.trim_start();
        if let Some(id_part) = rest.strip_prefix(':') {
            let id = id_part.trim().split_whitespace().next();
            return Some((BoundaryKind::P888GameNo, id));
        }
    }
    if line.starts_with("*****") {
        if let Some(after_idx) = find_ascii_ci_after(line, b"hand history for game ") {
            let after = &line[after_idx..];
            let id = after.split_whitespace().next();
            return Some((BoundaryKind::P888Banner, id));
        }
        if line.starts_with("***** 888poker") || line.starts_with("***** Cassava") {
            return Some((BoundaryKind::P888Banner, None));
        }
    }

    // ClubGG backoffice banner: "============================== 1894398830 =============================="
    if line.starts_with("==========") && line.ends_with("==========") {
        return Some((BoundaryKind::ClubGgBanner, None));
    }
    if line == "Hand Detail" {
        return Some((BoundaryKind::ClubGgDetail, None));
    }
    // Native ClubGG exports can start at the title or directly at ROUND.
    if let Some(title) = line.strip_prefix('#')
        && let Some((id, table)) = title.split_once('·')
        && is_numeric_id(id.trim())
        && !looks_like_player_action_line(table)
    {
        return Some((BoundaryKind::ClubGgTitle, None));
    }
    if let Some(round) = line.strip_prefix("ROUND #")
        && let Some((id, game)) = round.split_once(':')
        && is_numeric_id(id.trim())
        && looks_like_clubgg_round_body(game)
    {
        return Some((BoundaryKind::ClubGgRound, None));
    }

    // Fast first-byte prefilter for all remaining text headers
    match line.as_bytes()[0] {
        b'C' => {
            if line.starts_with("CoinPoker Hand #")
                || line.starts_with("ClawPoker Hand #")
                || line.starts_with("Chico Hand #")
                || line.starts_with("Chico Network Hand #")
                || line.starts_with("ClubGG Hand #")
            {
                return Some((BoundaryKind::Standard, None));
            }
        }
        b'P' => {
            if line.starts_with("PokerStars Hand #")
                || line.starts_with("PokerStars Zoom Hand #")
                || line.starts_with("PokerStars Home Game Hand #")
                || line.starts_with("PokerStars Game #")
                || line.starts_with("Poker Hand #")
                || line.starts_with("PokerOK Hand #")
                || line.starts_with("PPPoker Hand #")
                || line.starts_with("Pokerdom Hand #")
            {
                return Some((BoundaryKind::Standard, None));
            }
        }
        b'V' => {
            if line.starts_with("VBet Hand #") {
                return Some((BoundaryKind::Standard, None));
            }
        }
        b'X' => {
            if line.starts_with("XPoker Hand #") {
                return Some((BoundaryKind::Standard, None));
            }
        }
        b'G' => {
            if line.starts_with("Game Hand #")
                || line.starts_with("GAME #")
                || line.starts_with("GG Network Hand #")
                || line.starts_with("GGPoker Hand #")
            {
                return Some((BoundaryKind::Standard, None));
            }
        }
        b'W' => {
            if (line.starts_with("Winamax Poker - ")
                && !line.starts_with("Winamax Poker - Tournament summary"))
                || line.starts_with("Winning Poker Network Hand #")
                || line.starts_with("WPT Global Hand #")
                || line.starts_with("WPTGlobal Hand #")
                || line.starts_with("WPT Hand #")
                || line.starts_with("WPTG Hand #")
            {
                return Some((BoundaryKind::Standard, None));
            }
        }
        b'H' => {
            // WPN Cash legacy (`Hand #<digits> - Holdem...`) & CoinPoker native (`Hand #<digits>: NLH/PLO (...)`)
            if let Some(rest) = line.strip_prefix("Hand #") {
                let after_digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
                if after_digits.len() < rest.len()
                    && ((after_digits.starts_with(" - ")
                        && (after_digits.contains("Holdem")
                            || after_digits.contains("Hold'em")
                            || after_digits.contains("Omaha")
                            || after_digits.contains("Limit")))
                        || (after_digits.starts_with(": ")
                            && (after_digits.starts_with(": NLH (")
                                || after_digits.starts_with(": PLO (")
                                || after_digits.starts_with(": PLO4 (")
                                || after_digits.starts_with(": PLO5 (")
                                || after_digits.starts_with(": PLO6 (")
                                || after_digits.starts_with(": PLO 4 (")
                                || after_digits.starts_with(": PLO 5 (")
                                || after_digits.starts_with(": PLO 6 (")
                                || after_digits.starts_with(": SHORT DECK ("))))
                {
                    return Some((BoundaryKind::Standard, None));
                }
            }
        }
        b'I' | b'i' => {
            if line.starts_with("IPoker Hand #") || line.starts_with("iPoker Hand #") {
                return Some((BoundaryKind::Standard, None));
            }
        }
        b'S' => {
            if line.starts_with("Suprema Hand #")
                || line.starts_with("SupremaPoker Hand #")
                || line.starts_with("SportsBetting Hand #")
                || line.starts_with("Sisal Hand #")
                || line.starts_with("Sisal Zoom Hand #")
                || line.starts_with("Snai Hand #")
                || line.starts_with("Snai Zoom Hand #")
            {
                return Some((BoundaryKind::Standard, None));
            }
        }
        b'B' => {
            if line.starts_with("BetOnline Hand #") || line.starts_with("BCP Hand #") {
                return Some((BoundaryKind::Standard, None));
            }
        }
        b'T' => {
            if line.starts_with("TigerGaming Hand #") {
                return Some((BoundaryKind::Standard, None));
            }
        }
        b'A' => {
            if line.starts_with("ACR Hand #") || line.starts_with("AutopilotPoker Hand #") {
                return Some((BoundaryKind::Standard, None));
            }
        }
        _ => {}
    }

    // Generic H2N4 / multi-room header fallback: `<Room> Hand #<digits>:` or `<Room> Game #<digits>:`
    // Reject any line containing `:` before `Hand #`/`Game #` so player actions/chat never split a hand.
    if has_mid_hash != Some(false) && is_generic_room_hand_header(line) {
        return Some((BoundaryKind::Standard, None));
    }

    None
}

fn is_generic_room_hand_header(line: &str) -> bool {
    let marker = if let Some(pos) = line.find(" Hand #") {
        pos
    } else if let Some(pos) = line.find(" Game #") {
        pos
    } else {
        return false;
    };
    let prefix = line[..marker].trim();
    if prefix.is_empty() || prefix.len() > 64 {
        return false;
    }
    if prefix.contains(':')
        || prefix.starts_with('*')
        || prefix.starts_with('[')
        || prefix.contains(',')
        || prefix.contains('(')
        || prefix.contains(')')
    {
        return false;
    }
    let after_hash = &line[marker + 7..];
    let after_digits = after_hash.trim_start_matches(|c: char| c.is_ascii_digit());
    if after_digits.len() == after_hash.len() {
        return false;
    }
    after_digits.starts_with(':')
        || (prefix.starts_with("WPT") && (after_digits.starts_with(" - ") || after_digits.starts_with(' ')))
}

const EMBEDDED_ROOM_HASH_PREFIXES: &[&str] = &[
    "PokerStars Home Game Hand ",
    "PokerStars Zoom Hand ",
    "PokerStars Hand ",
    "PokerStars Game ",
    "Winning Poker Network Hand ",
    "Chico Network Hand ",
    "AutopilotPoker Hand ",
    "SportsBetting Hand ",
    "SupremaPoker Hand ",
    "TigerGaming Hand ",
    "GG Network Hand ",
    "WPT Global Hand ",
    "WPTGlobal Hand ",
    "CoinPoker Hand ",
    "PPPoker Hand ",
    "Pokerdom Hand ",
    "XPoker Hand ",
    "VBet Hand ",
    "ClawPoker Hand ",
    "BetOnline Hand ",
    "GGPoker Hand ",
    "Suprema Hand ",
    "ClubGG Hand ",
    "IPoker Hand ",
    "iPoker Hand ",
    "Chico Hand ",
    "PokerOK Hand ",
    "Poker Hand ",
    "Game Hand ",
    "WPTG Hand ",
    "GAME ",
    "WPT Hand ",
    "BCP Hand ",
    "ACR Hand ",
    "Hand ",
];

#[inline]
fn is_inside_chat_quote(prefix: &str) -> bool {
    if let Some(said_pos) = prefix.rfind(" said, \"") {
        let after_quote = &prefix[said_pos + " said, \"".len()..];
        !after_quote.contains('"')
    } else {
        false
    }
}

#[inline]
fn trim_ascii_end(mut bytes: &[u8]) -> &[u8] {
    while let Some((&last, rest)) = bytes.split_last() {
        if last == b' ' || last == b'\t' || last == b'\r' {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

/// Find the earliest valid mid-line glued hand header at byte offset `> 0`, ignoring player chat quotes.
fn find_embedded_hand_boundary_with_hash(
    line: &str,
    first_hash_pos: Option<usize>,
) -> Option<usize> {
    let bytes = line.as_bytes();
    if bytes.len() < 13 {
        return None;
    }
    let mut best: Option<usize> = None;

    // Path 1: only scan `#` positions when pre-scan already found at least one `#` at offset >= 1.
    let mut opt_idx = first_hash_pos;
    while let Some(idx) = opt_idx {
        let tail = &line[idx..];
        let before = &line[..idx];
        let cand_start = if tail.starts_with("#Game No") {
            Some(idx)
        } else if before.ends_with("HandId: ") || before.ends_with("HandId:") {
            before.rfind("Winamax Poker - ").filter(|&s| {
                s > 0 && !line[s..].starts_with("Winamax Poker - Tournament summary")
            })
        } else if before.ends_with("Hand ")
            || before.ends_with("Game ")
            || before.ends_with("GAME ")
        {
            let after_hash = tail.get(1..).unwrap_or("");
            let id_len = after_hash
                .bytes()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_')
                .count();
            let after_id = after_hash.get(id_len..).unwrap_or("");
            let valid_id_tail = id_len > 0
                && after_hash.as_bytes()[0].is_ascii_alphanumeric()
                && (after_id.starts_with(':')
                    || after_id.starts_with(" - ")
                    || after_id.starts_with(' '));
            if !valid_id_tail {
                None
            } else {
                let mut matched_start = EMBEDDED_ROOM_HASH_PREFIXES
                    .iter()
                    .find(|pfx| before.ends_with(**pfx))
                    .map(|pfx| idx - pfx.len());
                if matched_start.is_none()
                    && (before.ends_with(" Hand ") || before.ends_with(" Game "))
                {
                    let room_end = idx - 6;
                    let mut s = room_end;
                    while s > 0 && room_end - s < 64 {
                        let ch = before.as_bytes()[s - 1];
                        if ch.is_ascii_alphanumeric()
                            || ch == b' '
                            || ch == b'-'
                            || ch == b'_'
                            || ch == b'.'
                        {
                            s -= 1;
                        } else {
                            break;
                        }
                    }
                    while s < room_end && before.as_bytes()[s] == b' ' {
                        s += 1;
                    }
                    if s > 0 && s < room_end && is_generic_room_hand_header(&line[s..]) {
                        matched_start = Some(s);
                    }
                }
                matched_start
            }
        } else {
            None
        };

        if let Some(start) = cand_start {
            if start > 0
                && !is_inside_chat_quote(&line[..start])
                && detect_text_boundary(&line[start..]).is_some()
            {
                best = Some(best.map_or(start, |cur| cur.min(start)));
            }
        }

        opt_idx = memchr::memchr(b'#', &bytes[idx + 1..]).map(|r| idx + 1 + r);
    }

    // Path 2: O(1) tail-byte checks for rare glued 888 (`*****`) and ClubGG (`==========`) banners.
    let trimmed = trim_ascii_end(bytes);
    let limit = best.unwrap_or(bytes.len());
    if !trimmed.is_empty() && limit > 5 {
        let last_b = trimmed[trimmed.len() - 1];
        if last_b == b'*'
            && trimmed.len() >= 20
            && trimmed.ends_with(b"*****")
            && (!bytes.starts_with(b"*****") || trimmed.len() >= 80)
        {
            let mut pos = 1usize;
            while pos + 5 <= limit {
                let Some(rel) = memchr::memmem::find(&bytes[pos..limit], b"*****") else {
                    break;
                };
                let idx = pos + rel;
                pos = idx + 5;
                if bytes[idx - 1] != b'*'
                    && (bytes[idx..].starts_with(b"***** 888poker")
                        || bytes[idx..].starts_with(b"***** Cassava")
                        || find_ascii_ci_after(&line[idx..], b"hand history for game ").is_some())
                    && !is_inside_chat_quote(&line[..idx])
                    && detect_text_boundary(&line[idx..]).is_some()
                {
                    best = Some(best.map_or(idx, |cur| cur.min(idx)));
                    break;
                }
            }
        } else if last_b == b'='
            && trimmed.len() >= 25
            && trimmed.ends_with(b"==========")
            && (!bytes.starts_with(b"==========") || trimmed.len() >= 60)
        {
            let mut pos = 1usize;
            while pos + 10 <= limit {
                let Some(rel) = memchr::memmem::find(&bytes[pos..limit], b"==========") else {
                    break;
                };
                let idx = pos + rel;
                pos = idx + 10;
                while pos < limit && bytes[pos] == b'=' {
                    pos += 1;
                }
                if bytes[idx - 1] != b'='
                    && bytes[idx..].len() > 24
                    && line[idx..].chars().any(|c| c.is_ascii_digit())
                    && !is_inside_chat_quote(&line[..idx])
                    && detect_text_boundary(&line[idx..]).is_some()
                {
                    best = Some(best.map_or(idx, |cur| cur.min(idx)));
                    break;
                }
            }
        }
    }

    best
}

/// Stream-split an iPoker XML session/root stream into self-contained single-game XML blocks,
/// preserving the enclosing `<session ...>` and `<general>...</general>` metadata for every `<game>`,
/// and emitting one [`ParsedTournamentSummary`] per tournament `<general>` header.
fn split_ipoker_xml_stream<R: Read, F: FnMut(String), FS: FnMut(ParsedTournamentSummary)>(
    first_line: &str,
    lines: &mut StreamingLineReader<R>,
    on_hand: &mut F,
    on_summary: &mut FS,
) -> io::Result<usize> {
    fn parse_pos_blind_str(s: &str) -> Option<f64> {
        let cleaned = s.trim().replace(',', "");
        let v: f64 = cleaned.parse().ok()?;
        if v.is_finite() && v > 0.0 {
            Some(v)
        } else {
            None
        }
    }

    fn format_scaled_blind(raw: &str, mul: f64) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(iv) = trimmed.parse::<i64>() {
            if mul == 2.0 {
                return Some(iv.saturating_mul(2).to_string());
            }
            if mul == 0.5 && iv % 2 == 0 {
                return Some((iv / 2).to_string());
            }
        }
        let val = parse_pos_blind_str(trimmed)?;
        let out = val * mul;
        if !out.is_finite() || out <= 0.0 {
            return None;
        }
        let s = format!("{out:.4}");
        let trimmed_out = s.trim_end_matches('0').trim_end_matches('.');
        Some(trimmed_out.to_owned())
    }

    fn extract_blind_tag<'a>(raw: &'a str, lower: &str, tag: &str) -> Option<(f64, String)> {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let start = lower.find(&open)? + open.len();
        let end_rel = lower[start..].find(&close)?;
        let val_str = raw.get(start..start + end_rel)?.trim();
        let val = parse_pos_blind_str(val_str)?;
        Some((val, val_str.to_owned()))
    }

    fn parse_action_type_and_sum(tag: &str) -> Option<(u8, &str)> {
        let bytes = tag.as_bytes();
        let mut i = 0;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut act_type: Option<u8> = None;
        let mut act_sum: Option<&str> = None;
        while i < bytes.len() {
            while i < bytes.len()
                && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/' || bytes[i] == b'>')
            {
                i += 1;
            }
            let key_start = i;
            while i < bytes.len()
                && bytes[i] != b'='
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'>'
            {
                i += 1;
            }
            let key = &tag[key_start..i];
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] != b'=' {
                continue;
            }
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
                let q = bytes[i];
                i += 1;
                let v_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let v = &tag[v_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                v
            } else {
                let v_start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && bytes[i] != b'>'
                    && bytes[i] != b'/'
                {
                    i += 1;
                }
                &tag[v_start..i]
            };
            if key.eq_ignore_ascii_case("type") {
                act_type = val.trim().parse::<u8>().ok();
            } else if key.eq_ignore_ascii_case("sum") {
                act_sum = Some(val.trim());
            }
        }
        match (act_type, act_sum) {
            (Some(t), Some(s)) if !s.is_empty() => Some((t, s)),
            _ => None,
        }
    }

    fn inject_blinds_into_game(game_buf: &mut String, lower: &str, sb: &str, bb: &str) {
        let tags = format!("<smallblind>{sb}</smallblind><bigblind>{bb}</bigblind>");
        if let Some(close_idx) = lower.find("</general>") {
            game_buf.insert_str(close_idx, &tags);
        } else if let Some(game_open_end) = game_buf.find('>') {
            let wrapped = format!("<general>{tags}</general>");
            game_buf.insert_str(game_open_end + 1, &wrapped);
        }
    }

    fn reconcile_ipoker_game_blinds(
        game_buf: &mut String,
        last_blinds: &mut Option<(String, String)>,
    ) {
        let lower = game_buf.to_ascii_lowercase();
        let tag_sb = extract_blind_tag(game_buf, &lower, "smallblind");
        let tag_bb = extract_blind_tag(game_buf, &lower, "bigblind");

        let mut act_sb: Option<(f64, String)> = None;
        let mut act_bb: Option<(f64, String)> = None;
        let mut pos = 0usize;
        while let Some(rel) = lower[pos..].find("<action") {
            let abs = pos + rel;
            let after_kw = abs + "<action".len();
            let is_tag_boundary = lower
                .as_bytes()
                .get(after_kw)
                .is_some_and(|b| b.is_ascii_whitespace());
            if !is_tag_boundary {
                pos = after_kw;
                continue;
            }
            let Some(gt_rel) = lower[abs..].find('>') else {
                break;
            };
            let end = abs + gt_rel + 1;
            if let Some(tag_slice) = game_buf.get(abs..end) {
                if let Some((t, sum_s)) = parse_action_type_and_sum(tag_slice) {
                    if let Some(v) = parse_pos_blind_str(sum_s) {
                        if t == 1 && act_sb.as_ref().is_none_or(|(prev, _)| v > *prev) {
                            act_sb = Some((v, sum_s.to_owned()));
                        } else if t == 2 && act_bb.as_ref().is_none_or(|(prev, _)| v > *prev) {
                            act_bb = Some((v, sum_s.to_owned()));
                        }
                    }
                }
            }
            pos = end;
        }

        let resolved_bb = tag_bb.clone().or_else(|| act_bb.clone());
        if let Some((_, bb_str)) = resolved_bb {
            let sb_str = tag_sb
                .map(|(_, s)| s)
                .or_else(|| act_sb.map(|(_, s)| s))
                .or_else(|| format_scaled_blind(&bb_str, 0.5))
                .unwrap_or_else(|| bb_str.clone());
            *last_blinds = Some((sb_str, bb_str));
            return;
        }

        if let Some((sb_val, sb_str)) = tag_sb.or(act_sb) {
            let matched_prev_bb = last_blinds.as_ref().and_then(|(prev_sb, prev_bb)| {
                let psb = parse_pos_blind_str(prev_sb)?;
                if (psb - sb_val).abs() < 1e-6 {
                    Some(prev_bb.clone())
                } else {
                    None
                }
            });
            let bb_str = matched_prev_bb
                .or_else(|| format_scaled_blind(&sb_str, 2.0))
                .unwrap_or_else(|| sb_str.clone());
            // Only inject if prev_bb is non-2x (e.g. 12/25); exact 2x is handled by build_ipoker_hand.
            if (parse_pos_blind_str(&bb_str).unwrap_or(0.0) - sb_val * 2.0).abs() > 1e-6 {
                inject_blinds_into_game(game_buf, &lower, &sb_str, &bb_str);
            }
            *last_blinds = Some((sb_str, bb_str));
            return;
        }

        if let Some((sb_str, bb_str)) = last_blinds.as_ref() {
            inject_blinds_into_game(game_buf, &lower, sb_str, bb_str);
        }
    }

    let mut emitted = 0usize;
    let mut session_open = String::from("<session>");
    let mut general_buf = String::new();
    let mut in_general = false;
    let mut in_game = false;
    let mut game_buf = String::new();
    let last_blinds: std::cell::RefCell<Option<(String, String)>> = std::cell::RefCell::new(None);

    let emit_xml_game = |session_open: &str,
                         general_buf: &str,
                         game_buf: &mut String,
                         in_game: &mut bool,
                         on_hand: &mut F,
                         emitted: &mut usize| {
        if !game_buf.trim().is_empty() {
            {
                let mut lb = last_blinds.borrow_mut();
                reconcile_ipoker_game_blinds(game_buf, &mut lb);
            }
            let mut doc = String::with_capacity(
                session_open.len() + general_buf.len() + game_buf.len() + 24,
            );
            doc.push_str(session_open);
            doc.push('\n');
            if !general_buf.is_empty() {
                doc.push_str(general_buf);
                doc.push('\n');
            }
            doc.push_str(game_buf);
            doc.push_str("\n</session>");
            on_hand(doc);
            *emitted += 1;
        }
        game_buf.clear();
        *in_game = false;
    };

    let mut process_line = |line: &str| {
        let mut rest = line;
        while !rest.is_empty() {
            if in_game {
                let end = rest.find("</game>");
                // A record that starts before this game is closed ends it: the cut game goes on to
                // quarantine alone and the next, complete hand is read from its own beginning.
                let own_tag = if game_buf.is_empty() { "<game".len() } else { 0 };
                let body = &rest[own_tag..end.unwrap_or(rest.len())];
                if let Some(cut) = find_xml_game_cut(body).map(|pos| pos + own_tag) {
                    if game_buf.len() + cut <= MAX_SINGLE_HAND_BYTES {
                        game_buf.push_str(&rest[..cut]);
                    }
                    emit_xml_game(
                        &session_open,
                        &general_buf,
                        &mut game_buf,
                        &mut in_game,
                        on_hand,
                        &mut emitted,
                    );
                    rest = &rest[cut..];
                } else if let Some(end_idx) = end {
                    let close_end = end_idx + "</game>".len();
                    if game_buf.len() + close_end <= MAX_SINGLE_HAND_BYTES {
                        game_buf.push_str(&rest[..close_end]);
                    }
                    emit_xml_game(
                        &session_open,
                        &general_buf,
                        &mut game_buf,
                        &mut in_game,
                        on_hand,
                        &mut emitted,
                    );
                    rest = &rest[close_end..];
                } else {
                    if game_buf.len() + rest.len() + 1 <= MAX_SINGLE_HAND_BYTES {
                        game_buf.push_str(rest);
                        game_buf.push('\n');
                    } else {
                        // Emit truncated/oversized XML block to quarantine instead of silently dropping.
                        emit_xml_game(
                            &session_open,
                            &general_buf,
                            &mut game_buf,
                            &mut in_game,
                            on_hand,
                            &mut emitted,
                        );
                    }
                    break;
                }
                continue;
            }

            if in_general {
                if let Some(end_idx) = rest.find("</general>") {
                    let close_end = end_idx + "</general>".len();
                    if general_buf.len() + close_end <= MAX_XML_GENERAL_BYTES {
                        general_buf.push_str(&rest[..close_end]);
                    } else {
                        general_buf.clear();
                    }
                    in_general = false;
                    if let Some(summary) = parse_ipoker_xml_tournament_summary(&general_buf) {
                        on_summary(summary);
                    }
                    rest = &rest[close_end..];
                } else {
                    if general_buf.len() + rest.len() + 1 <= MAX_XML_GENERAL_BYTES {
                        general_buf.push_str(rest);
                        general_buf.push('\n');
                    } else {
                        general_buf.clear();
                        in_general = false;
                    }
                    break;
                }
                continue;
            }

            // Outside <general> and <game>: look for earliest of <session, <root, <general, <game
            let p_sess = rest.find("<session");
            let p_root = rest.find("<root>");
            let p_gen = rest.find("<general>");
            let p_any_game = find_xml_game_open(rest);

            let earliest = [
                p_sess.map(|p| (p, 0u8)),
                p_root.map(|p| (p, 1u8)),
                p_gen.map(|p| (p, 2u8)),
                p_any_game.map(|p| (p, 3u8)),
            ]
            .into_iter()
            .flatten()
            .min_by_key(|x| x.0);

            match earliest {
                Some((pos, 0)) => {
                    let after = &rest[pos..];
                    if let Some(gt) = after.find('>') {
                        session_open.clear();
                        session_open.push_str(&after[..=gt]);
                        general_buf.clear();
                        *last_blinds.borrow_mut() = None;
                        rest = &after[gt + 1..];
                    } else {
                        break;
                    }
                }
                Some((pos, 1)) => {
                    session_open.clear();
                    session_open.push_str("<session>");
                    general_buf.clear();
                    *last_blinds.borrow_mut() = None;
                    rest = &rest[pos + "<root>".len()..];
                }
                Some((pos, 2)) => {
                    general_buf.clear();
                    in_general = true;
                    rest = &rest[pos..];
                }
                Some((pos, 3)) => {
                    game_buf.clear();
                    in_game = true;
                    rest = &rest[pos..];
                }
                _ => break,
            }
        }
    };

    process_line(first_line);
    let mut scratch = String::new();
    while let Some(line) = lines.read_line(&mut scratch)? {
        process_line(line);
    }
    if in_game {
        emit_xml_game(
            &session_open,
            &general_buf,
            &mut game_buf,
            &mut in_game,
            on_hand,
            &mut emitted,
        );
    }
    Ok(emitted)
}

/// Stream hands and tournament summaries from any `Read` source (`.txt`, `.xml`, `.gz`, `.zip` entry).
/// Calls `on_hand` per hand and `on_summary` per tournament summary with zero false quarantine.
pub fn split_hands_and_summaries_stream<R: Read, F: FnMut(String), FS: FnMut(ParsedTournamentSummary)>(
    reader: R,
    mut on_hand: F,
    mut on_summary: FS,
) -> io::Result<usize> {
    let mut lines = StreamingLineReader::new(reader);
    lines.take_ots_summaries(&mut on_summary)?;
    let mut scratch = String::new();

    // Peek first non-empty line to detect XML vs text stream.
    let mut first_non_empty = None;
    while let Some(line) = lines.read_line(&mut scratch)? {
        let clean = line.trim_start_matches('\u{FEFF}').trim();
        if !clean.is_empty() {
            first_non_empty = Some(line.trim_start_matches('\u{FEFF}').to_owned());
            break;
        }
    }
    let Some(first) = first_non_empty else {
        return Ok(0);
    };

    let trimmed_first = first.trim_start();
    if trimmed_first.starts_with("<?xml")
        || trimmed_first.starts_with("<session")
        || trimmed_first.starts_with("<root")
        || is_xml_game_start(trimmed_first)
    {
        return split_ipoker_xml_stream(&first, &mut lines, &mut on_hand, &mut on_summary);
    }

    const MAX_GG_SUMMARY_BYTES: usize = 64 * 1024;
    // Large tournament payout lists can run past the ordinary buffer.
    // Allow only the Hero row and finish sentence a small bounded tail.
    const MAX_GG_RESULT_BYTES: usize = 1024;
    const TRUNCATED_MARKER: &str = "\n*** PD_ERR_TRUNCATED_HAND_EXCEEDS_512K ***";
    let mut emitted = 0usize;
    let mut cur = String::with_capacity(4096);
    let mut cur_kind: Option<BoundaryKind> = None;
    let mut cur_p888_id: Option<String> = None;
    let mut cur_non_empty_lines = 0usize;
    let mut cur_truncated = false;
    #[derive(Copy, Clone, Eq, PartialEq)]
    enum SummaryBlockKind {
        Gg,
        Pt4,
    }
    let mut summary_buf = String::new();
    let mut summary_kind: Option<SummaryBlockKind> = None;
    let mut summary_truncated = false;

    let mut flush_summary = |buf: &mut String,
                             kind: &mut Option<SummaryBlockKind>,
                             truncated: &mut bool| {
        if let Some(k) = kind.take() {
            if !buf.is_empty() {
                let parsed = match k {
                    SummaryBlockKind::Gg => parse_gg_summary_block(buf, *truncated),
                    SummaryBlockKind::Pt4 => parse_pt4_summary_block(buf),
                };
                if let Some(summary) = parsed {
                    on_summary(summary);
                }
                buf.clear();
            }
            *truncated = false;
        }
    };

    let mut flush = |cur: &mut String,
                     cur_kind: &mut Option<BoundaryKind>,
                     cur_p888_id: &mut Option<String>,
                     cur_non_empty: &mut usize,
                     cur_trunc: &mut bool| {
        if cur_kind.is_some() {
            let trimmed_len = cur.trim_end().len();
            if trimmed_len > 0 {
                cur.truncate(trimmed_len);
                if *cur_trunc {
                    let max_prefix = MAX_SINGLE_HAND_BYTES.saturating_sub(TRUNCATED_MARKER.len());
                    if cur.len() > max_prefix {
                        let mut cut = max_prefix;
                        while !cur.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        cur.truncate(cut);
                    }
                    cur.push_str(TRUNCATED_MARKER);
                }
                let hand = std::mem::take(cur);
                on_hand(hand);
                emitted += 1;
            } else {
                cur.clear();
            }
            *cur_kind = None;
            *cur_p888_id = None;
            *cur_non_empty = 0;
            *cur_trunc = false;
        }
    };

    let mut feed_segment = |clean_seg: &str, has_mid_hash: Option<bool>| {
        // Skip non-hand tournament summary blocks (e.g. Winamax `*_summary.txt`) so they never pollute quarantine.
        if clean_seg.starts_with("Winamax Poker - Tournament summary") {
            flush_summary(&mut summary_buf, &mut summary_kind, &mut summary_truncated);
            flush(&mut cur, &mut cur_kind, &mut cur_p888_id, &mut cur_non_empty_lines, &mut cur_truncated);
            return;
        }

        let tr_seg = clean_seg.trim_start_matches('\u{FEFF}').trim_start();
        // PokerTracker 4 exported Tournament Summary (`T#<id> - <buyin> - <date> - Summary.txt`).
        // Must run BEFORE GG `Tournament #` check so `Tournament #: <id>` inside PT4 stays in this block.
        if tr_seg.starts_with("PokerTracker 4 Tournament Summary")
            || tr_seg.starts_with("PokerTracker Tournament Summary")
        {
            flush(&mut cur, &mut cur_kind, &mut cur_p888_id, &mut cur_non_empty_lines, &mut cur_truncated);
            flush_summary(&mut summary_buf, &mut summary_kind, &mut summary_truncated);
            summary_kind = Some(SummaryBlockKind::Pt4);
            summary_buf.push_str(tr_seg);
            summary_buf.push('\n');
            return;
        }

        // GG Tournament Summary (`Tournament #<id>, ...` without `Hand #`): parse cleanly with zero quarantine.
        if summary_kind != Some(SummaryBlockKind::Pt4)
            && let Some(tournament) = tr_seg.strip_prefix("Tournament #")
            && !tr_seg.contains("Hand #")
            && (cur_kind.is_none()
                // A standalone GG summary can immediately follow a finished hand.
                // Keep 888 tournament metadata and action lines inside their hand.
                || (tournament.split_once(',').is_some_and(|(id, _)| is_numeric_id(id))
                    && cur.contains("\n*** SUMMARY ***")))
        {
            flush(&mut cur, &mut cur_kind, &mut cur_p888_id, &mut cur_non_empty_lines, &mut cur_truncated);
            flush_summary(&mut summary_buf, &mut summary_kind, &mut summary_truncated);
            summary_kind = Some(SummaryBlockKind::Gg);
            summary_buf.push_str(tr_seg);
            summary_buf.push('\n');
            return;
        }

        if let Some((kind, id_opt)) = detect_text_boundary_hint(clean_seg, has_mid_hash) {
            // Treat `#<id> · ...` inside an open non-ClubGG hand body as a nickname unless a summary already closed it.
            let is_mid_non_clubgg_title = kind == BoundaryKind::ClubGgTitle
                && matches!(
                    cur_kind,
                    Some(k)
                        if !matches!(
                            k,
                            BoundaryKind::ClubGgBanner
                                | BoundaryKind::ClubGgDetail
                                | BoundaryKind::ClubGgTitle
                                | BoundaryKind::ClubGgRound
                        )
                )
                && !cur.contains("\n*** SUMMARY ***")
                && !cur.contains("\n** Summary **")
                && !cur.contains("\nSUMMARY\n");
            if is_mid_non_clubgg_title {
                if cur.len().saturating_add(clean_seg.len() + 1) <= MAX_SINGLE_HAND_BYTES {
                    if !cur.is_empty() {
                        cur.push('\n');
                    }
                    cur.push_str(clean_seg);
                    if !clean_seg.trim().is_empty() {
                        cur_non_empty_lines += 1;
                    }
                } else {
                    cur_truncated = true;
                }
                return;
            }
            flush_summary(&mut summary_buf, &mut summary_kind, &mut summary_truncated);
            // Special merge 1: 888 "***** ... Game <ID> *****" immediately following "#Game No : <ID>"
            let merge_888 = kind == BoundaryKind::P888Banner
                && cur_kind == Some(BoundaryKind::P888GameNo)
                && cur_non_empty_lines <= 1
                && match (&cur_p888_id, id_opt) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                };
            // Optional ClubGG banner, Hand Detail and title precede ROUND;
            // observer lines may appear before ROUND too. A second ROUND
            // always starts a new hand.
            use BoundaryKind::{ClubGgBanner, ClubGgDetail, ClubGgRound, ClubGgTitle};
            let merge_clubgg = match (cur_kind, kind) {
                (Some(ClubGgBanner), ClubGgDetail) => cur_non_empty_lines <= 1,
                (Some(ClubGgBanner | ClubGgDetail), ClubGgTitle)
                | (Some(ClubGgBanner | ClubGgDetail | ClubGgTitle), ClubGgRound) => true,
                _ => false,
            };

            if merge_clubgg {
                cur_kind = Some(kind);
            } else if !merge_888 {
                flush(&mut cur, &mut cur_kind, &mut cur_p888_id, &mut cur_non_empty_lines, &mut cur_truncated);
                cur_kind = Some(kind);
                cur_p888_id = id_opt.map(str::to_owned);
            }
        } else if let Some(sk) = summary_kind
            && cur_kind.is_none()
        {
            let new_len = summary_buf.len().saturating_add(clean_seg.len() + 1);
            if new_len > MAX_GG_SUMMARY_BYTES {
                let result_line = sk == SummaryBlockKind::Gg
                    && (clean_seg.trim_start().starts_with("You finished in ")
                        || clean_seg
                            .split_once(':')
                            .and_then(|(_, rhs)| rhs.split_once(','))
                            .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("Hero")));
                if !result_line || new_len > MAX_GG_SUMMARY_BYTES + MAX_GG_RESULT_BYTES {
                    summary_truncated = true;
                    return;
                }
            }
            summary_buf.push_str(clean_seg);
            summary_buf.push('\n');
            return;
        }

        if cur_kind.is_some() {
            if cur.len().saturating_add(clean_seg.len() + 1) <= MAX_SINGLE_HAND_BYTES {
                if !cur.is_empty() {
                    cur.push('\n');
                }
                cur.push_str(clean_seg);
                if !clean_seg.trim().is_empty() {
                    cur_non_empty_lines += 1;
                }
            } else {
                cur_truncated = true;
            }
        }
    };

    let mut feed_line = |raw_line: &str| {
        let mut seg = raw_line.trim_start_matches('\u{FEFF}');
        loop {
            let bytes = seg.as_bytes();
            let first_hash = if bytes.len() >= 10 {
                memchr::memchr(b'#', &bytes[1..]).map(|r| r + 1)
            } else {
                None
            };
            if let Some(split_pos) = find_embedded_hand_boundary_with_hash(seg, first_hash) {
                let (head, tail) = seg.split_at(split_pos);
                feed_segment(head, None);
                seg = tail;
                continue;
            }
            feed_segment(seg, Some(first_hash.is_some()));
            break;
        }
    };

    feed_line(&first);
    while let Some(line) = lines.read_line(&mut scratch)? {
        feed_line(line);
    }
    flush_summary(&mut summary_buf, &mut summary_kind, &mut summary_truncated);
    flush(&mut cur, &mut cur_kind, &mut cur_p888_id, &mut cur_non_empty_lines, &mut cur_truncated);
    Ok(emitted)
}

/// Stream hands from any `Read` source (`.txt`, `.xml`, decompressed `.gz`, or `.zip` entry).
/// Calls `on_hand` once per hand with normalized `\n` line endings and returns the count emitted.
pub fn split_hands_stream<R: Read, F: FnMut(String)>(
    reader: R,
    on_hand: F,
) -> io::Result<usize> {
    split_hands_and_summaries_stream(reader, on_hand, |_| {})
}

/// Convenience helper: split an in-memory string into individual hand text blocks.
pub fn split_hands_str(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let _ = split_hands_stream(Cursor::new(text.as_bytes()), |h| out.push(h));
    out
}

fn is_skippable_entry_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains("__macosx/") || lower.ends_with('/') || lower.ends_with(".ds_store") {
        return true;
    }
    matches!(
        Path::new(&lower).extension().and_then(|e| e.to_str()),
        Some(
            "json"
                | "db"
                | "sqlite"
                | "sqlite-wal"
                | "sqlite-shm"
                | "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "bmp"
                | "webp"
                | "ico"
                | "svg"
                | "pdf"
                | "exe"
                | "dll"
                | "bin"
                | "dat"
                | "bak"
                | "tmp"
                | "idx"
                | "zst"
                | "pddb"
                | "h2n"
                | "pt4"
                | "hm3"
                | "xlsx"
                | "xls"
                | "docx"
                | "doc"
                | "ppt"
                | "pptx"
                | "msi"
                | "cab"
                | "iso"
                | "dmg"
                | "pdb"
                | "obj"
                | "lib"
                | "so"
                | "dylib"
                | "mkv"
                | "mp4"
                | "avi"
                | "mov"
                | "webm"
                | "mp3"
                | "wav"
                | "ttf"
                | "otf"
                | "woff"
                | "woff2"
                | "lock"
        )
    )
}

const MAX_ZIP_NEST_DEPTH: u8 = 5;

/// Returns `true` if `name` ends with `.7z` (handled natively in pure Rust via `sevenz-rust2`
/// with zero temporary disk writes and full LZMA/LZMA2/BCJ/Deflate/BZip2/PPMd/Zstd support).
#[inline]
pub fn is_7z_archive_name(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".7z")
}

/// Returns `true` if `name` ends with `.rar`.
#[inline]
pub fn is_rar_archive_name(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".rar")
}

/// Returns `true` if `name` ends with an archive extension handled by an external extractor (`.rar`).
/// `.7z` is now streamed natively in pure Rust with zero external tools and zero temp disk writes.
#[inline]
pub fn is_external_archive_name(name: &str) -> bool {
    is_rar_archive_name(name)
}

/// Detected external archive extractor binary for `.rar` and `.7z` containers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExternalArchiveBackend {
    SevenZip(PathBuf),
    Unrar(PathBuf),
    Bsdtar(PathBuf),
}

impl ExternalArchiveBackend {
    pub fn label(&self) -> &'static str {
        match self {
            Self::SevenZip(_) => "7-Zip",
            Self::Unrar(_) => "UnRAR",
            Self::Bsdtar(_) => "bsdtar",
        }
    }
}

fn find_in_path(candidates: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for cand in candidates {
            let p = dir.join(cand);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn detect_seven_zip() -> Option<PathBuf> {
    static BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BIN.get_or_init(|| {
        #[cfg(windows)]
        {
            for fixed in [
                r"C:\Program Files\7-Zip\7z.exe",
                r"C:\Program Files (x86)\7-Zip\7z.exe",
                r"C:\Program Files\7-Zip\7za.exe",
            ] {
                let p = PathBuf::from(fixed);
                if p.is_file() {
                    return Some(p);
                }
            }
            find_in_path(&["7z.exe", "7za.exe", "7zz.exe"])
        }
        #[cfg(not(windows))]
        {
            find_in_path(&["7zz", "7z", "7za"])
        }
    })
    .clone()
}

fn detect_unrar() -> Option<PathBuf> {
    static BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BIN.get_or_init(|| {
        #[cfg(windows)]
        {
            for fixed in [
                r"C:\Program Files\WinRAR\UnRAR.exe",
                r"C:\Program Files (x86)\WinRAR\UnRAR.exe",
                r"C:\Program Files\WinRAR\Rar.exe",
            ] {
                let p = PathBuf::from(fixed);
                if p.is_file() {
                    return Some(p);
                }
            }
            find_in_path(&["UnRAR.exe", "unrar.exe"])
        }
        #[cfg(not(windows))]
        {
            find_in_path(&["unrar", "unar"])
        }
    })
    .clone()
}

fn detect_bsdtar() -> Option<PathBuf> {
    static BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BIN.get_or_init(|| {
        #[cfg(windows)]
        {
            let sys = PathBuf::from(r"C:\Windows\System32\tar.exe");
            if sys.is_file() {
                return Some(sys);
            }
            find_in_path(&["tar.exe", "bsdtar.exe"])
        }
        #[cfg(not(windows))]
        {
            find_in_path(&["bsdtar"])
        }
    })
    .clone()
}

/// Returns candidate extractors in priority order for a `.rar` or `.7z` archive.
pub fn available_archive_backends(is_rar: bool) -> Vec<ExternalArchiveBackend> {
    let mut out = Vec::with_capacity(3);
    if let Some(p) = detect_seven_zip() {
        out.push(ExternalArchiveBackend::SevenZip(p));
    }
    if is_rar {
        if let Some(p) = detect_unrar() {
            out.push(ExternalArchiveBackend::Unrar(p));
        }
    }
    if let Some(p) = detect_bsdtar() {
        out.push(ExternalArchiveBackend::Bsdtar(p));
    }
    out
}

/// RAII temporary directory holding extracted contents of a `.rar` / `.7z` archive.
/// Automatically deleted on drop (including on error or user cancellation).
pub struct ExtractedArchiveDir {
    dir: PathBuf,
    backend_label: &'static str,
    failed_entries: Vec<String>,
}

impl ExtractedArchiveDir {
    pub fn path(&self) -> &Path {
        &self.dir
    }

    pub fn backend_label(&self) -> &'static str {
        self.backend_label
    }

    /// Entries reported by the extractor as damaged/failed (removed from temp dir); remaining entries were kept.
    pub fn failed_entries(&self) -> &[String] {
        &self.failed_entries
    }
}

impl Drop for ExtractedArchiveDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn resolve_extract_root(base_dir: Option<&Path>) -> io::Result<PathBuf> {
    let root = base_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&root)?;
    Ok(root)
}

/// Evaluates non-zero 7-Zip exit codes (1/2) for partial extraction: accepted only when every
/// stderr line names an entry via `ERROR: ... : <name>` / `WARNING: ... : <name>`, path components
/// are strictly normal (no traversal), no password failure occurred, and at least one healthy file
/// remains in `dest_dir`. Removes failed entries from `dest_dir` and returns their names.
fn accept_seven_zip_partial(code: Option<i32>, err_text: &str, dest_dir: &Path) -> Option<Vec<String>> {
    if !matches!(code, Some(1 | 2)) {
        return None;
    }
    let mut failed: Vec<String> = Vec::new();
    for line in err_text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let rest = line
            .strip_prefix("ERROR: ")
            .or_else(|| line.strip_prefix("WARNING: "))?;
        let (msg, name) = rest.split_once(" : ")?;
        let name = name.trim();
        let safe = !name.is_empty()
            && Path::new(name)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
        if !safe || msg.to_ascii_lowercase().contains("password") {
            return None;
        }
        failed.push(name.to_string());
    }
    if failed.is_empty() {
        return None;
    }
    for name in &failed {
        let _ = std::fs::remove_file(dest_dir.join(name));
    }
    dir_has_any_file(dest_dir).then_some(failed)
}

fn run_extractor_with_cancel(
    backend: &ExternalArchiveBackend,
    archive_path: &Path,
    dest_dir: &Path,
    err_root: &Path,
    cancel: Option<&AtomicBool>,
) -> io::Result<Vec<String>> {
    static ERR_SEQ: AtomicU64 = AtomicU64::new(1);
    let err_seq = ERR_SEQ.fetch_add(1, Ordering::Relaxed);
    let err_log_path = err_root.join(format!(
        "h2n5_ext_err_{}_{err_seq}.log",
        std::process::id()
    ));

    let safe_archive_path = if archive_path.as_os_str().to_string_lossy().starts_with('-') {
        Path::new(".").join(archive_path)
    } else {
        archive_path.to_path_buf()
    };

    let err_file = File::create(&err_log_path)?;
    let mut cmd = match backend {
        ExternalArchiveBackend::SevenZip(bin) => {
            let mut c = Command::new(bin);
            // `-p` with empty password prevents hanging interactively on password-protected archives.
            // `-aou` auto-renames colliding filenames safely without prompting.
            c.arg("x")
                .arg("-y")
                .arg("-bd")
                .arg("-p")
                .arg("-aou")
                .arg(format!("-o{}", dest_dir.display()))
                .arg("--")
                .arg(&safe_archive_path);
            c
        }
        ExternalArchiveBackend::Unrar(bin) => {
            let mut c = Command::new(bin);
            // UnRAR requires a trailing path separator on the destination directory.
            // `-ol-` skips symbolic links during extraction; `--` ends option parsing.
            let mut dest_with_sep = dest_dir.as_os_str().to_os_string();
            let sep = std::path::MAIN_SEPARATOR.to_string();
            if !dest_dir.to_string_lossy().ends_with(std::path::MAIN_SEPARATOR) {
                dest_with_sep.push(&sep);
            }
            c.arg("x")
                .arg("-y")
                .arg("-p-")
                .arg("-idq")
                .arg("-or")
                .arg("-ol-")
                .arg("--")
                .arg(&safe_archive_path)
                .arg(dest_with_sep);
            c
        }
        ExternalArchiveBackend::Bsdtar(bin) => {
            let mut c = Command::new(bin);
            c.arg("-xf")
                .arg(&safe_archive_path)
                .arg("-C")
                .arg(dest_dir);
            c
        }
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(err_file));
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|e| {
        let _ = std::fs::remove_file(&err_log_path);
        io::Error::new(
            e.kind(),
            format!("failed to start {} for {}: {e}", backend.label(), archive_path.display()),
        )
    })?;

    let started = std::time::Instant::now();
    const MAX_EXTRACT_TIMEOUT: Duration = Duration::from_secs(3600);
    let status = loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&err_log_path);
            return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
        }
        if started.elapsed() > MAX_EXTRACT_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&err_log_path);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "{} timed out after {}s extracting {}",
                    backend.label(),
                    MAX_EXTRACT_TIMEOUT.as_secs(),
                    archive_path.display()
                ),
            ));
        }
        match child.try_wait()? {
            Some(st) => break st,
            None => std::thread::sleep(Duration::from_millis(35)),
        }
    };

    let err_text = std::fs::read_to_string(&err_log_path).unwrap_or_default();
    let _ = std::fs::remove_file(&err_log_path);

    if status.success() {
        Ok(Vec::new())
    } else if let Some(failed) = matches!(backend, ExternalArchiveBackend::SevenZip(_))
        .then(|| accept_seven_zip_partial(status.code(), &err_text, dest_dir))
        .flatten()
    {
        Ok(failed)
    } else {
        let snippet: String = err_text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(4)
            .collect::<Vec<_>>()
            .join(" | ");
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} failed (code {:?}) on {}: {}",
                backend.label(),
                status.code(),
                archive_path.display(),
                if snippet.is_empty() {
                    "corrupted, unsupported, or password-protected archive".to_string()
                } else {
                    snippet
                }
            ),
        ))
    }
}

fn dir_has_any_file(root: &Path) -> bool {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_file() {
                return true;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    false
}

/// Extract a `.rar` (or fallback `.7z`) archive into a self-cleaning directory inside
/// `extract_base_dir` (defaults to OS temp only when `None`), using the best available local
/// extractor (`7-Zip` -> `UnRAR` -> Windows 11 built-in `bsdtar`).
/// Supports cooperative cancellation via `cancel`.
pub fn extract_external_archive_to_dir(
    archive_path: &Path,
    extract_base_dir: Option<&Path>,
    cancel: Option<&AtomicBool>,
) -> io::Result<ExtractedArchiveDir> {
    static DIR_SEQ: AtomicU64 = AtomicU64::new(1);
    let lower = archive_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_rar = lower.ends_with(".rar");
    let archive_len = std::fs::metadata(archive_path).map(|m| m.len()).unwrap_or(0);
    let backends = available_archive_backends(is_rar);
    if backends.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "не найден распаковщик для {} (установите 7-Zip или WinRAR)",
                archive_path.display()
            ),
        ));
    }

    let root = resolve_extract_root(extract_base_dir)?;
    let mut last_err: Option<io::Error> = None;
    for backend in &backends {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
        }
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = root.join(format!("h2n5_extract_{}_{seq}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        match run_extractor_with_cancel(backend, archive_path, &dir, &root, cancel) {
            Ok(failed_entries) => {
                if archive_len > 0 && !dir_has_any_file(&dir) {
                    let _ = std::fs::remove_dir_all(&dir);
                    last_err = Some(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "{} extracted 0 files from {} (corrupted or unsupported archive)",
                            backend.label(),
                            archive_path.display()
                        ),
                    ));
                    continue;
                }
                return Ok(ExtractedArchiveDir {
                    dir,
                    backend_label: backend.label(),
                    failed_entries,
                });
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(e);
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                last_err = Some(e);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("не удалось распаковать архив {}", archive_path.display()),
        )
    }))
}

fn report_failed_entries<FE: FnMut(&str, &io::Error)>(
    dir: &ExtractedArchiveDir,
    on_entry_err: &mut FE,
) {
    for name in dir.failed_entries() {
        on_entry_err(
            name,
            &io::Error::new(
                io::ErrorKind::InvalidData,
                "entry failed to extract (damaged archive entry)",
            ),
        );
    }
}

/// Extract a `.rar` (or fallback `.7z`) archive into the OS temporary directory.
pub fn extract_external_archive_to_temp(
    archive_path: &Path,
    cancel: Option<&AtomicBool>,
) -> io::Result<ExtractedArchiveDir> {
    extract_external_archive_to_dir(archive_path, None, cancel)
}

fn format_archive_open_err(prefix: &str, err: &dyn std::fmt::Display) -> String {
    let raw = err.to_string();
    let lower = raw.to_ascii_lowercase();
    if lower.contains("password") || lower.contains("encrypt") || lower.contains("decrypt") {
        format!("{prefix}: archive is password protected ({raw})")
    } else {
        format!("{prefix}: {raw}")
    }
}

/// Stream all hands from a `.7z` archive completely in memory using pure-Rust `sevenz-rust2`
/// (zero external `7z.exe`/`tar.exe` dependency and zero temporary disk writes!).
/// Supports LZMA, LZMA2 (solid & multi-block), BCJ/BCJ2, Delta, Deflate, BZip2, PPMd, Zstd,
/// plus nested `.zip`, `.7z`, `.gz`, and `.rar` (extracted inside `extract_base_dir`).
#[allow(clippy::too_many_arguments)]
pub fn stream_hands_from_7z_reader_with_cancel<
    R: Read + Seek,
    F: FnMut(&SourceRef, String),
    FE: FnMut(&str, &io::Error),
>(
    reader: R,
    container_path: &Path,
    inner_prefix: Option<&str>,
    depth: u8,
    extract_base_dir: Option<&Path>,
    cancel: Option<&AtomicBool>,
    on_hand: &mut F,
    on_entry_err: &mut FE,
) -> io::Result<usize> {
    stream_hands_and_summaries_from_7z_reader_with_cancel(
        reader,
        container_path,
        inner_prefix,
        depth,
        extract_base_dir,
        cancel,
        on_hand,
        &mut |_| {},
        on_entry_err,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn stream_hands_and_summaries_from_7z_reader_with_cancel<
    R: Read + Seek,
    F: FnMut(&SourceRef, String),
    FS: FnMut(ParsedTournamentSummary),
    FE: FnMut(&str, &io::Error),
>(
    reader: R,
    container_path: &Path,
    inner_prefix: Option<&str>,
    depth: u8,
    extract_base_dir: Option<&Path>,
    cancel: Option<&AtomicBool>,
    on_hand: &mut F,
    on_summary: &mut FS,
    on_entry_err: &mut FE,
) -> io::Result<usize> {
    if depth > MAX_ZIP_NEST_DEPTH {
        return Ok(0);
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
    }

    let mut archive = SevenZArchiveReader::new(reader, SevenZPassword::empty()).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format_archive_open_err("7z open failed", &e),
        )
    })?;
    // Keep decoding bounded to 1 thread per reader so multi-worker imports never oversubscribe CPU.
    archive.set_thread_count(1);

    let mut total = 0usize;
    let mut cancelled_flag = false;

    let iter_res = archive.for_each_entries_with_decision(|entry, entry_reader| {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            cancelled_flag = true;
            return Ok(EntryDecision::Stop);
        }
        if entry.is_directory() || !entry.has_stream() {
            return Ok(EntryDecision::Continue);
        }
        let raw_name = entry.name().to_owned();
        if is_skippable_entry_name(&raw_name) {
            return Ok(EntryDecision::Continue);
        }
        let full_inner = match inner_prefix {
            Some(p) => format!("{p}::{raw_name}"),
            None => raw_name.clone(),
        };
        let lower = raw_name.to_ascii_lowercase();

        let entry_res = if lower.ends_with(".zip") {
            materialize_seekable_nested(
                entry_reader,
                entry.size(),
                0,
                "zip",
                extract_base_dir,
                cancel,
            )
            .and_then(|seekable| {
                stream_hands_and_summaries_from_zip_reader_in_dir(
                    seekable,
                    container_path,
                    Some(&full_inner),
                    depth + 1,
                    extract_base_dir,
                    cancel,
                    on_hand,
                    on_summary,
                    on_entry_err,
                )
            })
        } else if lower.ends_with(".7z") {
            materialize_seekable_nested(
                entry_reader,
                entry.size(),
                0,
                "7z",
                extract_base_dir,
                cancel,
            )
            .and_then(|seekable| {
                stream_hands_and_summaries_from_7z_reader_with_cancel(
                    seekable,
                    container_path,
                    Some(&full_inner),
                    depth + 1,
                    extract_base_dir,
                    cancel,
                    on_hand,
                    on_summary,
                    on_entry_err,
                )
            })
        } else if is_rar_archive_name(&lower) {
            static NESTED_7Z_RAR_SEQ: AtomicU64 = AtomicU64::new(1);
            let seq = NESTED_7Z_RAR_SEQ.fetch_add(1, Ordering::Relaxed);
            (|| -> io::Result<usize> {
                let root = resolve_extract_root(extract_base_dir)?;
                let tmp_arch = root.join(format!("h2n5_nested_{}_{seq}.rar", std::process::id()));
                let _guard = TempFileGuard(tmp_arch.clone());
                let mut f = File::create(&tmp_arch)?;
                copy_cancellable(entry_reader, &mut f, 0, cancel)?;
                drop(f);
                let extracted =
                    extract_external_archive_to_dir(&tmp_arch, extract_base_dir, cancel)?;
                report_failed_entries(&extracted, on_entry_err);
                stream_hands_and_summaries_from_extracted_dir(
                    extracted.path(),
                    container_path,
                    depth + 1,
                    extract_base_dir,
                    cancel,
                    on_hand,
                    on_summary,
                    on_entry_err,
                )
            })()
        } else if lower.ends_with(".gz") {
            let src_ref = SourceRef::archive_entry(container_path, full_inner.clone());
            let gz = BoundedRead::new(MultiGzDecoder::new(entry_reader), 0);
            split_hands_and_summaries_stream(
                gz,
                |h| on_hand(&src_ref, h),
                |s| on_summary(s.with_buyin_from_file_name(&full_inner)),
            )
        } else {
            let src_ref = SourceRef::archive_entry(container_path, full_inner.clone());
            split_hands_and_summaries_stream(
                BoundedRead::new(entry_reader, 0),
                |h| on_hand(&src_ref, h),
                |s| on_summary(s.with_buyin_from_file_name(&full_inner)),
            )
        };

        match entry_res {
            Ok(n) => {
                total += n;
                Ok(EntryDecision::Continue)
            }
            Err(e)
                if e.kind() == io::ErrorKind::Interrupted
                    && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) =>
            {
                cancelled_flag = true;
                Ok(EntryDecision::Stop)
            }
            Err(e) => {
                on_entry_err(&full_inner, &e);
                Ok(EntryDecision::Continue)
            }
        }
    });

    if cancelled_flag || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
    }
    if let Err(e) = iter_res {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format_archive_open_err("7z decode failed", &e),
        ));
    }

    Ok(total)
}

struct TempFileGuard(PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Seekable reader backed either by an in-memory `Vec<u8>` (for nested archives <= 16 MiB)
/// or by a self-cleaning temp file inside `extract_base_dir` (preventing multi-GB OOM spikes).
enum SpillSeekReader {
    Mem(Cursor<Vec<u8>>),
    Temp {
        reader: BufReader<File>,
        _guard: TempFileGuard,
    },
}

impl Read for SpillSeekReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Mem(c) => c.read(buf),
            Self::Temp { reader, .. } => reader.read(buf),
        }
    }
}

impl Seek for SpillSeekReader {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        match self {
            Self::Mem(c) => c.seek(pos),
            Self::Temp { reader, .. } => reader.seek(pos),
        }
    }
}

fn copy_cancellable(
    src: &mut dyn Read,
    dst: &mut File,
    compressed_hint: u64,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    let mut bounded = BoundedRead::new(src, compressed_hint);
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
        }
        let n = bounded.read(&mut buf)?;
        if n == 0 {
            break;
        }
        std::io::Write::write_all(dst, &buf[..n])?;
    }
    Ok(())
}

fn materialize_seekable_nested(
    reader: &mut dyn Read,
    size_hint: u64,
    compressed_hint: u64,
    ext: &str,
    extract_base_dir: Option<&Path>,
    cancel: Option<&AtomicBool>,
) -> io::Result<SpillSeekReader> {
    static SPILL_SEQ: AtomicU64 = AtomicU64::new(1);

    let mut bounded = BoundedRead::new(reader, compressed_hint);
    if size_hint > NESTED_ARCHIVE_INMEM_LIMIT as u64 {
        let root = resolve_extract_root(extract_base_dir)?;
        let seq = SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = root.join(format!("h2n5_nested_{}_{seq}.{ext}", std::process::id()));
        let guard = TempFileGuard(tmp_path.clone());
        let mut f = File::create(&tmp_path)?;
        copy_cancellable(&mut bounded, &mut f, 0, cancel)?;
        drop(f);
        let rf = File::open(&tmp_path)?;
        return Ok(SpillSeekReader::Temp {
            reader: BufReader::with_capacity(256 * 1024, rf),
            _guard: guard,
        });
    }

    let mut mem = Vec::with_capacity((size_hint as usize).min(2 * 1024 * 1024));
    let mut chunk = vec![0u8; 128 * 1024];
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
        }
        let n = bounded.read(&mut chunk)?;
        if n == 0 {
            return Ok(SpillSeekReader::Mem(Cursor::new(mem)));
        }
        if mem.len().saturating_add(n) > NESTED_ARCHIVE_INMEM_LIMIT {
            let root = resolve_extract_root(extract_base_dir)?;
            let seq = SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = root.join(format!("h2n5_nested_{}_{seq}.{ext}", std::process::id()));
            let guard = TempFileGuard(tmp_path.clone());
            let mut f = File::create(&tmp_path)?;
            std::io::Write::write_all(&mut f, &mem)?;
            drop(mem);
            std::io::Write::write_all(&mut f, &chunk[..n])?;
            copy_cancellable(&mut bounded, &mut f, 0, cancel)?;
            drop(f);
            let rf = File::open(&tmp_path)?;
            return Ok(SpillSeekReader::Temp {
                reader: BufReader::with_capacity(256 * 1024, rf),
                _guard: guard,
            });
        }
        mem.extend_from_slice(&chunk[..n]);
    }
}

/// Stream hands from a `.zip.gz` stream without loading multi-hundred-MB payloads into RAM
/// (spills to a self-cleaning temp file inside `extract_base_dir` if > 16 MiB).
#[allow(clippy::too_many_arguments)]
pub fn stream_hands_from_zip_gz_reader_in_dir<
    R: Read,
    F: FnMut(&SourceRef, String),
    FE: FnMut(&str, &io::Error),
>(
    gz_reader: R,
    container_path: &Path,
    inner_prefix: Option<&str>,
    depth: u8,
    extract_base_dir: Option<&Path>,
    cancel: Option<&AtomicBool>,
    on_hand: &mut F,
    on_entry_err: &mut FE,
) -> io::Result<usize> {
    stream_hands_and_summaries_from_zip_gz_reader_in_dir(
        gz_reader,
        container_path,
        inner_prefix,
        depth,
        extract_base_dir,
        cancel,
        on_hand,
        &mut |_| {},
        on_entry_err,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn stream_hands_and_summaries_from_zip_gz_reader_in_dir<
    R: Read,
    F: FnMut(&SourceRef, String),
    FS: FnMut(ParsedTournamentSummary),
    FE: FnMut(&str, &io::Error),
>(
    mut gz_reader: R,
    container_path: &Path,
    inner_prefix: Option<&str>,
    depth: u8,
    extract_base_dir: Option<&Path>,
    cancel: Option<&AtomicBool>,
    on_hand: &mut F,
    on_summary: &mut FS,
    on_entry_err: &mut FE,
) -> io::Result<usize> {
    let seekable =
        materialize_seekable_nested(&mut gz_reader, 0, 0, "zip", extract_base_dir, cancel)?;
    stream_hands_and_summaries_from_zip_reader_in_dir(
        seekable,
        container_path,
        inner_prefix,
        depth,
        extract_base_dir,
        cancel,
        on_hand,
        on_summary,
        on_entry_err,
    )
}

#[allow(clippy::too_many_arguments)]
fn stream_hands_and_summaries_from_extracted_dir<
    F: FnMut(&SourceRef, String),
    FS: FnMut(ParsedTournamentSummary),
    FE: FnMut(&str, &io::Error),
>(
    extracted_root: &Path,
    container_path: &Path,
    depth: u8,
    extract_base_dir: Option<&Path>,
    cancel: Option<&AtomicBool>,
    on_hand: &mut F,
    on_summary: &mut FS,
    on_entry_err: &mut FE,
) -> io::Result<usize> {
    if depth > MAX_ZIP_NEST_DEPTH {
        return Ok(0);
    }
    const MAX_DIR_DEPTH: usize = 32;
    let canon_root = std::fs::canonicalize(extracted_root)?;
    let mut stack: Vec<(PathBuf, usize)> = vec![(canon_root.clone(), 0)];
    let mut visited: HashSet<PathBuf> = HashSet::new();
    let mut total = 0usize;
    while let Some((dir, dir_depth)) = stack.pop() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
        }
        if dir_depth > MAX_DIR_DEPTH {
            continue;
        }
        let Ok(canon_dir) = std::fs::canonicalize(&dir) else {
            continue;
        };
        if !canon_dir.starts_with(&canon_root) || !visited.insert(canon_dir) {
            continue;
        }
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok().map(|x| x.path()))
            .collect();
        entries.sort();
        let mut subdirs: Vec<(PathBuf, usize)> = Vec::new();
        for p in entries {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
            }
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if is_symlink_or_reparse(&meta) {
                continue;
            }
            let Ok(canon_entry) = std::fs::canonicalize(&p) else {
                continue;
            };
            if !canon_entry.starts_with(&canon_root) {
                continue;
            }
            if meta.is_dir() {
                if dir_depth < MAX_DIR_DEPTH {
                    subdirs.push((p, dir_depth + 1));
                }
            } else if meta.is_file() {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if is_skippable_entry_name(name) {
                    continue;
                }
                let rel = p
                    .strip_prefix(extracted_root)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                let lower = name.to_ascii_lowercase();
                let res = if lower.ends_with(".zip") {
                    File::open(&p).and_then(|file| {
                        stream_hands_and_summaries_from_zip_reader_in_dir(
                            BufReader::new(file),
                            container_path,
                            Some(&rel),
                            depth + 1,
                            extract_base_dir,
                            cancel,
                            on_hand,
                            on_summary,
                            on_entry_err,
                        )
                    })
                } else if lower.ends_with(".7z") {
                    File::open(&p).and_then(|file| {
                        stream_hands_and_summaries_from_7z_reader_with_cancel(
                            BufReader::new(file),
                            container_path,
                            Some(&rel),
                            depth + 1,
                            extract_base_dir,
                            cancel,
                            on_hand,
                            on_summary,
                            on_entry_err,
                        )
                    })
                } else if is_external_archive_name(&lower) {
                    extract_external_archive_to_dir(&p, extract_base_dir, cancel).and_then(
                        |nested| {
                            report_failed_entries(&nested, on_entry_err);
                            stream_hands_and_summaries_from_extracted_dir(
                                nested.path(),
                                container_path,
                                depth + 1,
                                extract_base_dir,
                                cancel,
                                on_hand,
                                on_summary,
                                on_entry_err,
                            )
                        },
                    )
                } else if lower.ends_with(".gz") {
                    File::open(&p).and_then(|file| {
                        let gz = MultiGzDecoder::new(BufReader::new(file));
                        let src_ref = SourceRef::archive_entry(container_path, rel.clone());
                        split_hands_and_summaries_stream(
                            gz,
                            |h| on_hand(&src_ref, h),
                            |s| on_summary(s.with_buyin_from_file_name(&rel)),
                        )
                    })
                } else {
                    File::open(&p).and_then(|file| {
                        let src_ref = SourceRef::archive_entry(container_path, rel.clone());
                        split_hands_and_summaries_stream(
                            BufReader::with_capacity(256 * 1024, file),
                            |h| on_hand(&src_ref, h),
                            |s| on_summary(s.with_buyin_from_file_name(&rel)),
                        )
                    })
                };
                match res {
                    Ok(n) => total += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) => {
                        return Err(e);
                    }
                    Err(e) => on_entry_err(&rel, &e),
                }
            }
        }
        for sd in subdirs.into_iter().rev() {
            stack.push(sd);
        }
    }
    Ok(total)
}

#[allow(clippy::too_many_arguments)]
pub fn stream_hands_from_zip_reader_in_dir<
    R: Read + Seek,
    F: FnMut(&SourceRef, String),
    FE: FnMut(&str, &io::Error),
>(
    reader: R,
    container_path: &Path,
    inner_prefix: Option<&str>,
    depth: u8,
    extract_base_dir: Option<&Path>,
    cancel: Option<&AtomicBool>,
    on_hand: &mut F,
    on_entry_err: &mut FE,
) -> io::Result<usize> {
    stream_hands_and_summaries_from_zip_reader_in_dir(
        reader,
        container_path,
        inner_prefix,
        depth,
        extract_base_dir,
        cancel,
        on_hand,
        &mut |_| {},
        on_entry_err,
    )
}

/// Stream all hands and tournament summaries from a `.zip` archive (recursing into nested `.zip`, `.7z`, `.gz`, `.rar` entries).
#[allow(clippy::too_many_arguments)]
pub fn stream_hands_and_summaries_from_zip_reader_in_dir<
    R: Read + Seek,
    F: FnMut(&SourceRef, String),
    FS: FnMut(ParsedTournamentSummary),
    FE: FnMut(&str, &io::Error),
>(
    reader: R,
    container_path: &Path,
    inner_prefix: Option<&str>,
    depth: u8,
    extract_base_dir: Option<&Path>,
    cancel: Option<&AtomicBool>,
    on_hand: &mut F,
    on_summary: &mut FS,
    on_entry_err: &mut FE,
) -> io::Result<usize> {
    if depth > MAX_ZIP_NEST_DEPTH {
        return Ok(0);
    }
    let mut archive = ZipArchive::new(reader).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format_archive_open_err("zip open failed", &e),
        )
    })?;
    let mut total = 0usize;

    for i in 0..archive.len() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
        }
        let mut entry = match archive.by_index(i) {
            Ok(e) => e,
            Err(e) => {
                let io_err = io::Error::new(
                    io::ErrorKind::InvalidData,
                    format_archive_open_err(&format!("zip entry {i} failed"), &e),
                );
                let label = inner_prefix
                    .map(|p| format!("{p}::entry#{i}"))
                    .unwrap_or_else(|| format!("entry#{i}"));
                on_entry_err(&label, &io_err);
                continue;
            }
        };
        if entry.is_dir() {
            continue;
        }
        let raw_name = match entry.name() {
            Ok(name) => name.into_owned(),
            Err(e) => {
                let io_err = io::Error::new(
                    io::ErrorKind::InvalidData,
                    format_archive_open_err(&format!("zip entry {i} name decode failed"), &e),
                );
                let label = inner_prefix
                    .map(|p| format!("{p}::entry#{i}"))
                    .unwrap_or_else(|| format!("entry#{i}"));
                on_entry_err(&label, &io_err);
                continue;
            }
        };
        if is_skippable_entry_name(&raw_name) {
            continue;
        }
        let full_inner = match inner_prefix {
            Some(p) => format!("{p}::{raw_name}"),
            None => raw_name.clone(),
        };
        let lower = raw_name.to_ascii_lowercase();

        let entry_res = if lower.ends_with(".zip") {
            let sz = entry.size();
            let csz = entry.compressed_size();
            materialize_seekable_nested(&mut entry, sz, csz, "zip", extract_base_dir, cancel).and_then(
                |seekable| {
                    stream_hands_and_summaries_from_zip_reader_in_dir(
                        seekable,
                        container_path,
                        Some(&full_inner),
                        depth + 1,
                        extract_base_dir,
                        cancel,
                        on_hand,
                        on_summary,
                        on_entry_err,
                    )
                },
            )
        } else if lower.ends_with(".7z") {
            let sz = entry.size();
            let csz = entry.compressed_size();
            materialize_seekable_nested(&mut entry, sz, csz, "7z", extract_base_dir, cancel).and_then(
                |seekable| {
                    stream_hands_and_summaries_from_7z_reader_with_cancel(
                        seekable,
                        container_path,
                        Some(&full_inner),
                        depth + 1,
                        extract_base_dir,
                        cancel,
                        on_hand,
                        on_summary,
                        on_entry_err,
                    )
                },
            )
        } else if is_external_archive_name(&lower) {
            static NESTED_SEQ: AtomicU64 = AtomicU64::new(1);
            let seq = NESTED_SEQ.fetch_add(1, Ordering::Relaxed);
            (|| -> io::Result<usize> {
                let csz = entry.compressed_size();
                let root = resolve_extract_root(extract_base_dir)?;
                let tmp_arch = root.join(format!("h2n5_nested_{}_{seq}.rar", std::process::id()));
                let _guard = TempFileGuard(tmp_arch.clone());
                let mut f = File::create(&tmp_arch)?;
                copy_cancellable(&mut entry, &mut f, csz, cancel)?;
                drop(f);
                let extracted =
                    extract_external_archive_to_dir(&tmp_arch, extract_base_dir, cancel)?;
                report_failed_entries(&extracted, on_entry_err);
                stream_hands_and_summaries_from_extracted_dir(
                    extracted.path(),
                    container_path,
                    depth + 1,
                    extract_base_dir,
                    cancel,
                    on_hand,
                    on_summary,
                    on_entry_err,
                )
            })()
        } else if lower.ends_with(".gz") {
            let csz = entry.compressed_size();
            split_sniffed_archive_stream(
                BoundedRead::new(MultiGzDecoder::new(entry), csz),
                container_path,
                &full_inner,
                on_hand,
                on_summary,
                on_entry_err,
            )
        } else {
            let csz = entry.compressed_size();
            split_sniffed_archive_stream(
                BoundedRead::new(entry, csz),
                container_path,
                &full_inner,
                on_hand,
                on_summary,
                on_entry_err,
            )
        };

        match entry_res {
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) => {
                return Err(e);
            }
            Err(e) => on_entry_err(&full_inner, &e),
        }
    }

    Ok(total)
}

/// Stream all hands from a `.zip` archive (recursing into nested `.zip`, `.7z`, `.gz`, `.rar` entries),
/// supporting cooperative cancellation and non-fatal per-entry error callbacks (zero silent drops).
pub fn stream_hands_from_zip_reader_with_cancel<
    R: Read + Seek,
    F: FnMut(&SourceRef, String),
    FE: FnMut(&str, &io::Error),
>(
    reader: R,
    container_path: &Path,
    inner_prefix: Option<&str>,
    depth: u8,
    cancel: Option<&AtomicBool>,
    on_hand: &mut F,
    on_entry_err: &mut FE,
) -> io::Result<usize> {
    stream_hands_from_zip_reader_in_dir(
        reader,
        container_path,
        inner_prefix,
        depth,
        None,
        cancel,
        on_hand,
        on_entry_err,
    )
}

fn check_archive_first_err(total: usize, first_err: Option<io::Error>) -> io::Result<usize> {
    if let Some(err) = first_err {
        if total == 0 || err.to_string().contains("decompressed archive entry exceeded") {
            return Err(err);
        }
    }
    Ok(total)
}

/// Stream all hands from a `.zip` archive (recursing into nested `.zip`, `.gz`, `.rar`, `.7z` entries).
pub fn stream_hands_from_zip_reader<R: Read + Seek, F: FnMut(&SourceRef, String)>(
    reader: R,
    container_path: &Path,
    inner_prefix: Option<&str>,
    depth: u8,
    on_hand: &mut F,
) -> io::Result<usize> {
    let mut first_err: Option<io::Error> = None;
    let total = stream_hands_from_zip_reader_with_cancel(
        reader,
        container_path,
        inner_prefix,
        depth,
        None,
        on_hand,
        &mut |name: &str, e: &io::Error| {
            if first_err.is_none() {
                first_err = Some(io::Error::new(e.kind(), format!("{name}: {e}")));
            }
        },
    )?;
    check_archive_first_err(total, first_err)
}

struct CancelReader<'a, R> {
    inner: R,
    cancel: Option<&'a AtomicBool>,
    reads: usize,
}

impl<'a, R: Read> Read for CancelReader<'a, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.reads == 0 || (self.reads & 63) == 0 {
            if self.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
            }
        }
        self.reads = self.reads.wrapping_add(1);
        self.inner.read(buf)
    }
}

/// Stream all hands from a single file (`.txt`, `.xml`, `.gz`, `.zip`, `.rar`, `.7z`, including nested archives).
pub fn stream_hands_from_file<F: FnMut(&SourceRef, String)>(
    path: &Path,
    mut on_hand: F,
) -> io::Result<usize> {
    stream_hands_from_file_ref_with_cancel(path, None, &mut on_hand)
}

fn stream_hands_from_file_ref_with_cancel<F: FnMut(&SourceRef, String)>(
    path: &Path,
    cancel: Option<&AtomicBool>,
    on_hand: &mut F,
) -> io::Result<usize> {
    let mut first_err: Option<io::Error> = None;
    let total = stream_hands_from_file_ref_core(path, cancel, on_hand, &mut |name, e| {
        if first_err.is_none() {
            first_err = Some(io::Error::new(e.kind(), format!("{name}: {e}")));
        }
    })?;
    check_archive_first_err(total, first_err)
}

fn stream_hands_from_file_ref_core<F: FnMut(&SourceRef, String), FE: FnMut(&str, &io::Error)>(
    path: &Path,
    cancel: Option<&AtomicBool>,
    on_hand: &mut F,
    on_entry_err: &mut FE,
) -> io::Result<usize> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
    }
    let lower = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if lower.ends_with(".zip") {
        let file = File::open(path)?;
        return stream_hands_from_zip_reader_with_cancel(
            BufReader::new(file),
            path,
            None,
            0,
            cancel,
            on_hand,
            on_entry_err,
        );
    }
    if lower.ends_with(".7z") {
        let file = File::open(path)?;
        return stream_hands_from_7z_reader_with_cancel(
            BufReader::new(file),
            path,
            None,
            0,
            None,
            cancel,
            on_hand,
            on_entry_err,
        );
    }
    if is_external_archive_name(&lower) {
        let extracted = extract_external_archive_to_temp(path, cancel)?;
        report_failed_entries(&extracted, on_entry_err);
        return stream_hands_and_summaries_from_extracted_dir(
            extracted.path(),
            path,
            0,
            None,
            cancel,
            on_hand,
            &mut |_| {},
            on_entry_err,
        );
    }
    if lower.ends_with(".gz") {
        let file = File::open(path)?;
        let gz = MultiGzDecoder::new(BufReader::new(CancelReader {
            inner: file,
            cancel,
            reads: 0,
        }));
        if lower.ends_with(".zip.gz") {
            return stream_hands_from_zip_gz_reader_in_dir(
                gz,
                path,
                None,
                0,
                None,
                cancel,
                on_hand,
                on_entry_err,
            );
        }
        let src_ref = SourceRef::file(path);
        return split_hands_stream(gz, |h| on_hand(&src_ref, h));
    }

    let file = File::open(path)?;
    let src_ref = SourceRef::file(path);
    split_hands_stream(
        BufReader::with_capacity(
            256 * 1024,
            CancelReader {
                inner: file,
                cancel,
                reads: 0,
            },
        ),
        |h| on_hand(&src_ref, h),
    )
}

/// Stream all hands from a file or recursively from a directory (sorted deterministically).
pub fn stream_hands_from_path<F: FnMut(&SourceRef, String)>(
    path: &Path,
    on_hand: F,
) -> io::Result<usize> {
    stream_hands_from_path_with_cancel(path, None, on_hand)
}

/// Stream all hands from a file or directory with symlink/cycle protection, bounded depth, and cancellation.
pub fn stream_hands_from_path_with_cancel<F: FnMut(&SourceRef, String)>(
    path: &Path,
    cancel: Option<&AtomicBool>,
    mut on_hand: F,
) -> io::Result<usize> {
    let mut first_err: Option<io::Error> = None;
    let total = stream_hands_from_path_with_errors(
        path,
        cancel,
        &mut on_hand,
        &mut |name: &str, e: &io::Error| {
            if first_err.is_none() {
                first_err = Some(io::Error::new(e.kind(), format!("{name}: {e}")));
            }
        },
    )?;
    check_archive_first_err(total, first_err)
}

/// Stream all hands from a file or directory while reporting every failing archive entry even when
/// other entries in the same container succeed.
pub fn stream_hands_from_path_with_errors<
    F: FnMut(&SourceRef, String),
    FE: FnMut(&str, &io::Error),
>(
    path: &Path,
    cancel: Option<&AtomicBool>,
    mut on_hand: F,
    mut on_entry_err: FE,
) -> io::Result<usize> {
    const MAX_DIR_DEPTH: usize = 32;
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
    }
    if path.is_file() {
        return stream_hands_from_file_ref_core(path, cancel, &mut on_hand, &mut on_entry_err);
    }
    let mut visited: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(path.to_path_buf(), 0usize)];
    let mut total = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
        }
        let canon = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if !visited.insert(canon) {
            continue;
        }
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok().map(|x| x.path()))
            .collect();
        entries.sort();
        for p in entries {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
            }
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if depth < MAX_DIR_DEPTH {
                    stack.push((p, depth + 1));
                }
            } else if meta.is_file() {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !is_skippable_entry_name(name) {
                    total += stream_hands_from_file_ref_core(&p, cancel, &mut on_hand, &mut on_entry_err)?;
                }
            }
        }
    }
    Ok(total)
}

/// Parse a batch of raw hand strings in parallel using a bounded Rayon thread pool
/// (clamped to `1..=8` threads to respect host CPU budgets).
pub fn parse_hands_parallel(
    raw_hands: &[String],
    max_threads: usize,
) -> Vec<Result<RawParsedHand, QuarantineReason>> {
    let threads = max_threads.clamp(1, 8);
    if raw_hands.len() < 64 || threads == 1 {
        return raw_hands.iter().map(|h| crate::parse_hand_auto(h)).collect();
    }
    match rayon::ThreadPoolBuilder::new().num_threads(threads).build() {
        Ok(pool) => pool.install(|| {
            raw_hands
                .par_iter()
                .map(|h| crate::parse_hand_auto(h))
                .collect()
        }),
        Err(_) => raw_hands.iter().map(|h| crate::parse_hand_auto(h)).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    #[test]
    fn decodes_utf8_bom_utf16le_utf16be_and_win1252() {
        // UTF-8 BOM + CRLF
        let u8_bom = b"\xEF\xBB\xBFCoinPoker Hand #1\r\nLine 2\rLine 3";
        assert_eq!(decode_text_bytes(u8_bom), "CoinPoker Hand #1\nLine 2\nLine 3");

        // UTF-16LE with BOM
        let sample = "PokerStars Hand #42\r\nTable 'T1'";
        let mut le = vec![0xFF, 0xFE];
        for u in sample.encode_utf16() {
            le.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode_text_bytes(&le), "PokerStars Hand #42\nTable 'T1'");

        // UTF-16BE with BOM
        let mut be = vec![0xFE, 0xFF];
        for u in sample.encode_utf16() {
            be.extend_from_slice(&u.to_be_bytes());
        }
        assert_eq!(decode_text_bytes(&be), "PokerStars Hand #42\nTable 'T1'");

        // Windows-1252 (0x80 = €)
        let w1252 = b"Winamax Poker - buyIn: 18\x80 + 2\x80\r\n";
        assert_eq!(decode_text_bytes(w1252), "Winamax Poker - buyIn: 18€ + 2€\n");
    }

    #[test]
    fn streaming_lines_cross_chunks_without_losing_text_or_limits() {
        let chunk = StreamingLineReader::<&[u8]>::CHUNK_SIZE;
        let first = "a".repeat(chunk - 1);
        let second = "b".repeat(chunk - 2);
        // First boundary splits CRLF, second splits the UTF-8 euro symbol.
        let input = format!("{first}\r\n{second}€\n\nlast");
        let mut lines = StreamingLineReader::new(input.as_bytes());
        let mut scratch = String::new();
        assert_eq!(lines.read_line(&mut scratch).unwrap(), Some(first.as_str()));
        assert_eq!(lines.read_line(&mut scratch).unwrap().unwrap(), format!("{second}€"));
        assert_eq!(lines.read_line(&mut scratch).unwrap(), Some(""));
        assert_eq!(lines.read_line(&mut scratch).unwrap(), Some("last"));
        assert_eq!(lines.read_line(&mut scratch).unwrap(), None);

        let long = "z".repeat(MAX_SINGLE_LINE_BYTES);
        let input = format!("{long}\n{long}!\n");
        let mut lines = StreamingLineReader::new(input.as_bytes());
        assert_eq!(lines.read_line(&mut scratch).unwrap(), Some(long.as_str()));
        assert_eq!(lines.read_line(&mut scratch).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn splits_all_room_formats_and_merges_888_headers() {
        let mixed = "\
#Game No : 100
***** 888poker Hand History for Game 100 *****
body888a

#Game No : 101
*****  Hand History for Game 101 *****
body888b

CoinPoker Hand #200: NLH (1/2) 2026/11/22 12:00:00 +03
bodyCoin

PokerStars Zoom Hand #300: Hold'em No Limit ($1/$2 USD)
bodyPS

ClawPoker Hand #301: Hold'em No Limit ($1/$2 USD)
bodyClaw

Poker Hand #TM400: Tournament #1
bodyGG

Game Hand #500 - Holdem(No Limit)
bodyWPN

Winamax Poker - Tournament \"T\" buyIn: 10€ + 1€ level: 1 - HandId: #600-1-1
bodyWMX

============================== 700 ==============================

Hand Detail
#700 · PLO5
bodyClubGG
";
        let hands = split_hands_str(mixed);
        assert_eq!(hands.len(), 9);
        assert!(hands[0].starts_with("#Game No : 100\n***** 888poker"));
        assert!(hands[1].starts_with("#Game No : 101\n*****  Hand History"));
        assert!(hands[2].starts_with("CoinPoker Hand #200"));
        assert!(hands[3].starts_with("PokerStars Zoom Hand #300"));
        assert!(hands[4].starts_with("ClawPoker Hand #301"));
        assert!(hands[5].starts_with("Poker Hand #TM400"));
        assert!(hands[6].starts_with("Game Hand #500"));
        assert!(hands[7].starts_with("Winamax Poker - "));
        assert!(hands[8].contains("Hand Detail\n#700"));

        let wmx_summary = "\
Winamax Poker - Tournament summary : SPACE COMMANDO(1188489470) - Late Registration
Player : player1972
Buy-In : 2€ + 2.50€ + 0.50€
Registered players : 2205
";
        assert!(
            split_hands_str(wmx_summary).is_empty(),
            "Winamax Tournament summary must not be emitted as a hand"
        );
    }

    #[test]
    fn splits_ipoker_xml_preserving_session_general() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<session sessioncode="999">
  <general>
    <nickname>HeroNick</nickname>
    <currency>EUR</currency>
  </general>
  <game gamecode="1001"><general><smallblind>10</smallblind></general></game>
  <game gamecode="1002"><general><smallblind>20</smallblind></general></game>
</session>"#;
        let hands = split_hands_str(xml);
        assert_eq!(hands.len(), 2);
        assert!(hands[0].contains("<nickname>HeroNick</nickname>"));
        assert!(hands[0].contains("gamecode=\"1001\""));
        assert!(hands[1].contains("<nickname>HeroNick</nickname>"));
        assert!(hands[1].contains("gamecode=\"1002\""));
    }

    #[test]
    fn streams_nested_zip_and_gz_with_utf16() {
        // Inner UTF-16LE text inside inner.zip, plus a .gz entry, inside outer.zip
        let inner_txt = "PokerStars Hand #1: Hold'em No Limit ($1/$2 USD)\r\nline\r\n\r\nPokerStars Hand #2: Hold'em No Limit ($1/$2 USD)\r\nline2\r\n";
        let mut utf16 = vec![0xFFu8, 0xFE];
        for u in inner_txt.encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }

        let mut inner_zip_buf = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut inner_zip_buf);
            zw.start_file("nested.txt", SimpleFileOptions::default()).unwrap();
            zw.write_all(&utf16).unwrap();
            zw.finish().unwrap();
        }

        let mut gz_enc = GzEncoder::new(Vec::new(), Compression::default());
        gz_enc
            .write_all(b"CoinPoker Hand #99: NLH (1/2) 2026/11/22 10:00:00 +03\nbody\n")
            .unwrap();
        let gz_bytes = gz_enc.finish().unwrap();

        let mut outer_zip_buf = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut outer_zip_buf);
            zw.start_file("sub/inner.zip", SimpleFileOptions::default()).unwrap();
            zw.write_all(inner_zip_buf.get_ref()).unwrap();
            zw.start_file("sub/coin.txt.gz", SimpleFileOptions::default()).unwrap();
            zw.write_all(&gz_bytes).unwrap();
            zw.finish().unwrap();
        }

        outer_zip_buf.set_position(0);
        let mut collected = Vec::new();
        let n = stream_hands_from_zip_reader(
            outer_zip_buf,
            Path::new("outer.zip"),
            None,
            0,
            &mut |src, h| collected.push((src.inner_path.clone().unwrap(), h)),
        )
        .unwrap();

        assert_eq!(n, 3);
        assert_eq!(collected[0].0, "sub/inner.zip::nested.txt");
        assert!(collected[0].1.starts_with("PokerStars Hand #1"));
        assert!(collected[1].1.starts_with("PokerStars Hand #2"));
        assert_eq!(collected[2].0, "sub/coin.txt.gz");
        assert!(collected[2].1.starts_with("CoinPoker Hand #99"));

        let raw_batch: Vec<String> = collected.into_iter().map(|(_, h)| h).collect();
        let res = parse_hands_parallel(&raw_batch, 2);
        assert_eq!(res.len(), 3);
    }

    #[test]
    fn rejects_binary_and_oversized_single_line_streams_without_oom() {
        // 1. Binary stream with NUL bytes masquerading as text must fail fast as InvalidData
        let mut bin = b"PokerStars Hand #1: fake header\n".to_vec();
        bin.extend(std::iter::repeat_n(0u8, 1024));
        let err = split_hands_stream(Cursor::new(bin), |_| {}).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // 2. Single line > 128 KiB without newline must fail fast as InvalidData
        let giant_line = vec![b'A'; MAX_SINGLE_LINE_BYTES + 4096];
        let err2 = split_hands_stream(Cursor::new(giant_line), |_| {}).unwrap_err();
        assert_eq!(err2.kind(), io::ErrorKind::InvalidData);

        // 3. Hand block > 512 KiB with many lines is capped cleanly without unbounded RAM growth
        let mut huge_hand = String::from("PokerStars Hand #777: Hold'em No Limit ($1/$2)\n");
        let filler = "x".repeat(4000) + "\n";
        for _ in 0..200 {
            huge_hand.push_str(&filler);
        }
        let mut out = Vec::new();
        let n = split_hands_stream(Cursor::new(huge_hand.as_bytes()), |h| out.push(h)).unwrap();
        assert_eq!(n, 1);
        assert!(out[0].len() <= MAX_SINGLE_HAND_BYTES);
    }

    #[test]
    fn streams_real_rar5_with_nested_zip_if_present() {
        let Ok(rar_env) = std::env::var("PD_TEST_RAR_PATH") else {
            return;
        };
        let rar_path = Path::new(&rar_env);
        if !rar_path.exists() {
            return;
        }
        assert!(!available_archive_backends(true).is_empty());
        let mut count = 0usize;
        let mut sample_first = String::new();
        let n = stream_hands_from_file(rar_path, |_src, h| {
            if count == 0 {
                sample_first = h.lines().next().unwrap_or("").to_string();
            }
            count += 1;
        })
        .expect("RAR5 extraction must succeed");
        assert_eq!(n, count);
        assert!(
            n >= 100,
            "expected hundreds of hands inside GG.rar (including nested zip), got {n}"
        );
        assert!(
            !sample_first.is_empty(),
            "first extracted hand from GG.rar should have non-empty header"
        );
    }

    #[test]
    fn streams_real_solid_lzma2_7z_natively_with_zero_temp_files() {
        let Ok(sevenz_env) = std::env::var("PD_TEST_7Z_PATH") else {
            return;
        };
        let p = Path::new(&sevenz_env);
        if !p.exists() {
            return;
        }
        // Use an isolated extract dir so parallel RAR5 tests never race on OS temp dir counts
        let isolated_tmp = std::env::temp_dir().join(format!(
            "pd_7z_zero_temp_check_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&isolated_tmp);

        let mut count = 0usize;
        let mut entry_errs = Vec::new();
        let file = File::open(p).unwrap();
        let n = stream_hands_from_7z_reader_with_cancel(
            BufReader::with_capacity(512 * 1024, file),
            p,
            None,
            0,
            Some(&isolated_tmp),
            None,
            &mut |_src, _h| {
                count += 1;
            },
            &mut |name, e| {
                entry_errs.push(format!("{name}: {e}"));
            },
        )
        .expect("pure-Rust sevenz-rust2 must decode solid LZMA2:26 AUGUST_IPOKER.7z without 7z.exe or tar.exe");

        let created_any_temp = isolated_tmp.exists();
        let _ = std::fs::remove_dir_all(&isolated_tmp);

        assert!(
            !created_any_temp,
            "native .7z streaming MUST write ZERO temp files/dirs"
        );
        assert!(entry_errs.is_empty(), "unexpected 7z entry errors: {entry_errs:?}");
        assert_eq!(n, count);
        assert!(
            n >= 100_000,
            "expected >100k hands in AUGUST_IPOKER.7z, got {n}"
        );
    }

    #[test]
    fn wave4_stream_hands_from_path_with_cancel_stops_promptly() {
        let dir = std::env::temp_dir().join(format!("pd_archive_cancel_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let two_hands = "PokerStars Hand #1001: Hold'em No Limit ($0.50/$1.00)\nTable 'A' 6-max\n\n\nPokerStars Hand #1002: Hold'em No Limit ($0.50/$1.00)\nTable 'A' 6-max\n";
        std::fs::write(dir.join("a.txt"), two_hands).unwrap();
        std::fs::write(dir.join("b.txt"), two_hands).unwrap();

        let pre_cancel = std::sync::atomic::AtomicBool::new(true);
        let err1 = stream_hands_from_path_with_cancel(&dir, Some(&pre_cancel), |_, _| {})
            .expect_err("pre-cancelled traversal must fail");
        assert_eq!(err1.kind(), io::ErrorKind::Interrupted);

        let mid_cancel = std::sync::atomic::AtomicBool::new(false);
        let mut count = 0usize;
        let err2 = stream_hands_from_path_with_cancel(&dir, Some(&mid_cancel), |_, _| {
            count += 1;
            if count == 1 {
                mid_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        })
        .expect_err("mid-traversal cancellation must stop before reading remaining files");
        assert_eq!(err2.kind(), io::ErrorKind::Interrupted);
        assert!(count >= 1 && count < 4, "expected early cancel stop (< 4 hands), got {count}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn splits_chico_wptglobal_h2n4_ignores_nick_and_emits_unclosed_xml() {
        let txt = "\
Chico Network Hand #1001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/01/01 12:00:00 UTC
Seat 1: WPT Shark (100 in chips)
WPT Shark: bets $2

WPTGlobal Hand #1002: Hold'em No Limit ($0.50/$1.00 USD) - 2026/01/01 12:01:00 UTC
body2

Pokerdom Hand #1003: Hold'em No Limit (10/20) - 2026/01/01 12:02:00 UTC
SPMA_bad_nick_line_ignored_as_boundary
body3
";
        let hands = split_hands_str(txt);
        assert_eq!(hands.len(), 3, "must split Chico Network, WPTGlobal, and H2N4 without splitting on 'WPT Shark:' or 'SPMA_'");
        assert!(hands[0].contains("WPT Shark: bets $2"));
        assert!(hands[1].starts_with("WPTGlobal Hand #1002"));
        assert!(hands[2].starts_with("Pokerdom Hand #1003"));

        let truncated_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<session sessioncode="77">
  <general><nickname>Hero1</nickname></general>
  <game gamecode="555"><general><smallblind>10</smallblind></general>"#;
        let xml_hands = split_hands_str(truncated_xml);
        assert_eq!(xml_hands.len(), 1, "unclosed XML <game> must be emitted for quarantine instead of dropped");
        assert!(xml_hands[0].contains("gamecode=\"555\""));
    }

    #[test]
    fn splits_midline_glued_headers_for_ps_gg_888_without_breaking_chat() {
        let glued_ps = "\
PokerStars Hand #254268039934: Tournament #3865445001, $10+$1 USD Hold'em No Limit - Level I (10/20) - 2025/01/08 15:45:00 ET
Table '3865445001 1' 6-max Seat #1 is the button
Seat 1: Hero (1500 in chips)
Seat 2: Villain (1500 in chips)
Hero: posts small blind 10
Villain: posts big blind 20
*** HOLE CARDS ***
Dealt to Hero [As Kd]
Hero: raises 30 to 40
Villain: calls 20
*** FLOP *** [3d 3c Qs]
Villain: checks
Hero: bets 30
Villain: folds
Uncalled bet (30) returned to Hero
Hero collected 80 from pot
*** SUMMARY ***
Total pot 80 | Rake 0
Board [3d 3c Qs]PokerStars Hand #254268284323: Tournament #3865445001, $10+$1 USD Hold'em No Limit - Level I (10/20) - 2025/01/08 15:50:23 ET
Table '3865445001 1' 6-max Seat #2 is the button
Seat 1: Hero (1540 in chips)
Seat 2: Villain (1460 in chips)
Villain: posts small blind 10
Hero: posts big blind 20
*** HOLE CARDS ***
Dealt to Hero [Ah Kh]
Villain: raises 30 to 40
Hero: calls 20
*** FLOP *** [6s Td 6d]
Hero: checks
Villain: checks
*** TURN *** [6s Td 6d] [4c]
Hero: checks
Villain: checks
*** RIVER *** [6s Td 6d 4c] [2d]
Hero: bets 40
Villain: folds
Uncalled bet (40) returned to Hero
Hero collected 80 from pot
*** SUMMARY ***
Total pot 80 | Rake 0
Board [6s Td 6d 4c 2d]
";
        let hands = split_hands_str(glued_ps);
        assert_eq!(hands.len(), 2, "must split glued PS header after Board [...]");
        let p1 = crate::parse_hand_auto(&hands[0]).expect("parse first glued PS hand");
        let p2 = crate::parse_hand_auto(&hands[1]).expect("parse second glued PS hand");
        assert_eq!(p1.room_hand_id, "254268039934");
        assert_eq!(p2.room_hand_id, "254268284323");
        assert_eq!(p1.boards.lens[0], 3, "hand 1 must keep its flop [3d 3c Qs], not inherit hand 2 board");
        assert_eq!(p2.boards.lens[0], 5, "hand 2 must parse full 5-card board");

        // Glued GGPoker alphanumeric ID (#HD12345:), glued 888 (#Game No : & banner),
        // glued Winamax (HandId: #), glued ClubGG banner (==========), + chat non-split
        let glued_mixed = "\
Poker Hand #HD1001: Hold'em No Limit ($0.50/$1.00) - 2026/01/01 12:00:00
Villain said, \"PokerStars Hand #999999: funny joke\"
body1Poker Hand #HD1002: Hold'em No Limit ($0.50/$1.00) - 2026/01/01 12:01:00
body2#Game No : 888001
***** 888poker Hand History for Game 888001 *****
body3***** 888poker Hand History for Game 888002 *****
body4Winamax Poker - Tournament \"T\" buyIn: 10€ + 1€ level: 1 - HandId: #600-1-1 - Holdem no limit (50/100) - 2026/01/01 12:02:00 UTC
body5========== 1894398830 ==========
Hand Detail
body6
";
        let mixed_hands = split_hands_str(glued_mixed);
        assert_eq!(mixed_hands.len(), 6, "must split all glued formats without splitting inside chat quote: {mixed_hands:#?}");
        assert!(mixed_hands[0].contains("Villain said, \"PokerStars Hand #999999: funny joke\""));
        assert!(mixed_hands[1].starts_with("Poker Hand #HD1002:"));
        assert!(mixed_hands[2].starts_with("#Game No : 888001"));
        assert!(mixed_hands[2].contains("***** 888poker Hand History for Game 888001 *****"));
        assert!(mixed_hands[3].starts_with("***** 888poker Hand History for Game 888002 *****"));
        assert!(mixed_hands[4].starts_with("Winamax Poker - Tournament"));
        assert!(mixed_hands[5].starts_with("========== 1894398830 =========="));
        assert!(mixed_hands[5].contains("\nHand Detail\n"));

        // GG Tournament Summary text stream produces 0 hands and exact ParsedTournamentSummary
        let gg_sum_txt = "\
Tournament #326024665, Spin&Gold #4, Hold'em No Limit
Buy-in: $50
3 Players
Total Prize Pool: $150
Tournament started 2026/11/09 05:00:00
1st : Hero, $150
You finished in 1st place.
";
        let mut got_hands = Vec::new();
        let mut got_summaries = Vec::new();
        let n_h = split_hands_and_summaries_stream(
            Cursor::new(gg_sum_txt.as_bytes()),
            |h| got_hands.push(h),
            |s| got_summaries.push(s),
        )
        .unwrap();
        assert_eq!(n_h, 0);
        assert!(got_hands.is_empty());
        assert_eq!(got_summaries.len(), 1);
        assert_eq!(got_summaries[0].tournament_id, "326024665");
        assert_eq!(got_summaries[0].total_prize_pool_cents, Some(15000));
        assert_eq!(got_summaries[0].multiplier_x100, Some(300));
    }

    #[test]
    fn splits_ipoker_session_propagates_previous_blinds_when_ante_allin_omits_sb_and_bb() {
        let xml = r#"<session sessioncode="777">
<general><nickname>Hero</nickname><tournamentcode>T7</tournamentcode><tournamentname>Twister 5</tournamentname><gametype>Holdem NL</gametype><buyin>5</buyin><currency>EUR</currency><tablesize>3</tablesize></general>
<game gamecode="1001"><general><startdate>2026-01-01 12:00:00</startdate><players>
<player seat="1" name="Hero" chips="1490" dealer="1" win="90" bet="35"/>
<player seat="2" name="V1" chips="60" dealer="0" win="0" bet="60"/>
</players></general>
<round no="0"><action no="1" player="Hero" type="15" sum="10"/><action no="2" player="V1" type="15" sum="10"/><action no="3" player="Hero" type="1" sum="25"/><action no="4" player="V1" type="2" sum="50"/></round>
<round no="1"><cards type="Pocket" player="Hero">SA HK</cards><cards type="Pocket" player="V1">C2 D7</cards></round>
<round no="2"><cards type="Flop">D2 H7 S9</cards></round>
<round no="3"><cards type="Turn">C4</cards></round>
<round no="4"><cards type="River">HT</cards></round>
</game>
<game gamecode="1002"><general><startdate>2026-01-01 12:01:00</startdate><players>
<player seat="1" name="Hero" chips="1495" dealer="1" win="10" bet="5"/>
<player seat="2" name="V1" chips="5" dealer="0" win="0" bet="5"/>
</players></general>
<round no="0"><action no="1" player="Hero" type="15" sum="5"/><action no="2" player="V1" type="15" sum="5"/></round>
<round no="1"><cards type="Pocket" player="Hero">SQ DK</cards><cards type="Pocket" player="V1">C3 D8</cards></round>
<round no="2"><cards type="Flop">D3 H8 S2</cards></round>
<round no="3"><cards type="Turn">C5</cards></round>
<round no="4"><cards type="River">HJ</cards></round>
</game>
</session>"#;
        let hands = split_hands_str(xml);
        assert_eq!(hands.len(), 2);
        let h1 = crate::parse_hand_auto(&hands[0]).expect("parse hand 1");
        let h2 = crate::parse_hand_auto(&hands[1]).expect("parse hand 2 with propagated 25/50 blinds");
        assert_eq!(h1.sb_units, 250_000);
        assert_eq!(h1.bb_units, 500_000);
        assert_eq!(h2.sb_units, 250_000);
        assert_eq!(h2.bb_units, 500_000);
    }

    #[test]
    fn v5078_k07_accept_seven_zip_partial_guards_and_windows_zip_partial() {
        let dir = std::env::temp_dir().join(format!("pd_v5078_k07_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("healthy.txt"), b"ok").unwrap();
        std::fs::write(dir.join("bad.txt"), b"corrupt").unwrap();

        // Rejects wrong password and path traversal
        assert!(accept_seven_zip_partial(
            Some(2),
            "ERROR: Data Error in encrypted file. Wrong password? : bad.txt\n",
            &dir
        )
        .is_none());
        assert!(accept_seven_zip_partial(
            Some(2),
            "ERROR: Data Error : ../evil.txt\n",
            &dir
        )
        .is_none());

        // Accepts clean entry error and deletes damaged file while keeping healthy.txt
        let failed = accept_seven_zip_partial(Some(2), "ERROR: Data Error : bad.txt\r\n", &dir)
            .expect("partial 7z extraction should accept single damaged entry");
        assert_eq!(failed, vec!["bad.txt".to_string()]);
        assert!(!dir.join("bad.txt").exists());
        assert!(dir.join("healthy.txt").exists());

        // Real Windows 7-Zip empirical check if installed
        let seven_zip = Path::new(r"C:\Program Files\7-Zip\7z.exe");
        if seven_zip.exists() {
            let zpath = dir.join("partial.zip");
            let f1 = dir.join("g1.txt");
            let f2 = dir.join("b2.txt");
            std::fs::write(&f1, "hello pokerdesk\n".repeat(20)).unwrap();
            std::fs::write(&f2, "corrupt payload ".repeat(30)).unwrap();
            let st = std::process::Command::new(seven_zip)
                .args(["a", "-tzip"])
                .arg(&zpath)
                .arg(&f1)
                .arg(&f2)
                .status()
                .unwrap();
            assert!(st.success());
            let mut raw = std::fs::read(&zpath).unwrap();
            let second_pk = raw
                .windows(4)
                .enumerate()
                .skip(4)
                .find(|(_, w)| *w == b"PK\x03\x04")
                .map(|(i, _)| i)
                .unwrap();
            for b in &mut raw[second_pk + 45..second_pk + 55] {
                *b ^= 0xFF;
            }
            let corrupt_zip = dir.join("partial_corrupt.zip");
            std::fs::write(&corrupt_zip, &raw).unwrap();
            let backend = ExternalArchiveBackend::SevenZip(seven_zip.to_path_buf());
            let ext_dir = dir.join("ext");
            std::fs::create_dir_all(&ext_dir).unwrap();
            let errs = run_extractor_with_cancel(&backend, &corrupt_zip, &ext_dir, &dir, None)
                .expect("real Windows 7z partial extraction must succeed with failed entry list");
            assert_eq!(errs.len(), 1);
            assert!(dir_has_any_file(&ext_dir));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_stream_parses_pt4_tournament_summary_without_breaking_on_tournament_hash() {
        let pt4 = "\
PokerTracker 4 Tournament Summary
Site: Winning Poker Network
Game: Holdem
Tournament #: 34478243
Started: 2026/12/03 22:00:00
Buyin: $60.00
Fee: $6.00
Prize Pool: $30000.00
Table Type: MTT (8 max) BOUNTY
Tourney Type: No Limit
Players: 500
Place: 1, Player: Winner, Won: $5000.00, Bounty: $500.00,
";
        let mut hands = Vec::new();
        let mut sums = Vec::new();
        let count = split_hands_and_summaries_stream(
            Cursor::new(pt4.as_bytes()),
            |h| hands.push(h),
            |s| sums.push(s),
        )
        .unwrap();
        assert_eq!(count, 0);
        assert!(hands.is_empty());
        assert_eq!(sums.len(), 1);
        assert_eq!(sums[0].room, pd_model::Room::Wpn);
        assert_eq!(sums[0].tournament_id, "34478243");
        assert_eq!(sums[0].buyin_cents, Some(6600));
        assert_eq!(sums[0].rake_cents, Some(600));
        assert_eq!(sums[0].format, Some(pd_model::GameFormat::Pko));
    }
}
