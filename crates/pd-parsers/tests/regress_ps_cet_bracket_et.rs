use pd_parsers::group_a::ps_common::extract_header_timestamp;

fn ts(header: &str) -> i64 {
    extract_header_timestamp(&format!("PokerStars Hand #1: Hold'em No Limit ($0.01/$0.02 USD) - {header}"))
}

// PSG-1: summer header; CET label is really CEST, the bracketed ET (EDT) is correct.
#[test]
fn cet_header_in_july_uses_bracketed_et() {
    assert_eq!(ts("2025/07/10 16:02:58 CET [2025/07/10 10:02:58 ET]"), 1752156178);
}

// PSG-1: winter header keeps the same UTC as before (CET = +1h, EST = -5h agree).
#[test]
fn cet_header_in_january_uses_bracketed_et() {
    assert_eq!(ts("2026/01/10 16:02:58 CET [2026/01/10 10:02:58 ET]"), 1768057378);
}

// Mid March, US already on summer time, EU not yet.
#[test]
fn cet_header_in_us_only_dst_week_march() {
    assert_eq!(ts("2026/03/15 16:02:58 CET [2026/03/15 11:02:58 ET]"), 1773586978);
}

// Late October, EU back on winter time, US still on summer time.
#[test]
fn cet_header_in_us_only_dst_week_october() {
    assert_eq!(ts("2026/10/28 16:02:58 CET [2026/10/28 11:02:58 ET]"), 1793199778);
}

// Early November, both back on winter time.
#[test]
fn cet_header_in_early_november_after_both_switch() {
    assert_eq!(ts("2026/11/03 16:02:58 CET [2026/11/03 10:02:58 ET]"), 1793718178);
}

// A header without a bracket keeps the old fixed-offset behaviour.
#[test]
fn cet_header_without_bracket_unchanged() {
    assert_eq!(ts("2026/01/10 16:02:58 CET"), 1768057378);
}
