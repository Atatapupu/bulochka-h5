fn hand_xml(startdate: &str) -> String {
    format!(
        r#"<session sessioncode="1"><general><nickname>Hero</nickname><gametype>Holdem NL 0.50/1</gametype><currency>EUR</currency><tablename>T1</tablename><tablesize>2</tablesize></general>
<game gamecode="901"><general><startdate>{startdate}</startdate><smallblind>0.5</smallblind><bigblind>1</bigblind><rake>0</rake><players>
<player seat="1" name="Hero" chips="20" dealer="1" win="2" bet="1"/>
<player seat="2" name="A" chips="10" dealer="0" win="0" bet="1"/></players></general>
<round no="0"><action no="1" player="Hero" type="1" sum="0.5"/><action no="2" player="A" type="2" sum="1"/></round>
<round no="1"><action no="3" player="Hero" type="0" sum="0"/></round>
</game></session>"#
    )
}

fn ts(startdate: &str) -> Option<i64> {
    pd_parsers::parse_hand_auto(&hand_xml(startdate)).ok().map(|h| h.timestamp_utc)
}

// PIW-101: MM-DD-YYYY startdate (both readings valid) is read month-first.
#[test]
fn us_dash_startdate_is_read_month_first() {
    assert_eq!(ts("10-18-2026 17:39:06"), Some(1_792_345_146));
    assert_eq!(ts("2026-10-18 17:39:06"), Some(1_792_345_146));
    // 03-04 is ambiguous: month-first means 4 March.
    assert_eq!(ts("03-04-2026 00:00:00"), ts("2026-03-04 00:00:00"));
}

// PIW-101: a field above 12 decides the order.
#[test]
fn day_first_startdate_is_read_when_only_valid_reading() {
    assert_eq!(ts("18/10/2026 17:39:06"), Some(1_792_345_146));
}

// PIW-101: an unreadable startdate must not become 1970 silently.
#[test]
fn unreadable_startdate_is_not_accepted_as_epoch_zero() {
    for bad in ["garbage", "13-14-2026 10:00:00", "02-30-2026 10:00:00"] {
        match ts(bad) {
            Some(0) => panic!("{bad}: accepted with timestamp 0"),
            Some(t) => panic!("{bad}: unexpectedly read as {t}"),
            None => {}
        }
    }
}

// PIW-101 round 2: ISO with a 'T' separator, optional fraction and 'Z'.
#[test]
fn iso_t_startdate_is_read_as_utc() {
    for s in [
        "2026-10-18T17:39:06",
        "2026-10-18T17:39:06Z",
        "2026-10-18T17:39:06.123Z",
        "2026-10-18T17:39:06.123",
    ] {
        assert_eq!(ts(s), Some(1_792_345_146), "{s}");
    }
}

// PIW-101 round 2: a date without time is 00:00:00 UTC of that day.
#[test]
fn date_only_startdate_is_midnight_utc() {
    for s in ["2026-10-18", "2026/10/18", "10-18-2026", "10/18/2026", "18/10/2026", " 2026-10-18 "] {
        assert_eq!(ts(s), Some(1_792_281_600), "{s}");
    }
    // Both readings valid: month first, as for the timed form.
    assert_eq!(ts("03-04-2026"), ts("2026-03-04 00:00:00"));
    assert!(ts("03-04-2026").is_some_and(|t| t > 0));
}

// PIW-101 round 2: a numeric offset is applied, never read as UTC silently.
#[test]
fn iso_t_startdate_applies_numeric_offset() {
    assert_eq!(ts("2026-10-18T17:39:06+02:00"), Some(1_792_345_146 - 7200));
    assert_eq!(ts("2026-10-18T17:39:06-05:00"), Some(1_792_345_146 + 5 * 3600));
    assert_eq!(ts("2026-10-18T17:39:06.5+0530"), Some(1_792_345_146 - 5 * 3600 - 1800));
    assert_eq!(ts("2026-10-18T17:39:06+00:00"), Some(1_792_345_146));
}

// PIW-101 round 2: what stays quarantined on purpose (no readable date, no placement possible).
#[test]
fn startdate_without_readable_date_stays_quarantined() {
    for bad in [
        "",
        "no date here",
        "10-18-26",
        "00-18-2026",
        "13-18-2026",
        "13-00-2026",
        "2026-13-45",
        "2026-10-18T25:00:00",
        "2026-10-18T17:39:06+99:00",
        "2026-10-18T17:39:06 junk",
        "2026-10-18T",
    ] {
        assert_eq!(ts(bad), None, "{bad:?}");
    }
}

// PIW-101 round 3: a multibyte whitespace between date and time reads as a plain blank (no panic).
#[test]
fn multibyte_whitespace_separator_is_read_like_a_blank() {
    for s in [
        "10-18-2026\u{a0}17:39:06",
        "18/10/2026\u{a0}17:39:06",
        "10-18-2026\u{2003}17:39:06",
    ] {
        let got = std::panic::catch_unwind(|| ts(s));
        assert_eq!(got.ok(), Some(Some(1_792_345_146)), "{s:?}");
    }
}

// PIW-101 round 3: odd startdates never panic the parser, whatever they decode to.
#[test]
fn odd_startdates_never_panic() {
    let inputs = [
        "10-18-2026\u{a0}17:39:06",
        "18/10/2026\u{a0}17:39:06",
        "10-18-2026\u{2003}17:39:06",
        "\u{a0}10-18-2026 17:39:06",
        "\u{2003}2026-10-18T17:39:06",
        "é10-18-2026",
        "10-18-2026é",
        "10-18-éé",
        "éé-18-2026",
        "10-éé-2026",
        "é0-18-2026",
        "2026-10-18\u{a0}",
        "2026-10-18T\u{a0}17:39:06",
        "2026-10-18Té17:39:06",
        "2026-10-18T17:39:06é",
        "2026-10-18T17:39:06Zé",
        "2026-10-18T17:39:06+é",
        "2026-10-18T17:39:06+é:00",
        "2026-10-18T17:39:06+0é",
        "2026-10-18T17:39:06+02:0é",
        "2026-10-18T17:39:06+\u{a0}",
        "2026-10-18T17:39:06\u{a0}",
        "2026-10-18T17:39:06\u{2003}+02:00",
        "2026-10-18T17:39:06+02:00\u{a0}",
        "2026-10-18T17:39:06+02:00é",
        "2026-10-18T17:39:06+😀",
        "😀",
        "😀-😀-😀",
        "10-18-2026 😀",
        "T",
        "-",
        "+",
        "é",
        "2026-10-18T",
        "2026-10-18T+",
        "2026-10-18T17:39:06+",
        "2026-10-18T17:39:06+é",
        "",
    ];
    for s in inputs {
        let res = std::panic::catch_unwind(|| ts(s));
        assert!(res.is_ok(), "panicked on {s:?}");
    }
}
