use std::path::PathBuf;
use std::process::Command;

const HAND: &str = "\
Poker Hand #TM9913001: Tournament #57001, Sunday Special $10 Hold'em No Limit - Level1(50/100) - 2026/06/01 10:00:00
Table '57001 1' 6-max Seat #1 is the button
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

// E2E-102: backfill-formats on a fresh folder import must not downgrade a file-name PKO hand.
#[test]
fn backfill_keeps_format_from_file_name_hint() {
    let dir = std::env::temp_dir().join(format!("pd_regress_keep_hint_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let hh = dir.join("hh");
    std::fs::create_dir_all(&hh).unwrap();
    std::fs::write(hh.join("GG_PKO_1.txt"), HAND).unwrap();
    let db = dir.join("e.pddb");
    let (dbs, hhs) = (db.to_str().unwrap(), hh.to_str().unwrap());

    run(&dir, &["import", dbs, hhs]);
    let filter = ["stats", dbs, "--player", "Hero", "--format", "pko"];
    let before = hands_in(&run(&dir, &filter));
    let rep = run(&dir, &["backfill-formats", "--json", dbs]);
    let after = hands_in(&run(&dir, &filter));
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(before, 1, "file-name hint applied at import");
    assert!(rep.contains("\"hands_updated\": 0"), "backfill changed a fresh import: {rep}");
    assert_eq!(after, 1, "PKO hand must stay PKO after backfill-formats");
}
