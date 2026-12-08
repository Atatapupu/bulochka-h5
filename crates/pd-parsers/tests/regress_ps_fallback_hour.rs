use pd_parsers::group_a::ps_common::extract_header_timestamp;

fn ts(header: &str) -> i64 {
    extract_header_timestamp(&format!("PokerStars Hand #1: Hold'em No Limit ($0.01/$0.02 USD) - {header}"))
}

// TIM-103: US DST ended 2026-11-01 06:00Z; 07:30 CET is 06:30Z, the second 01:30 ET.
#[test]
fn second_fallback_hour_uses_cet_label() {
    assert_eq!(ts("2026/11/01 7:30:00 CET [2026/11/01 1:30:00 ET]"), 1793514600);
}

// TIM-103: 06:30 CET is 05:30Z, the first 01:30 ET (still EDT).
#[test]
fn first_fallback_hour_stays_edt() {
    assert_eq!(ts("2026/11/01 6:30:00 CET [2026/11/01 1:30:00 ET]"), 1793511000);
}

// TIM-103: a header with ET only cannot tell the two passes apart; keep the EDT reading.
#[test]
fn fallback_hour_without_label_keeps_edt() {
    assert_eq!(ts("2026/11/01 1:30:00 ET"), 1793511000);
}

// TIM-103: hours around the ambiguous one are unaffected (00:30 EDT = 04:30Z, 02:30 EST = 07:30Z).
#[test]
fn hours_next_to_fallback_hour_unchanged() {
    assert_eq!(ts("2026/11/01 6:30:00 CET [2026/11/01 0:30:00 ET]"), 1793507400);
    assert_eq!(ts("2026/11/01 8:30:00 CET [2026/11/01 2:30:00 ET]"), 1793518200);
}

// TIM-103: the same wall hour on an ordinary day is not ambiguous; the bracket wins as before.
#[test]
fn ordinary_day_one_am_et_unchanged() {
    assert_eq!(ts("2026/11/03 7:30:00 CET [2026/11/03 1:30:00 ET]"), 1793687400);
}
