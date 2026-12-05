use pd_model::canonicalize_and_verify;

// Heads-up cash hand: Hero puts in 13, A all-in for 10, so 3 of Hero's bet is uncalled.
fn hand_xml(win_hero: &str, rake: &str) -> String {
    format!(
        r#"<session sessioncode="1"><general><nickname>Hero</nickname><gametype>Holdem NL 0.50/1</gametype><currency>EUR</currency><tablename>T1</tablename><tablesize>2</tablesize></general>
<game gamecode="901"><general><startdate>2026-05-01 12:00:00</startdate><smallblind>0.5</smallblind><bigblind>1</bigblind><rake>{rake}</rake><players>
<player seat="1" name="Hero" chips="20" dealer="1" win="{win_hero}" bet="13"/>
<player seat="2" name="A" chips="10" dealer="0" win="0" bet="10"/></players></general>
<round no="0"><action no="1" player="Hero" type="1" sum="0.5"/><action no="2" player="A" type="2" sum="1"/></round>
<round no="1"><cards type="Pocket" player="Hero">SA HA</cards><cards type="Pocket" player="A">CK DK</cards><action no="3" player="Hero" type="23" sum="3"/><action no="4" player="A" type="3" sum="2"/></round>
<round no="2"><cards type="Flop">C2 D7 H9</cards><action no="5" player="Hero" type="5" sum="10"/><action no="6" player="A" type="7" sum="7"/></round>
<round no="3"><cards type="Turn">CJ</cards></round><round no="4"><cards type="River">S4</cards></round>
</game></session>"#
    )
}

fn assert_accepted(win_hero: &str, rake: &str) {
    let raw = pd_parsers::parse_hand_auto(&hand_xml(win_hero, rake)).expect("parse");
    let ch = canonicalize_and_verify(raw, 1, 1).expect("hand must not be quarantined");
    assert_eq!(ch.accounting.imbalance_units, 0);
    let hero = ch.players.iter().find(|p| p.player_name == "Hero").unwrap();
    // 1 unit = 1.00 currency = 10000 internal units
    assert_eq!(hero.total_put_in, 130_000);
    assert_eq!(hero.total_returned, 30_000);
    assert_eq!(hero.total_collected, 190_000);
    assert_eq!(hero.rec.net_units, 90_000);
}

// PIW-1: win attribute includes the uncalled bet, explicit rake 1: win 22 = 23 put - 1 rake.
#[test]
fn rake_with_uncalled_bet_in_win_is_accepted() {
    assert_accepted("22", "1");
}

// PIW-1 control: win excludes the uncalled bet (20 pot - 1 rake).
#[test]
fn rake_with_uncalled_bet_excluded_from_win_is_accepted() {
    assert_accepted("19", "1");
}

// PIW-1 control: no rake, win includes the uncalled bet.
#[test]
fn no_rake_with_uncalled_bet_in_win_is_accepted() {
    let raw = pd_parsers::parse_hand_auto(&hand_xml("23", "0")).expect("parse");
    let ch = canonicalize_and_verify(raw, 1, 1).expect("accepted");
    let hero = ch.players.iter().find(|p| p.player_name == "Hero").unwrap();
    assert_eq!(hero.total_collected, 200_000);
}
