#![cfg(feature = "cloud")]
//! Regression tests for the PokerStars-style hand text exporters: the `raises X to Y` line.

use pd_server::handlers_bulochka::format_hand_as_ps_tournament_utc;
use pd_server::handlers_hands::build_export_hh;
use pd_storage::{Database, StoredHand};

fn hand(id: u32, hero_stack: u32, body: &str) -> String {
    format!(
        "PokerStars Hand #{id}: Tournament #7770{id}, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/12/01 21:30:00 UTC
Table '7770{id} 1' 6-max Seat #1 is the button
Seat 1: Opener (10000 in chips)
Seat 2: VychHero ({hero_stack} in chips)
Opener: posts small blind 50
VychHero: posts big blind 100
*** HOLE CARDS ***
Dealt to VychHero [As Kd]
{body}
*** SUMMARY ***
"
    )
}

fn export(
    hands: &[String],
    tag: &str,
    keep_raw_text: bool,
    fmt: impl Fn(&Database, &StoredHand, u64) -> String,
) -> Vec<String> {
    let dir = std::env::temp_dir().join(format!("pd_regress_raise_inc_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db_path = dir.join("t.pddb");
    let mut db = Database::open_or_create(&db_path).unwrap();
    let mut canon = Vec::new();
    for (i, h) in hands.iter().enumerate() {
        let mut raw = pd_parsers::parse_hand_auto(h).expect("parse");
        if !keep_raw_text {
            raw.raw_text.clear();
        }
        canon.push(pd_model::canonicalize_and_verify(raw, i as u64 + 1, 1).expect("canonicalize"));
    }
    db.ingest_hands("regress", canon, vec![]).unwrap();
    drop(db);
    let db = Database::open_read_only(&db_path).unwrap();
    let mut outs = Vec::new();
    for i in 0..hands.len() {
        let stored = db.get_hand_by_uid(i as u64 + 1).unwrap().expect("stored hand");
        let hero = stored
            .players
            .iter()
            .find(|p| db.player_name_owned(p.player_id).is_some_and(|(_, n)| n == "VychHero"))
            .expect("hero")
            .player_id;
        outs.push(fmt(&db, &stored, hero));
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    outs
}

fn outputs() -> &'static Vec<String> {
    static OUT: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    OUT.get_or_init(|| {
        export(&all_hands(), "upload", true, |db, stored, hero| {
            format_hand_as_ps_tournament_utc(db, stored, hero).expect("export").2
        })
    })
}

// The hand card text that is synthesized when the database keeps no raw hand text
// (with raw text stored, `build_export_hh` returns that text unchanged).
fn card_outputs() -> &'static Vec<String> {
    static OUT: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    OUT.get_or_init(|| {
        export(&all_hands(), "card", false, |db, stored, hero| {
            assert!(stored.raw_text.trim().is_empty(), "the test needs a hand without raw text");
            build_export_hh(db, stored, Some(hero))
        })
    })
}

fn all_hands() -> Vec<String> {
    vec![
        // 0: open-raise from the button/SB, then a BB 3-bet.
        hand(
            88600001,
            10000,
            "Opener: raises 200 to 300
VychHero: raises 600 to 900
Opener: folds
Uncalled bet (600) returned to VychHero
VychHero collected 600 from pot",
        ),
        // 1: BB all-in raise over a raise (blind already posted).
        hand(
            88600002,
            1000,
            "Opener: raises 200 to 300
VychHero: raises 700 to 1000 and is all-in
Opener: folds
Uncalled bet (700) returned to VychHero
VychHero collected 600 from pot",
        ),
        // 2: BB short all-in that raises by less than a full raise.
        hand(
            88600003,
            450,
            "Opener: raises 200 to 300
VychHero: raises 150 to 450 and is all-in
Opener: folds
Uncalled bet (150) returned to VychHero
VychHero collected 600 from pot",
        ),
    ]
}

// VYA-3: re-raise over a bet must show the raise size over the bet faced, not the chips committed.
#[test]
fn export_raise_shows_increment_over_faced_bet() {
    let outs = outputs();
    let t = &outs[0];
    assert!(t.lines().any(|l| l == "Opener: raises 200 to 300"), "{t}");
    assert!(t.lines().any(|l| l == "VychHero: raises 600 to 900"), "{t}");
}

// VYA-3: all-in raise by a player who already has the blind in.
#[test]
fn export_allin_raise_shows_increment_over_faced_bet() {
    let outs = outputs();
    let t = &outs[1];
    assert!(t.lines().any(|l| l == "VychHero: raises 700 to 1000 and is all-in"), "{t}");
}

// VYA-3: short all-in raise keeps increment = to minus the bet faced.
#[test]
fn export_short_allin_raise_shows_increment_over_faced_bet() {
    let outs = outputs();
    let t = &outs[2];
    assert!(t.lines().any(|l| l == "VychHero: raises 150 to 450 and is all-in"), "{t}");
}

// The synthesized hand card text prints the same three raises.
#[test]
fn hand_card_export_shows_increment_over_faced_bet() {
    let outs = card_outputs();
    assert!(outs[0].lines().any(|l| l == "Opener: raises 200 to 300"), "{}", outs[0]);
    assert!(outs[0].lines().any(|l| l == "VychHero: raises 600 to 900"), "{}", outs[0]);
    assert!(
        outs[1].lines().any(|l| l == "VychHero: raises 700 to 1000 and is all-in"),
        "{}",
        outs[1]
    );
    assert!(
        outs[2].lines().any(|l| l == "VychHero: raises 150 to 450 and is all-in"),
        "{}",
        outs[2]
    );
}
