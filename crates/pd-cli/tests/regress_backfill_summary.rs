use std::path::PathBuf;
use std::process::Command;

const HAND: &str = "\
Poker Hand #TM9911001: Tournament #55001, MEGA to $525 Bounty Hunters Hold'em No Limit - Level1(50/100) - 2026/06/01 10:00:00
Table '55001 1' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero [Ah Ad]
Hero: folds
Uncalled bet (50) returned to Villain
Villain collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";

const SUMMARY: &str = "\
Tournament #55001, MEGA to $525 Bounty Hunters, Hold'em No Limit
Buy-in: $55
100 Players
Total Prize Pool: $5,000
Tournament started 2026/06/01 10:00:00
1st : Villain, $2,000
You finished in 10th place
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

fn hands_in(stdout: &str) -> u32 {
    let line = stdout
        .lines()
        .find(|l| l.starts_with("HANDS"))
        .unwrap_or_else(|| panic!("no HANDS line in: {stdout}"));
    line.split_whitespace().nth(2).and_then(|v| v.parse().ok()).expect("hands count")
}

// TMT-102: backfill-formats must keep a buy-in that came from a stored tournament summary.
#[test]
fn backfill_formats_keeps_summary_buyin() {
    let dir = std::env::temp_dir().join(format!("pd_regress_backfill_summary_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let hh = dir.join("hh");
    std::fs::create_dir_all(&hh).unwrap();
    std::fs::write(hh.join("sat.txt"), HAND).unwrap();
    std::fs::write(hh.join("summary.txt"), SUMMARY).unwrap();
    let db = dir.join("e.pddb");
    let (dbs, hhs) = (db.to_str().unwrap(), hh.to_str().unwrap());

    run(&dir, &["import", dbs, hhs]);
    let filter = ["stats", dbs, "--player", "Hero", "--min-buyin", "50", "--max-buyin", "60"];
    let before = hands_in(&run(&dir, &filter));
    run(&dir, &["backfill-formats", "--json", dbs]);
    let after = hands_in(&run(&dir, &filter));
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(before, 1, "summary buy-in applied at import");
    assert_eq!(after, 1, "summary buy-in must survive backfill-formats");
}
