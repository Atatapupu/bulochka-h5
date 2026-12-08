use pd_parsers::tournament_meta::parse_gg_tournament_summary;

fn summary(placement: &str, finish: &str) -> String {
    format!(
        "Tournament #326025542, Spin&Gold #4, Hold'em No Limit\nBuy-in: $10\n3 Players\nTotal Prize Pool: $10,000\nTournament started 2026/11/09 05:11:51\n{placement}\nYou finished in {finish} place.\n"
    )
}

fn hero(placement: &str) -> (Option<u32>, Option<u64>, String) {
    let s = parse_gg_tournament_summary(&summary(placement, "1st")).expect("summary parses");
    (s.hero_place, s.hero_prize_cents, s.hero_name)
}

// SPN-101: a prize with a thousands separator must parse whole and keep the hero name.
#[test]
fn placement_prize_with_thousands_separator_keeps_hero() {
    let (place, prize, name) = hero("1st : Hero, $10,000");
    assert_eq!((place, prize, name.as_str()), (Some(1), Some(1_000_000), "Hero"));
}

// SPN-101: thousands separator together with decimals.
#[test]
fn placement_prize_thousands_with_decimals_keeps_hero() {
    let (_, prize, name) = hero("1st : Hero, $1,234.56");
    assert_eq!((prize, name.as_str()), (Some(123_456), "Hero"));
}

// SPN-101: several groups and another currency spelling.
#[test]
fn placement_prize_multiple_groups_and_euro_sign() {
    let (_, prize, name) = hero("1st : Hero, €1,234,567.80");
    assert_eq!((prize, name.as_str()), (Some(123_456_780), "Hero"));
    let (_, prize, name) = hero("1st : Hero, R$2,500");
    assert_eq!((prize, name.as_str()), (Some(250_000), "Hero"));
}

// SPN-101: a nickname with a comma keeps the whole nickname.
#[test]
fn placement_nickname_with_comma_keeps_whole_name() {
    let s = parse_gg_tournament_summary(&summary("1st : Smith, J, $1,500", "1st")).unwrap();
    assert_eq!(s.hero_name, "Smith, J");
    assert_eq!(s.hero_prize_cents, Some(150_000));
    let s = parse_gg_tournament_summary(&summary("1st : Smith, J, $30", "1st")).unwrap();
    assert_eq!((s.hero_name.as_str(), s.hero_prize_cents), ("Smith, J", Some(3_000)));
}

// SPN-101: a nickname ending in digits is not swallowed by the prize.
#[test]
fn placement_nickname_ending_in_digits_is_not_swallowed() {
    let s = parse_gg_tournament_summary(&summary("1st : Player7, $500", "1st")).unwrap();
    assert_eq!((s.hero_name.as_str(), s.hero_prize_cents), ("Player7", Some(50_000)));
    let s = parse_gg_tournament_summary(&summary("1st : Player777, $1,000", "1st")).unwrap();
    assert_eq!((s.hero_name.as_str(), s.hero_prize_cents), ("Player777", Some(100_000)));
}

// SPN-101: unchanged paths (plain and small prizes, unpaid place, non-money prize ignored).
#[test]
fn placement_plain_prizes_and_unpaid_place_unchanged() {
    assert_eq!(hero("1st : Hero, $10000").1, Some(1_000_000));
    assert_eq!(hero("1st : Hero, $30").1, Some(3_000));
    let s = parse_gg_tournament_summary(&summary("1st : Villain, $1,000", "3rd")).unwrap();
    assert_eq!((s.hero_place, s.hero_prize_cents), (Some(3), Some(0)));
    let s = parse_gg_tournament_summary(&summary("1st : Hero, abc", "3rd")).unwrap();
    assert_eq!(s.hero_prize_cents, Some(0));
}
