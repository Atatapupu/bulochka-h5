use pd_parsers::tournament_meta::parse_gg_tournament_summary;

fn result(placement: &str) -> (Option<u32>, Option<u64>, String) {
    let t = format!(
        "Tournament #326025542, Spin&Gold #4, Hold'em No Limit\nBuy-in: $10\n3 Players\nTotal Prize Pool: $10,000\nTournament started 2026/11/09 05:11:51\n{placement}\nYou finished in 1st place.\n"
    );
    let s = parse_gg_tournament_summary(&t).expect("summary parses");
    (s.hero_place, s.hero_prize_cents, s.hero_name)
}

fn assert_hero(placement: &str, prize: u64, name: &str) {
    let (place, got_prize, got_name) = result(placement);
    assert_eq!(
        (place, got_prize, got_name.as_str()),
        (Some(1), Some(prize), name),
        "placement line: {placement}"
    );
}

// SPN-101 (round 2): spellings the last-comma split read on v5.0.73 must keep their prize.
#[test]
fn placement_prize_with_inner_space_group_keeps_result() {
    assert_hero("1st : Hero, $1 000", 100_000, "Hero");
    assert_hero("1st : Hero, $1 000.50", 100_050, "Hero");
    assert_hero("1st : Hero, € 1 234", 123_400, "Hero");
}

// SPN-101 (round 2): a leading plus sign stays accepted.
#[test]
fn placement_prize_with_leading_plus_keeps_result() {
    assert_hero("1st : Hero, +$5", 500, "Hero");
    assert_hero("1st : Hero, +5", 500, "Hero");
    assert_hero("1st : Hero, +$5.50", 550, "Hero");
}

// SPN-101 (round 2): a decimal point without decimals stays accepted.
#[test]
fn placement_prize_with_trailing_dot_keeps_result() {
    assert_hero("1st : Hero, $5.", 500, "Hero");
}

// SPN-101 (round 2): the fallback still keeps a comma inside the nickname.
#[test]
fn placement_nickname_with_comma_and_legacy_prize_keeps_name() {
    assert_hero("1st : Smith, J, +$5", 500, "Smith, J");
    assert_hero("1st : Smith, J, $1 000", 100_000, "Smith, J");
}
