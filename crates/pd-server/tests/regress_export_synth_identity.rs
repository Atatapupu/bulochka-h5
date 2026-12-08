//! Regression tests for the synthesized PokerStars export (`build_export_hh` without stored raw text):
//! play-money currency tag and the "Dealt to" seat.

use pd_model::Currency;
use pd_server::handlers_hands::build_export_hh;
use pd_storage::Database;

const PLAY_MONEY: &str = "\
PokerStars Hand #700001:  Hold'em No Limit (10/20) - 2026/05/05 12:00:00 UTC
Table 'Play' 6-max Seat #1 is the button
Seat 1: Hero (2000 in chips)
Seat 2: Vil (2000 in chips)
Vil: posts small blind 10
Hero: posts big blind 20
*** HOLE CARDS ***
Dealt to Hero [Ah Kd]
Vil: folds
Uncalled bet (10) returned to Hero
Hero collected 20 from pot
*** SUMMARY ***
Total pot 20 | Rake 0
Seat 1: Hero (button) collected (20)
Seat 2: Vil (small blind) folded before Flop
";

const EUR_CASH: &str = "\
PokerStars Hand #700002:  Hold'em No Limit (€0.05/€0.10 EUR) - 2026/05/05 12:05:00 UTC
Table 'Eur' 6-max Seat #1 is the button
Seat 1: Hero (€10.00 in chips)
Seat 2: Vil (€10.00 in chips)
Vil: posts small blind €0.05
Hero: posts big blind €0.10
*** HOLE CARDS ***
Dealt to Hero [Ah Kd]
Vil: folds
Uncalled bet (€0.05) returned to Hero
Hero collected €0.10 from pot
*** SUMMARY ***
Total pot €0.10 | Rake €0
Seat 1: Hero (button) collected (€0.10)
Seat 2: Vil (small blind) folded before Flop
";

/// Three players show down; `dealt` is the optional `Dealt to` line (the hero marker).
fn showdown_hand(dealt: &str) -> String {
    format!(
        "\
PokerStars Hand #2002: Tournament #7001, $9.00+$1.00 USD Hold'em No Limit - Level III (50/100) - 2026/05/01 13:00:00 ET
Table '7001 3' 6-max Seat #2 is the button
Seat 1: Short (300 in chips)
Seat 2: Hero (2000 in chips)
Seat 3: Mid (1000 in chips)
Seat 4: Big (5000 in chips)
Short: posts the ante 10
Hero: posts the ante 10
Mid: posts the ante 10
Big: posts the ante 10
Mid: posts small blind 50
Big: posts big blind 100
*** HOLE CARDS ***
{dealt}Short: raises 190 to 290 and is all-in
Hero: calls 290
Mid: raises 700 to 990 and is all-in
Big: folds
Hero: calls 700
*** FLOP *** [Ts 7d 2c]
*** TURN *** [Ts 7d 2c] [4h]
*** RIVER *** [Ts 7d 2c 4h] [9h]
*** SHOW DOWN ***
Mid: shows [Ac Ad] (a pair of Aces)
Hero: shows [Td Th] (three of a kind, Tens)
Short: shows [Kc Kd] (a pair of Kings)
Hero collected 1010 from main pot
Hero collected 1400 from side pot
*** SUMMARY ***
Total pot 2410 | Rake 0
Board [Ts 7d 2c 4h 9h]
"
    )
}

/// Ingests `src` (raw text dropped unless `keep_raw`) and exports it; `target` is a player name.
fn export(tag: &str, src: &str, keep_raw: bool, target: Option<&str>) -> String {
    let dir = std::env::temp_dir().join(format!("pd_regress_synth_id_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut db = Database::open_or_create(&dir.join("t.pddb")).unwrap();
    let mut raw = pd_parsers::parse_hand_auto(src).expect("parse");
    if !keep_raw {
        raw.raw_text.clear();
    }
    let ch = pd_model::canonicalize_and_verify(raw, 1, 1).expect("canonicalize");
    db.ingest_hands("regress", vec![ch], vec![]).unwrap();
    let stored = db.get_hand_by_uid(1).unwrap().expect("stored hand");
    let target_id = target.map(|n| {
        stored
            .players
            .iter()
            .find(|p| db.player_name_owned(p.player_id).is_some_and(|(_, nm)| nm == n))
            .expect("target player")
            .player_id
    });
    let out = build_export_hh(&db, &stored, target_id);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    out
}

#[test]
fn play_money_export_has_no_currency_tag_and_reimports_as_chips() {
    // SHH-104
    let hh = export("pm", PLAY_MONEY, false, None);
    let header = hh.lines().next().unwrap();
    assert!(header.contains("(10/20)"), "header: {header}");
    assert!(!header.contains("USD") && !header.contains('$'), "header: {header}");
    let parsed = pd_parsers::parse_hand_auto(&hh).expect("re-parse");
    assert_eq!(parsed.currency, Currency::Chips, "export:\n{hh}");
}

#[test]
fn real_currency_cash_export_keeps_currency_tag() {
    // SHH-104 (unchanged behaviour)
    let hh = export("eur", EUR_CASH, false, None);
    let header = hh.lines().next().unwrap();
    assert!(header.contains("(€0.05/€0.10 EUR)"), "header: {header}");
    assert_eq!(pd_parsers::parse_hand_auto(&hh).unwrap().currency, Currency::Eur);
}

#[test]
fn dealt_to_names_hero_seat_when_no_target_given() {
    // SHH-105
    let hh = export("hero", &showdown_hand("Dealt to Hero [Td Th]\n"), false, None);
    assert!(hh.contains("Dealt to Hero [Td Th]"), "export:\n{hh}");
    assert!(!hh.contains("Dealt to Short"), "export:\n{hh}");
}

#[test]
fn dealt_to_explicit_target_wins_over_hero() {
    // SHH-105
    let hh = export("target", &showdown_hand("Dealt to Hero [Td Th]\n"), false, Some("Mid"));
    assert!(hh.contains("Dealt to Mid [Ac Ad]"), "export:\n{hh}");
}

#[test]
fn dealt_to_without_hero_keeps_first_known_seat_fallback() {
    // SHH-105
    let hh = export("nohero", &showdown_hand(""), false, None);
    assert!(hh.contains("Dealt to Short [Kc Kd]"), "export:\n{hh}");
}

#[test]
fn stored_raw_text_is_exported_verbatim() {
    let src = showdown_hand("Dealt to Hero [Td Th]\n");
    assert_eq!(export("raw", &src, true, None), src.trim_end());
    assert_eq!(export("rawpm", PLAY_MONEY, true, None), PLAY_MONEY.trim_end());
}
