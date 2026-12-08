use std::path::PathBuf;
use std::process::Command;

// Tournament hand in iPoker XML: the stored raw block is only the <game> element.
const HAND: &str = r#"<session sessioncode="1"><general><nickname>Hero</nickname><tournamentcode>T77</tournamentcode><tournamentname>Twister 5</tournamentname><gametype>Holdem NL</gametype><buyin>5</buyin><currency>EUR</currency><tablesize>2</tablesize></general>
<game gamecode="901"><general><startdate>2026-05-01 12:00:00</startdate><smallblind>50</smallblind><bigblind>100</bigblind><rake>0</rake><players>
<player seat="1" name="Hero" chips="2000" dealer="1" win="0" bet="50"/>
<player seat="2" name="A" chips="2000" dealer="0" win="150" bet="100"/></players></general>
<round no="0"><action no="1" player="Hero" type="1" sum="50"/><action no="2" player="A" type="2" sum="100"/></round>
<round no="1"><cards type="Pocket" player="Hero">SA HA</cards><action no="3" player="Hero" type="0" sum="0"/></round>
</game></session>"#;

const PS_HAND: &str = "\
PokerStars Hand #9301: Tournament #7902, $9.20+$0.80 USD Hold'em No Limit - Level I (100/200) - 2026/01/15 10:00:00 UTC
Table '7902 1' 6-max Seat #1 is the button
Seat 1: Hero (5000 in chips)
Seat 2: Bob (5000 in chips)
Bob: posts small blind 100
Hero: posts big blind 200
*** HOLE CARDS ***
Dealt to Hero [Ah Ad]
Bob: folds
Uncalled bet (100) returned to Hero
Hero collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
";

fn run(dir: &PathBuf, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_pokerdesk"))
        .args(args)
        .env("XDG_CONFIG_HOME", dir.join("cfg"))
        .env("APPDATA", dir.join("cfg"))
        .output()
        .expect("run pokerdesk");
    assert!(
        out.status.success(),
        "pokerdesk {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn backfill_json(name: &str, files: &[(&str, &str)]) -> serde_json::Value {
    let dir = std::env::temp_dir().join(format!("pd_regress_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let hh = dir.join("hh");
    std::fs::create_dir_all(&hh).unwrap();
    for (f, body) in files {
        std::fs::write(hh.join(f), body).unwrap();
    }
    let db = dir.join("e.pddb");
    let (dbs, hhs) = (db.to_str().unwrap(), hh.to_str().unwrap());
    run(&dir, &["import", dbs, hhs]);
    let out = run(&dir, &["backfill-formats", "--json", dbs]);
    let _ = std::fs::remove_dir_all(&dir);
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad json {e}: {out}"))
}

// FLT-105: iPoker hands cannot be reclassified from the stored game element and are counted.
#[test]
fn backfill_counts_ipoker_hands_as_not_reclassifiable() {
    let v = backfill_json("ipoker_nr", &[("ip.xml", HAND)]);
    assert_eq!(v["hands_not_reclassifiable"], 1, "report: {v}");
}

// FLT-105 control: a PokerStars tournament hand is reclassifiable, the count stays 0.
#[test]
fn backfill_reports_zero_not_reclassifiable_for_pokerstars() {
    let v = backfill_json("ps_nr", &[("ps.txt", PS_HAND)]);
    assert_eq!(v["hands_not_reclassifiable"], 0, "report: {v}");
}
