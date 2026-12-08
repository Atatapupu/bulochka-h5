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
