use pd_parsers::group_b::common::parse_timestamp_utc;

// PWC-2: bare ET/CT/MT/PT follow US daylight saving time; explicit EST/EDT/... stay fixed.

#[test]
fn bare_us_zones_use_summer_offsets_in_july() {
    assert_eq!(parse_timestamp_utc("2025/07/15 15:50:23 ET"), 1752609023); // EDT -4
    assert_eq!(parse_timestamp_utc("2025/07/15 15:50:23 CT"), 1752612623); // CDT -5
    assert_eq!(parse_timestamp_utc("2025/07/15 15:50:23 MT"), 1752616223); // MDT -6
    assert_eq!(parse_timestamp_utc("2025/07/15 15:50:23 PT"), 1752619823); // PDT -7
}

#[test]
fn bare_us_zones_use_winter_offsets_in_january() {
    assert_eq!(parse_timestamp_utc("2025/01/15 15:50:23 ET"), 1736974223);
    assert_eq!(parse_timestamp_utc("2025/01/15 15:50:23 CT"), 1736977823);
    assert_eq!(parse_timestamp_utc("2025/01/15 15:50:23 MT"), 1736981423);
    assert_eq!(parse_timestamp_utc("2025/01/15 15:50:23 PT"), 1736985023);
}

#[test]
fn explicit_us_zone_labels_keep_fixed_offsets() {
    assert_eq!(parse_timestamp_utc("2025/07/15 15:50:23 EST"), 1752612623);
    assert_eq!(parse_timestamp_utc("2025/07/15 15:50:23 CST"), 1752616223);
    assert_eq!(parse_timestamp_utc("2025/07/15 15:50:23 MST"), 1752619823);
    assert_eq!(parse_timestamp_utc("2025/07/15 15:50:23 PST"), 1752623423);
    assert_eq!(parse_timestamp_utc("2025/01/15 15:50:23 EDT"), 1736970623);
}

#[test]
fn bare_et_and_pt_switch_at_the_march_2025_boundary() {
    // 2025-03-09 is the second Sunday of March; local 02:00 jumps to 03:00.
    assert_eq!(parse_timestamp_utc("2025/03/09 01:59:59 ET"), 1741503599); // EST
    assert_eq!(parse_timestamp_utc("2025/03/09 03:00:00 ET"), 1741503600); // EDT
    assert_eq!(parse_timestamp_utc("2025/03/09 01:59:59 PT"), 1741514399); // PST
    assert_eq!(parse_timestamp_utc("2025/03/09 03:00:00 PT"), 1741514400); // PDT
}

#[test]
fn bare_et_and_pt_switch_at_the_november_2025_boundary() {
    // 2025-11-02 is the first Sunday of November; local 02:00 falls back to 01:00.
    assert_eq!(parse_timestamp_utc("2025/11/01 23:59:59 ET"), 1762055999); // EDT
    assert_eq!(parse_timestamp_utc("2025/11/02 03:00:00 ET"), 1762070400); // EST
    assert_eq!(parse_timestamp_utc("2025/11/01 23:59:59 PT"), 1762066799); // PDT
    assert_eq!(parse_timestamp_utc("2025/11/02 03:00:00 PT"), 1762081200); // PST
}
