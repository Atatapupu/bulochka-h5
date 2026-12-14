use pd_parsers::archive::{
    stream_hands_from_path, stream_hands_from_zip_reader, DEFAULT_MAX_DECOMPRESSED_ENTRY_BYTES,
};
use std::io::{self, Cursor, Write};
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

struct EnvReset(&'static str);
impl Drop for EnvReset {
    fn drop(&mut self) {
        unsafe {
            std::env::remove_var(self.0);
        }
    }
}

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sample_hand(id: u64) -> String {
    format!(
        "PokerStars Hand #{id}: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:00 UTC\n\
Table 'T1' 6-max Seat #1 is the button\n\
Seat 1: Alpha ($100.00 in chips)\n\
Seat 2: Bravo ($100.00 in chips)\n\
Alpha: posts small blind $0.50\n\
Bravo: posts big blind $1.00\n\
*** HOLE CARDS ***\n\
Dealt to Alpha [As Kd]\n\
Alpha: folds\n\
Uncalled bet ($0.50) returned to Bravo\n\
Bravo collected $1.00 from pot\n\
*** SUMMARY ***\n\
Total pot $1.00 | Rake $0\n\n"
    )
}

#[test]
fn archive_entry_limit_defaults_to_64_gib_and_propagates_truncation_errors() {
    assert_eq!(DEFAULT_MAX_DECOMPRESSED_ENTRY_BYTES, 64 * 1024 * 1024 * 1024);

    // Build a ~2.4 KiB zipped text entry containing several valid hands so streaming emits > 0 hands BEFORE exceeding 512 bytes.
    let mut payload = String::new();
    for i in 1..=8 {
        payload.push_str(&sample_hand(9000 + i));
    }
    assert!(payload.len() > 2048);

    let mut zip_buf = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut zip_buf);
        // Entry 1 is under 512 B so streaming emits >= 1 hand before Entry 2 truncates.
        zw.start_file("01_small.txt", SimpleFileOptions::default())
            .unwrap();
        zw.write_all(sample_hand(9000).as_bytes()).unwrap();
        zw.start_file("02_big.txt", SimpleFileOptions::default())
            .unwrap();
        zw.write_all(payload.as_bytes()).unwrap();
        zw.finish().unwrap();
    }

    let tmp_dir = std::env::temp_dir().join(format!("pd_regress_arch_lim_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let _tmp_guard = TempDir(tmp_dir.clone());
    let zip_path = tmp_dir.join("limit.zip");
    std::fs::write(&zip_path, zip_buf.get_ref()).unwrap();

    unsafe {
        std::env::set_var("POKERDESK_MAX_ARCHIVE_ENTRY_BYTES", "512");
    }
    let _env_guard = EnvReset("POKERDESK_MAX_ARCHIVE_ENTRY_BYTES");

    let mut emitted_zip = 0usize;
    let err_reader = stream_hands_from_zip_reader(
        Cursor::new(zip_buf.get_ref().as_slice()),
        Path::new("limit.zip"),
        None,
        0,
        &mut |_, _| emitted_zip += 1,
    )
    .unwrap_err();
    assert_eq!(err_reader.kind(), io::ErrorKind::InvalidData);
    assert!(
        err_reader
            .to_string()
            .contains("POKERDESK_MAX_ARCHIVE_ENTRY_BYTES"),
        "unexpected error: {err_reader}"
    );
    assert!(emitted_zip >= 1, "should have tested post-emission truncation");

    let mut emitted_path = 0usize;
    let err_path = stream_hands_from_path(&zip_path, |_, _| emitted_path += 1).unwrap_err();
    assert_eq!(err_path.kind(), io::ErrorKind::InvalidData);
    assert!(
        err_path
            .to_string()
            .contains("POKERDESK_MAX_ARCHIVE_ENTRY_BYTES"),
        "unexpected error: {err_path}"
    );
}

#[test]
fn v5100_mixed_zip_unrecognized_entry_reports_error_without_blocking_valid() {
    use pd_parsers::archive::stream_hands_from_zip_reader_with_cancel;

    let mut zip_buf = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut zip_buf);
        zw.start_file("good.txt", SimpleFileOptions::default()).unwrap();
        zw.write_all(sample_hand(9101).as_bytes()).unwrap();
        zw.start_file("readme.txt", SimpleFileOptions::default()).unwrap();
        zw.write_all(b"This is not a recognized hand history format.\nJust notes.\n").unwrap();
        zw.start_file("empty_ws.txt", SimpleFileOptions::default()).unwrap();
        zw.write_all(b"   \r\n\t  \n").unwrap();
        zw.finish().unwrap();
    }

    let mut hands = 0usize;
    let mut errs: Vec<(String, String)> = Vec::new();
    let total = stream_hands_from_zip_reader_with_cancel(
        Cursor::new(zip_buf.get_ref().as_slice()),
        Path::new("mixed.zip"),
        None,
        0,
        None,
        &mut |_, _| hands += 1,
        &mut |entry, err| errs.push((entry.to_string(), err.to_string())),
    )
    .unwrap();
    assert_eq!(total, 1);
    assert_eq!(hands, 1);
    assert_eq!(errs.len(), 1, "expected 1 unrecognized entry error, got: {errs:?}");
    assert_eq!(errs[0].0, "readme.txt");
    assert!(errs[0].1.contains("unrecognized"), "got: {:?}", errs[0]);
}

#[test]
fn v5100_wave4_zip_short_nonws_bom_sniffer() {
    use pd_parsers::archive::stream_hands_from_zip_reader_with_cancel;

    let mut inner_zip = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut inner_zip);
        zw.start_file("nested_bad.txt", SimpleFileOptions::default()).unwrap();
        zw.write_all(b"bad").unwrap();
        zw.finish().unwrap();
    }

    let mut outer_zip = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut outer_zip);
        zw.start_file("good.txt", SimpleFileOptions::default()).unwrap();
        zw.write_all(sample_hand(9102).as_bytes()).unwrap();
        zw.start_file("one_byte.txt", SimpleFileOptions::default()).unwrap();
        zw.write_all(b"x").unwrap();
        zw.start_file("three_bytes.txt", SimpleFileOptions::default()).unwrap();
        zw.write_all(b"bad").unwrap();
        zw.start_file("nested.zip", SimpleFileOptions::default()).unwrap();
        zw.write_all(inner_zip.get_ref()).unwrap();
        zw.start_file("utf8_bom_ws.txt", SimpleFileOptions::default()).unwrap();
        zw.write_all(b"\xEF\xBB\xBF   \r\n\t\r\n").unwrap();
        zw.start_file("utf16le_bom_ws.txt", SimpleFileOptions::default()).unwrap();
        zw.write_all(b"\xFF\xFE \x00\r\x00\n\x00").unwrap();
        zw.finish().unwrap();
    }

    let mut hands = 0usize;
    let mut errs: Vec<(String, String)> = Vec::new();
    let total = stream_hands_from_zip_reader_with_cancel(
        Cursor::new(outer_zip.get_ref().as_slice()),
        Path::new("wave4_sniffer.zip"),
        None,
        0,
        None,
        &mut |_, _| hands += 1,
        &mut |entry, err| errs.push((entry.to_string(), err.to_string())),
    )
    .unwrap();
    assert_eq!(total, 1);
    assert_eq!(hands, 1);
    let err_entries: Vec<&str> = errs.iter().map(|(e, _)| e.as_str()).collect();
    assert_eq!(
        errs.len(),
        3,
        "expected exactly 3 errors (1B, 3B, nested 3B; 0 false BOM+CRLF errors), got: {errs:?}"
    );
    assert!(err_entries.iter().any(|e| e.contains("one_byte.txt")));
    assert!(err_entries.iter().any(|e| e.contains("three_bytes.txt")));
    assert!(err_entries.iter().any(|e| e.contains("nested_bad.txt")));
}
