use super::strip_win_verbatim_prefix;
use std::path::Path;

// REL-1: a verbatim UNC path must become a normal UNC path, not a relative "UNC\..." one.
#[test]
fn verbatim_unc_becomes_normal_unc() {
    let got = strip_win_verbatim_prefix(Path::new(r"\\?\UNC\nas\poker\main.pddb"));
    assert_eq!(got, r"\\nas\poker\main.pddb");
}

// REL-1: the drive-letter verbatim form keeps losing only its prefix.
#[test]
fn verbatim_drive_path_loses_prefix() {
    let got = strip_win_verbatim_prefix(Path::new(r"\\?\C:\poker\main.pddb"));
    assert_eq!(got, r"C:\poker\main.pddb");
}

// REL-1: ordinary paths are returned unchanged.
#[test]
fn plain_paths_are_unchanged() {
    for p in [r"C:\poker\main.pddb", r"\\nas\poker\main.pddb", r"UNCLE\x"] {
        assert_eq!(strip_win_verbatim_prefix(Path::new(p)), p);
    }
}
