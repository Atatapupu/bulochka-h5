pub mod chico;
pub mod clubgg;
pub mod common;
pub mod ipoker;
pub mod partypoker;
pub mod ps_rooms;
pub mod suprema;
pub mod winamax;
pub mod wpn;
pub mod wpt;

use crate::RoomParser;

/// Returns all Group B room parsers in priority detection order.
/// `SupremaAndH2n4Parser` is registered LAST so specific room parsers match first while
/// Suprema (`SPMA_`) and any remaining H2N4 PS-dialect room are still parsed cleanly.
pub fn parsers() -> Vec<Box<dyn RoomParser>> {
    vec![
        Box::new(clubgg::ClubGgParser),
        Box::new(ipoker::IPokerParser),
        Box::new(winamax::WinamaxParser),
        Box::new(wpn::WpnParser),
        Box::new(wpt::WptParser),
        Box::new(chico::ChicoParser),
        Box::new(partypoker::PartyPokerParser),
        Box::new(ps_rooms::PPPOKER),
        Box::new(ps_rooms::POKERDOM),
        Box::new(ps_rooms::XPOKER),
        Box::new(ps_rooms::VBET),
        Box::new(ps_rooms::AUTOPILOTPOKER),
        Box::new(suprema::SupremaAndH2n4Parser),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use pd_model::{
        canonicalize_and_verify, ev_flags, hand_flags, ActionKind, Currency, GameFormat, GameType,
        Room, Street, UNIT_SCALE,
    };
    use std::fs::File;
    use std::io::{BufRead, BufReader, Read};
    use std::path::Path;

    fn split_by_prefixes(text: &str, prefixes: &[&str]) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        for raw_line in text.trim_start_matches('\u{feff}').lines() {
            let line = raw_line.trim_end_matches('\r');
            let is_head = prefixes.iter().any(|p| line.starts_with(p));
            if is_head && !cur.trim().is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            if is_head || !cur.is_empty() {
                cur.push_str(line);
                cur.push('\n');
            }
        }
        if !cur.trim().is_empty() {
            out.push(cur);
        }
        out
    }

    fn split_clubgg(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        for raw_line in text.trim_start_matches('\u{feff}').lines() {
            let line = raw_line.trim_end_matches('\r');
            let t = line.trim();
            let is_sep = t.starts_with("====") && t.ends_with("====");
            if is_sep && !cur.trim().is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            if is_sep || !cur.is_empty() {
                cur.push_str(line);
                cur.push('\n');
            }
        }
        if !cur.trim().is_empty() {
            out.push(cur);
        }
        out
    }

    fn verify_batch(
        label: &str,
        parser: &dyn RoomParser,
        hands: &[String],
        expected_room: Room,
    ) -> (usize, usize) {
        let mut ok = 0usize;
        let mut bad = 0usize;
        let mut sample_errs: Vec<String> = Vec::new();
        for (i, h) in hands.iter().enumerate() {
            assert!(
                parser.can_parse(h),
                "[{label}] can_parse returned false on hand #{i}: {:?}",
                h.lines().take(2).collect::<Vec<_>>()
            );
            match parser.parse_hand(h) {
                Ok(raw) => {
                    assert_eq!(raw.room, expected_room, "[{label}] wrong room on hand #{i}");
                    match canonicalize_and_verify(raw, (i + 1) as u64, 1) {
                        Ok(ch) => {
                            assert!(
                                ch.accounting.imbalance_units.abs()
                                    <= 100.max(ch.hand_rec.bb_units / 100),
                                "[{label}] unexpected imbalance on hand {}",
                                ch.room_hand_id
                            );
                            ok += 1;
                        }
                        Err(e) => {
                            bad += 1;
                            if sample_errs.len() < 10 {
                                let head = h.lines().next().unwrap_or("");
                                sample_errs.push(format!("hand #{i} ({head}): {e}"));
                            }
                        }
                    }
                }
                Err(e) => {
                    bad += 1;
                    if sample_errs.len() < 10 {
                        let head = h.lines().next().unwrap_or("");
                        sample_errs.push(format!("parse #{i} ({head}): {e}"));
                    }
                }
            }
        }
        eprintln!("[{label}] total={} ok={ok} bad={bad}", hands.len());
        for err in &sample_errs {
            eprintln!("  ERR: {err}");
        }
        (ok, bad)
    }

    #[test]
    fn unit_wpn_gross_rake_synthesized_folds_and_empty_nick() {
        // Synthetic WPN hand testing ALL critical WPN invariants simultaneously:
        // - gross collected (includes $1.00 rake -> must deduct $1.00 so net = $19.00, imbalance = 0)
        // - empty nick `Seat 5:  ($100.00)` -> `"__EMPTY_SEAT_5"`
        // - passive omitted folds for Seat 5 (UTG) and Seat 1 (CO) -> synthesized in clockwise order!
        // - `will be allowed to play after the button` skipped cleanly
        let hh = "\
Hand #9990001 - Holdem (No Limit) - $1.00/$2.00 - 2025/11/01 12:00:00 UTC
Sedgwick 6-max Seat #2 is the button
Seat 1: COPlayer ($200.00)
Seat 2: BTNPlayer ($200.00)
Seat 3: SBPlayer ($200.00)
Seat 4: BBPlayer ($200.00)
Seat 5:  ($100.00)
Seat 6: HJPlayer ($200.00)
Seat 7: LateGuy will be allowed to play after the button
SBPlayer posts the small blind $1.00
BBPlayer posts the big blind $2.00
*** HOLE CARDS ***
HJPlayer raises $9.00 to $9.00
BTNPlayer folds
SBPlayer folds
BBPlayer calls $7.00
*** FLOP *** [Js 6c Kd]
Main pot $18.00 | Rake $1.00
BBPlayer checks
HJPlayer bets $10.00
BBPlayer folds
Uncalled bet ($10.00) returned to HJPlayer
HJPlayer does not show
*** SUMMARY ***
Total pot $19.00 | Rake $1.00
Seat 1: COPlayer and did not bet
Seat 2: BTNPlayer (button) folded on the Pre-Flop and did not bet
Seat 3: SBPlayer (small blind) folded on the Pre-Flop
Seat 4: BBPlayer (big blind) folded on the Flop
Seat 5:  and did not bet
Seat 6: HJPlayer did not showed and won $19.00
";
        let parser = wpn::WpnParser;
        assert!(parser.can_parse(hh));
        let raw = parser.parse_hand(hh).expect("parse WPN");
        assert_eq!(raw.seats.len(), 6); // LateGuy skipped!
        assert_eq!(raw.seats[4].player_name, "__EMPTY_SEAT_5");

        // Verify clockwise synthesized folds: Seat 5 (UTG) BEFORE HJPlayer's raise, Seat 1 (CO) AFTER HJPlayer's raise!
        let pf_decisions: Vec<(u8, ActionKind, bool)> = raw
            .events
            .iter()
            .filter(|e| e.street == Street::Preflop && e.action.is_decision())
            .map(|e| (e.actor_seat, e.action, e.synthesized))
            .collect();
        assert_eq!(
            pf_decisions,
            vec![
                (5, ActionKind::Fold, true),
                (6, ActionKind::Raise, false),
                (1, ActionKind::Fold, true),
                (2, ActionKind::Fold, false),
                (3, ActionKind::Fold, false),
                (4, ActionKind::Call, false),
            ]
        );

        let ch = canonicalize_and_verify(raw, 1, 1).expect("canonicalize WPN");
        assert_eq!(ch.accounting.imbalance_units, 0);
        // Put in = SB $1 + BB $9 + HJ $9 = $19; Rake = $1 -> HJ collected net $18, net profit = +$9!
        assert_eq!(ch.accounting.total_collected, 18 * UNIT_SCALE);
        assert_eq!(ch.accounting.rake_units, 1 * UNIT_SCALE);
        let hj = ch.players.iter().find(|p| p.player_name == "HJPlayer").unwrap();
        assert_eq!(hj.rec.net_units, 9 * UNIT_SCALE);
        // Synthesized fold flag set in EventV2Rec
        let synth_cnt = ch
            .events
            .iter()
            .filter(|e| (e.flags & ev_flags::SYNTHESIZED_FOLD) != 0)
            .count();
        assert_eq!(synth_cnt, 2);
    }

    #[test]
    fn unit_winamax_pko_negative_level_hu_raise_over_allin_and_uncalled() {
        let hh = "\
Winamax Poker - Tournament102 - W SERIES KO\" buyIn: 9€ + 9€ + 2€ level: -1 - HandId: #990011-5-1641064861 - Holdem no limit (100/200) - 2022/01/01 19:21:01 UTC
Table 'W SERIES KO(512034707)#01' 6-max (real money) Seat #1 is the button
Seat 1: Hero (5000, 10€ bounty)
Seat 2: Shorty (1000, 15.50€ bounty)
*** ANTE/BLINDS ***
Hero posts small blind 100
Shorty posts big blind 200
Dealt to Hero [Ah As]
*** PRE-FLOP ***
Hero raises 400 to 600
Shorty raises 400 to 1000 and is all-in
Hero raises 4000 to 5000 and is all-in
*** FLOP *** [3c Ad 4s]
*** TURN *** [3c Ad 4s][Jd]
*** RIVER *** [3c Ad 4s Jd][8d]
*** SHOW DOWN ***
Shorty shows [Kh Kd] (One pair : Kings)
Hero shows [Ah As] (Three of a kind : Aces)
Hero collected 6000 from pot
*** SUMMARY ***
Total pot 6000 | No rake
Board: [3c Ad 4s Jd 8d]
Seat 1: Hero (button) (small blind) showed [Ah As] and won 6000
Seat 2: Shorty (big blind) showed [Kh Kd] and lost
";
        let parser = winamax::WinamaxParser;
        assert!(parser.can_parse(hh));
        let raw = parser.parse_hand(hh).expect("parse Winamax");
        assert_eq!(raw.format, GameFormat::Pko);
        assert_eq!(raw.tournament_level, -1);
        assert_eq!(raw.buyin_cents, 2000);
        assert_eq!(raw.bounty_pool_cents, 900);
        assert_eq!(raw.seats[0].bounty, 10 * UNIT_SCALE);
        assert_eq!(raw.seats[1].bounty, 155_000);
        assert_eq!(raw.boards.lens[0], 5);

        // Hero's second preflop action (push over Shorty's all-in) MUST be normalized to Call!
        let hero_pf_acts: Vec<ActionKind> = raw
            .events
            .iter()
            .filter(|e| e.actor_seat == 1 && e.street == Street::Preflop && e.action.is_decision())
            .map(|e| e.action)
            .collect();
        assert_eq!(hero_pf_acts, vec![ActionKind::Raise, ActionKind::Call]);

        let ch = canonicalize_and_verify(raw, 2, 1).expect("canonicalize Winamax");
        assert_eq!(ch.accounting.imbalance_units, 0);
        assert!((ch.hand_rec.flags & hand_flags::HAS_PKO) != 0);
        let hero = ch.players.iter().find(|p| p.player_name == "Hero").unwrap();
        assert_eq!(hero.rec.net_units, 1000 * UNIT_SCALE);
    }

    #[test]
    fn unit_chico_hu_allin_call_written_as_raise_normalized() {
        // Chico HU call-as-raise normalization pattern (#1581460932)
        let hh = "\
PokerStars Hand #1581460932: Tournament #83b-655d9c, $109 USD Hold'em No Limit - Level (4000/8000) - 2026/01/15 18:00:00 UTC
Table 'CHC_37726902 6' 6-max Seat #1 is the button
Seat 1: ChicoHero (212470 in chips)
Seat 2: ShortAllIn (115915 in chips)
Seat 3: FolderBB (150000 in chips)
ChicoHero: posts the ante 960
ShortAllIn: posts the ante 960
FolderBB: posts the ante 960
ShortAllIn: posts small blind 4000
FolderBB: posts big blind 8000
*** HOLE CARDS ***
Dealt to ChicoHero [Ah Kh]
ChicoHero: raises 8000 to 16000
ShortAllIn: raises 98955 to 114955 and is all-in
FolderBB: folds
ChicoHero: raises 96555 to 211510 and is all-in
Uncalled bet (96555) returned to ChicoHero
*** FLOP *** [2c 7d 9s]
*** TURN *** [2c 7d 9s] [Qc]
*** RIVER *** [2c 7d 9s Qc] [3h]
*** SHOW DOWN ***
ChicoHero: shows [Ah Kh]
ShortAllIn: shows [Qd Jd]
ShortAllIn collected 240790 from pot
*** SUMMARY ***
Total pot 240790 | Rake 0
Board [2c 7d 9s Qc 3h]
";
        let parser = chico::ChicoParser;
        assert!(parser.can_parse(hh));
        let raw = parser.parse_hand(hh).expect("parse Chico");
        let hero_pf: Vec<ActionKind> = raw
            .events
            .iter()
            .filter(|e| e.actor_seat == 1 && e.street == Street::Preflop && e.action.is_decision())
            .map(|e| e.action)
            .collect();
        // Second action normalized from fake Raise -> Call!
        assert_eq!(hero_pf, vec![ActionKind::Raise, ActionKind::Call]);

        let ch = canonicalize_and_verify(raw, 3, 1).expect("canonicalize Chico");
        assert_eq!(ch.accounting.imbalance_units, 0);
        let k = ch.players.iter().find(|p| p.player_name == "ChicoHero").unwrap();
        assert_eq!(k.rec.net_units, -115_915 * UNIT_SCALE);
    }

    #[test]
    fn unit_wpt_room_by_table_without_wpt_in_header_and_suprema_fallback() {
        // WPT MTT where header has no "WPT" word
        let wpt_hh = "\
PokerStars Hand #17404353142628430001: Tournament #262843, $110 GOLD USD Hold'em No Limit - Level II (50/100) - 2025/02/24 22:15:14 UTC
Table 'WPT_262843 1' 8-max Seat #7 is the button
Seat 1: 1593049 (16744 in chips)
Seat 7: 4814469 (9640 in chips)
4814469: posts the ante 10
1593049: posts the ante 10
4814469: posts small blind 50
1593049: posts big blind 100
*** HOLE CARDS ***
4814469: folds
Uncalled bet (50) returned to 1593049
1593049 collected 120 from pot
*** SUMMARY ***
Total pot 120 | Rake 0
";
        let wpt = wpt::WptParser;
        assert!(wpt.can_parse(wpt_hh));
        let raw = wpt.parse_hand(wpt_hh).expect("parse WPT");
        assert_eq!(raw.room, Room::WptGlobal);
        let ch = canonicalize_and_verify(raw, 4, 1).expect("verify WPT");
        assert_eq!(ch.accounting.imbalance_units, 0);

        // Suprema SPMA_ + generic H2N4 fallback
        let spma_hh = "\
PokerStars Hand #778899001: Tournament #551122, $50+$5 USD Hold'em No Limit - Level IV (200/400) - 2026/05/01 14:10:00 UTC
Table 'SPMA_551122 3' 8-max Seat #1 is the button
Seat 1: Alice (20000 in chips)
Seat 2: Bob (18000 in chips)
Alice: posts small blind 200
Bob: posts big blind 400
*** HOLE CARDS ***
Alice: calls 200
Bob: checks
*** FLOP *** [Ah Kd 2c]
Bob: bets 400
Alice: folds
Uncalled bet (400) returned to Bob
Bob collected 800 from pot
*** SUMMARY ***
Total pot 800 | Rake 0
";
        let sup = suprema::SupremaAndH2n4Parser;
        assert!(sup.can_parse(spma_hh));
        let raw_s = sup.parse_hand(spma_hh).expect("parse Suprema");
        assert_eq!(raw_s.room, Room::Suprema);
        let ch_s = canonicalize_and_verify(raw_s, 5, 1).expect("verify Suprema");
        assert_eq!(ch_s.accounting.imbalance_units, 0);

        let h2n4_fallback = "\
Pokerdom Hand #44332211: Tournament #9911, ₽1000 Hold'em No Limit - Level I (50/100) - 2026/06/01 10:00:00 UTC
Table '9911 1' 6-max Seat #1 is the button
Seat 1: Ivan (10000 in chips)
Seat 2: Petr (10000 in chips)
Ivan: posts small blind 50
Petr: posts big blind 100
*** HOLE CARDS ***
Ivan: folds
Uncalled bet (50) returned to Petr
Petr collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
        assert!(sup.can_parse(h2n4_fallback));
        let raw_f = sup.parse_hand(h2n4_fallback).expect("parse H2N4 fallback");
        assert_eq!(raw_f.room, Room::Unknown);
        let ch_f = canonicalize_and_verify(raw_f, 6, 1).expect("verify H2N4 fallback");
        assert_eq!(ch_f.accounting.imbalance_units, 0);
    }

    #[test]
    fn real_corpus_wpn_cash_mtt_h2n4() {
        let parser = wpn::WpnParser;

        // 1) WPN Cash (ALL 4,260 hands in sample file)
        if let Ok(env_p) = std::env::var("PD_TEST_WPN_CASH") {
            let p2026 = Path::new(&env_p);
            if p2026.exists() {
                let txt = std::fs::read_to_string(p2026).unwrap();
                let hands = split_by_prefixes(&txt, &["Hand #"]);
                let (ok, bad) = verify_batch("WPN Cash FULL", &parser, &hands, Room::Wpn);
                assert!(ok >= 4200 && bad == 0, "WPN Cash errors: ok={ok} bad={bad}");
            }
        }

        // 1b) WPN zip (FR NL100)
        if let Ok(env_p) = std::env::var("PD_TEST_WPN_ZIP") {
            let pkh = Path::new(&env_p);
            if pkh.exists() {
                let f = File::open(pkh).unwrap();
                let mut z = zip::ZipArchive::new(f).unwrap();
                let mut hands = Vec::new();
                for i in 0..z.len().min(10) {
                    let mut e = z.by_index(i).unwrap();
                    if !e.name().unwrap().ends_with(".txt") {
                        continue;
                    }
                    let mut s = String::new();
                    e.read_to_string(&mut s).unwrap();
                    hands.extend(split_by_prefixes(&s, &["Hand #"]));
                }
                let (ok, bad) = verify_batch("WPN Zip", &parser, &hands, Room::Wpn);
                assert!(ok > 100 && bad == 0, "WPN Zip errors: ok={ok} bad={bad}");
            }
        }

        // 2) WPN Old Cash mined (`$-1.99` stacks)
        if let Ok(env_p) = std::env::var("PD_TEST_WPN_OLD") {
            let pold = Path::new(&env_p);
            if pold.exists() {
                let txt = std::fs::read_to_string(pold).unwrap();
                let hands = split_by_prefixes(&txt, &["Hand #"]);
                let (ok, bad) = verify_batch("WPN Old Mined Cash", &parser, &hands, Room::Wpn);
                assert!(ok > 0 && bad == 0, "WPN Old Cash errors: ok={ok} bad={bad}");
            }
        }

        // 3) WPN MTT (`Game Hand #...`, `will be allowed to play`)
        if let Ok(env_p) = std::env::var("PD_TEST_WPN_MTT") {
            let pmtt = Path::new(&env_p);
            if pmtt.exists() {
                let txt = std::fs::read_to_string(pmtt).unwrap();
                let hands = split_by_prefixes(&txt, &["Game Hand #"]);
                let (ok, bad) = verify_batch("WPN MTT", &parser, &hands, Room::Wpn);
                assert!(ok > 0 && bad == 0, "WPN MTT errors: ok={ok} bad={bad}");
            }
        }

        // 4) WPN H2N4 (`Winning Poker Network Hand #...`)
        if let Ok(env_p) = std::env::var("PD_TEST_WPN_H2N4") {
            let ph2n4 = Path::new(&env_p);
            if ph2n4.exists() {
                let txt = std::fs::read_to_string(ph2n4).unwrap();
                let hands = split_by_prefixes(&txt, &["Winning Poker Network Hand #"]);
                let (ok, bad) = verify_batch("WPN H2N4", &parser, &hands, Room::Wpn);
                assert!(ok > 0 && bad == 0, "WPN H2N4 errors: ok={ok} bad={bad}");
            }
        }
    }

    #[test]
    fn real_corpus_winamax() {
        let parser = winamax::WinamaxParser;
        if let Ok(env_dir) = std::env::var("PD_TEST_WINAMAX_DIR") {
            let dir = Path::new(&env_dir);
            if dir.exists() {
                let mut files: Vec<_> = std::fs::read_dir(dir)
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("txt"))
                    .collect();
                files.sort();
                let mut total_ok = 0usize;
                let mut total_bad = 0usize;
                for p in files.into_iter().take(15) {
                    let txt = std::fs::read_to_string(&p).unwrap();
                    let hands = split_by_prefixes(&txt, &["Winamax Poker"]);
                    if hands.is_empty() {
                        continue;
                    }
                    let (ok, bad) = verify_batch(
                        p.file_name().unwrap().to_str().unwrap(),
                        &parser,
                        &hands,
                        Room::Winamax,
                    );
                    total_ok += ok;
                    total_bad += bad;
                }
                eprintln!("[Winamax 15 files] total_ok={total_ok} total_bad={total_bad}");
                assert!(total_ok > 500 && total_bad == 0, "Winamax errors: ok={total_ok} bad={total_bad}");
            }
        }
    }

    #[test]
    fn real_corpus_ipoker_xml_and_h2n4() {
        // 1) Native iPoker XML inside real zip
        if let Ok(env_p) = std::env::var("PD_TEST_IPOKER_ZIP") {
            let zip_path = Path::new(&env_p);
            if zip_path.exists() {
                let file = File::open(zip_path).unwrap();
                let mut archive = zip::ZipArchive::new(file).unwrap();
                let mut ok = 0usize;
                let mut bad = 0usize;
                let mut errs = Vec::new();
                let mut files_checked = 0usize;
                for i in 0..archive.len() {
                    let mut entry = archive.by_index(i).unwrap();
                    if !entry.name().unwrap().ends_with(".xml") || entry.size() < 200 {
                        continue;
                    }
                    let mut xml = String::new();
                    entry.read_to_string(&mut xml).unwrap();
                    let parsed = ipoker::parse_xml_session(&xml);
                    for (gidx, res) in parsed.into_iter().enumerate() {
                        match res.and_then(|r| canonicalize_and_verify(r, (ok + bad + 1) as u64, 1)) {
                            Ok(ch) => {
                                assert_eq!(ch.hand_rec.room_id, Room::IPoker as u8);
                                ok += 1;
                            }
                            Err(e) => {
                                bad += 1;
                                if errs.len() < 10 {
                                    errs.push(format!("{} game #{gidx}: {e}", entry.name().unwrap()));
                                }
                            }
                        }
                    }
                    files_checked += 1;
                    if files_checked >= 5 {
                        break;
                    }
                }
                eprintln!("[iPoker XML] files={files_checked} ok={ok} bad={bad}");
                for e in &errs {
                    eprintln!("  ERR: {e}");
                }
                assert!(ok > 100 && bad == 0, "iPoker XML failures: ok={ok} bad={bad}");
            }
        }

        // 2) iPoker H2N4 text format
        if let Ok(env_p) = std::env::var("PD_TEST_IPOKER_H2N4") {
            let ph2n4 = Path::new(&env_p);
            if ph2n4.exists() {
                let parser = ipoker::IPokerParser;
                let txt = std::fs::read_to_string(ph2n4).unwrap();
                let hands = split_by_prefixes(&txt, &["IPoker Hand #"]);
                let (ok, bad) = verify_batch("iPoker H2N4", &parser, &hands, Room::IPoker);
                assert!(ok > 0 && bad == 0, "iPoker H2N4 errors: ok={ok} bad={bad}");
            }
        }
    }

    #[test]
    fn real_corpus_wpt_cash_and_mtt() {
        let parser = wpt::WptParser;

        // 1) WPT Cash sample (stream first 300 hands)
        if let Ok(env_p) = std::env::var("PD_TEST_WPT_CASH") {
            let cash_path = Path::new(&env_p);
            if cash_path.exists() {
                let f = File::open(cash_path).unwrap();
                let mut reader = BufReader::new(f);
                let mut hands = Vec::new();
                let mut cur = String::new();
                let mut line = String::new();
                while hands.len() < 300 {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    let l = line.trim_end_matches(&['\r', '\n'][..]);
                    if l.starts_with("PokerStars Hand #") || l.starts_with("Poker Hand #") || l.starts_with("WPT ") {
                        if !cur.trim().is_empty() {
                            hands.push(std::mem::take(&mut cur));
                            if hands.len() >= 300 {
                                break;
                            }
                        }
                    }
                    cur.push_str(l);
                    cur.push('\n');
                }
                let (ok, bad) = verify_batch("WPT Cash", &parser, &hands, Room::WptGlobal);
                assert!(ok >= 295 && bad <= 5, "WPT Cash errors: ok={ok} bad={bad}");
            }
        }

        // 2) WPT MTT zip
        if let Ok(env_p) = std::env::var("PD_TEST_WPT_MTT_ZIP") {
            let mtt_zip = Path::new(&env_p);
            if mtt_zip.exists() {
                let f = File::open(mtt_zip).unwrap();
                let mut z = zip::ZipArchive::new(f).unwrap();
                let mut hands = Vec::new();
                for i in 0..z.len().min(5) {
                    let mut e = z.by_index(i).unwrap();
                    if !e.name().unwrap().ends_with(".txt") {
                        continue;
                    }
                    let mut s = String::new();
                    e.read_to_string(&mut s).unwrap();
                    hands.extend(split_by_prefixes(&s, &["PokerStars Hand #", "Poker Hand #", "WPT "]));
                }
                let (ok, bad) = verify_batch("WPT MTT", &parser, &hands, Room::WptGlobal);
                assert!(ok > 0 && bad == 0, "WPT MTT errors: ok={ok} bad={bad}");
            }
        }
    }

    #[test]
    fn real_corpus_chico_converted_and_h2n4() {
        let parser = chico::ChicoParser;

        if let Ok(env_p) = std::env::var("PD_TEST_CHICO_OLD") {
            let p_old = Path::new(&env_p);
            if p_old.exists() {
                let txt = std::fs::read_to_string(p_old).unwrap();
                let hands = split_by_prefixes(&txt, &["PokerStars Hand #"]);
                let (ok, bad) = verify_batch("Chico 2021 CHC_", &parser, &hands, Room::Chico);
                assert!(ok > 0 && bad == 0, "Chico 2021 errors: ok={ok} bad={bad}");
            }
        }

        if let Ok(env_p) = std::env::var("PD_TEST_CHICO_ZIP") {
            let p_zip = Path::new(&env_p);
            if p_zip.exists() {
                let f = File::open(p_zip).unwrap();
                let mut z = zip::ZipArchive::new(f).unwrap();
                let mut s = String::new();
                z.by_index(0).unwrap().read_to_string(&mut s).unwrap();
                let hands: Vec<String> = split_by_prefixes(&s, &["PokerStars Hand #"]).into_iter().take(400).collect();
                let (ok, bad) = verify_batch("Chico zip", &parser, &hands, Room::Chico);
                assert!(ok > 0 && bad == 0, "Chico zip errors: ok={ok} bad={bad}");
            }
        }

        if let Ok(env_p) = std::env::var("PD_TEST_CHICO_H2N4") {
            let p_h2n4 = Path::new(&env_p);
            if p_h2n4.exists() {
                let txt = std::fs::read_to_string(p_h2n4).unwrap();
                let hands = split_by_prefixes(&txt, &["Chico Hand #"]);
                let (ok, bad) = verify_batch("Chico H2N4", &parser, &hands, Room::Chico);
                assert!(ok > 0 && bad == 0, "Chico H2N4 errors: ok={ok} bad={bad}");
            }
        }
    }

    #[test]
    fn real_corpus_clubgg_plo5_and_plo6_2x_board() {
        let parser = clubgg::ClubGgParser;

        // 1) ENTIRE real PLO5 file
        if let Ok(env_p) = std::env::var("PD_TEST_CLUBGG_PLO5") {
            let p_plo5 = Path::new(&env_p);
            if p_plo5.exists() {
            let txt = std::fs::read_to_string(p_plo5).unwrap();
            let hands = split_clubgg(&txt);
            let mut ok = 0usize;
            let mut bad = 0usize;
            let mut saw_observer = false;
            let mut saw_timing = false;
            let mut saw_rit = false;
            let mut saw_bbj = false;
            let mut errs = Vec::new();
            for (i, h) in hands.iter().enumerate() {
                assert!(parser.can_parse(h));
                match parser.parse_hand(h) {
                    Ok(raw) => {
                        assert_eq!(raw.room, Room::ClubGG);
                        assert_eq!(raw.game_type, GameType::Plo5);
                        assert_eq!(raw.currency, Currency::Usd);
                        if raw.events.iter().any(|e| {
                            e.street == Street::Meta
                                && matches!(
                                    e.action,
                                    ActionKind::ObserverEnter
                                        | ActionKind::ObserverSitDown
                                        | ActionKind::ObserverBuyin
                                )
                        }) {
                            saw_observer = true;
                        }
                        if raw.events.iter().any(|e| e.time_ms > 0) {
                            saw_timing = true;
                        }
                        if raw.is_rit {
                            saw_rit = true;
                        }
                        if raw.jackpot_units > 0 {
                            saw_bbj = true;
                        }
                        match canonicalize_and_verify(raw, (i + 1) as u64, 1) {
                            Ok(ch) => {
                                assert!(ch.players.iter().all(|p| p.rec.hole_len == 5));
                                ok += 1;
                            }
                            Err(e) => {
                                bad += 1;
                                if errs.len() < 10 {
                                    errs.push(format!("PLO5 hand #{i}: {e}"));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        bad += 1;
                        if errs.len() < 10 {
                            errs.push(format!("PLO5 parse #{i}: {e}"));
                        }
                    }
                }
            }
            eprintln!("[ClubGG PLO5] total={} ok={ok} bad={bad} observer={saw_observer} timing={saw_timing} rit={saw_rit} bbj={saw_bbj}", hands.len());
            for e in &errs {
                eprintln!("  ERR: {e}");
            }
            assert!(ok > 100 && bad == 0, "ClubGG PLO5 errors: ok={ok} bad={bad}");
            assert!(saw_observer && saw_timing && saw_rit && saw_bbj);
            }
        }

        // 2) ENTIRE real PLO6 2x BOARD file
        if let Ok(env_p) = std::env::var("PD_TEST_CLUBGG_PLO6") {
            let p_plo6 = Path::new(&env_p);
            if p_plo6.exists() {
            let txt = std::fs::read_to_string(p_plo6).unwrap();
            let hands = split_clubgg(&txt);
            let mut ok = 0usize;
            let mut bad = 0usize;
            let mut saw_two_boards = false;
            let mut saw_board_1_collect = false;
            let mut saw_bomb = false;
            let mut saw_observer = false;
            let mut errs = Vec::new();
            for (i, h) in hands.iter().enumerate() {
                assert!(parser.can_parse(h));
                match parser.parse_hand(h) {
                    Ok(raw) => {
                        assert_eq!(raw.room, Room::ClubGG);
                        assert_eq!(raw.game_type, GameType::Plo6);
                        if raw.is_two_boards && raw.boards.num_boards == 2 {
                            saw_two_boards = true;
                        }
                        if raw.events.iter().any(|e| e.action == ActionKind::Collect && e.board_idx == 1) {
                            saw_board_1_collect = true;
                        }
                        if raw.is_bomb_pot {
                            saw_bomb = true;
                        }
                        if raw.events.iter().any(|e| e.street == Street::Meta) {
                            saw_observer = true;
                        }
                        match canonicalize_and_verify(raw, (i + 1) as u64, 1) {
                            Ok(ch) => {
                                assert!(ch.players.iter().all(|p| p.rec.hole_len == 6));
                                assert!((ch.hand_rec.flags & hand_flags::HAS_TWO_BOARDS) != 0);
                                ok += 1;
                            }
                            Err(e) => {
                                bad += 1;
                                if errs.len() < 10 {
                                    errs.push(format!("PLO6 hand #{i}: {e}"));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        bad += 1;
                        if errs.len() < 10 {
                            errs.push(format!("PLO6 parse #{i}: {e}"));
                        }
                    }
                }
            }
            eprintln!("[ClubGG PLO6 2x BOARD] total={} ok={ok} bad={bad} 2boards={saw_two_boards} b1_collect={saw_board_1_collect} bomb={saw_bomb} obs={saw_observer}", hands.len());
            for e in &errs {
                eprintln!("  ERR: {e}");
            }
            assert!(ok > 50 && bad == 0, "ClubGG PLO6 errors: ok={ok} bad={bad}");
            assert!(saw_two_boards && saw_board_1_collect && saw_bomb && saw_observer);
            }
        }

        // 3) ClubGG H2N4 `CGG_` zip
        if let Ok(env_p) = std::env::var("PD_TEST_CLUBGG_ZIP") {
            let p_cgg = Path::new(&env_p);
            if p_cgg.exists() {
                let f = File::open(p_cgg).unwrap();
                let mut z = zip::ZipArchive::new(f).unwrap();
                let mut hands = Vec::new();
                for i in 0..z.len() {
                    let mut e = z.by_index(i).unwrap();
                    if !e.name().unwrap().ends_with(".txt") || e.size() < 200 {
                        continue;
                    }
                    let mut s = String::new();
                    e.read_to_string(&mut s).unwrap();
                    hands.extend(split_by_prefixes(&s, &["PokerStars Hand #"]));
                    if hands.len() >= 200 {
                        hands.truncate(200);
                        break;
                    }
                }
                let (ok, bad) = verify_batch("ClubGG CGG_ H2N4", &parser, &hands, Room::ClubGG);
                assert!(ok > 0 && bad == 0, "ClubGG CGG_ errors: ok={ok} bad={bad}");
            }
        }
    }

    #[test]
    fn parse_hand_auto_routes_all_group_b_rooms_without_group_a_collision() {
        // Verify parse_hand_auto (group_a first, then group_b) routes PS-prefixed Group B rooms cleanly!
        let cases: &[(&str, Room)] = &[
            (
                "PokerStars Hand #17404353142628430001: Tournament #262843, $110 GOLD USD Hold'em No Limit - Level II (50/100) - 2025/02/24 22:15:14 UTC\nTable 'WPT_262843 1' 8-max Seat #1 is the button\nSeat 1: A (1000 in chips)\nSeat 2: B (1000 in chips)\nA: posts small blind 50\nB: posts big blind 100\n*** HOLE CARDS ***\nA: folds\nUncalled bet (50) returned to B\nB collected 100 from pot\n*** SUMMARY ***\nTotal pot 100 | Rake 0\n",
                Room::WptGlobal,
            ),
            (
                "PokerStars Hand #1279731528641986560: Hold'em No Limit (¥25/¥50 CNY) - 2026/05/27 20:44:20 UTC\nTable 'PKNG_USD_1279615337250770944' 8-max Seat #1 is the button\nSeat 1: A (¥5000 in chips)\nSeat 2: B (¥5000 in chips)\nA: posts small blind ¥25\nB: posts big blind ¥50\n*** HOLE CARDS ***\nA: folds\nUncalled bet (¥25) returned to B\nB collected ¥50 from pot\n*** SUMMARY ***\nTotal pot ¥50 | Rake ¥0\n",
                Room::WptGlobal,
            ),
            (
                "PokerStars Hand #01550245028: Tournament #83b-655d9c, $109 USD Hold'em No Limit - Level (50/100) - 2025/11/01 00:01:24 UTC\nTable 'CHC_37726902 6' 6-max Seat #1 is the button\nSeat 1: A (1000 in chips)\nSeat 2: B (1000 in chips)\nA: posts small blind 50\nB: posts big blind 100\n*** HOLE CARDS ***\nA: folds\nUncalled bet (50) returned to B\nB collected 100 from pot\n*** SUMMARY ***\nTotal pot 100 | Rake 0\n",
                Room::Chico,
            ),
            (
                "PokerStars Hand #1002: Tournament #55, $50+$5 USD Hold'em No Limit - Level I (50/100) - 2026/01/01 10:00:00 UTC\nTable 'WPN_55 1' 6-max Seat #1 is the button\nSeat 1: A (1000 in chips)\nSeat 2: B (1000 in chips)\nA: posts small blind 50\nB: posts big blind 100\n*** HOLE CARDS ***\nA: folds\nUncalled bet (50) returned to B\nB collected 100 from pot\n*** SUMMARY ***\nTotal pot 100 | Rake 0\n",
                Room::Wpn,
            ),
            (
                "PokerStars Hand #1003: Tournament #55, €50 EUR Hold'em No Limit - Level I (50/100) - 2026/01/01 10:00:00 UTC\nTable 'IP_55 1' 6-max Seat #1 is the button\nSeat 1: A (1000 in chips)\nSeat 2: B (1000 in chips)\nA: posts small blind 50\nB: posts big blind 100\n*** HOLE CARDS ***\nA: folds\nUncalled bet (50) returned to B\nB collected 100 from pot\n*** SUMMARY ***\nTotal pot 100 | Rake 0\n",
                Room::IPoker,
            ),
            (
                "PokerStars Hand #1004: Tournament #55, $50 USD Hold'em No Limit - Level I (50/100) - 2026/01/01 10:00:00 UTC\nTable 'CGG_55 1' 6-max Seat #1 is the button\nSeat 1: A (1000 in chips)\nSeat 2: B (1000 in chips)\nA: posts small blind 50\nB: posts big blind 100\n*** HOLE CARDS ***\nA: folds\nUncalled bet (50) returned to B\nB collected 100 from pot\n*** SUMMARY ***\nTotal pot 100 | Rake 0\n",
                Room::ClubGG,
            ),
            (
                "PokerStars Hand #1005: Tournament #55, $50 USD Hold'em No Limit - Level I (50/100) - 2026/01/01 10:00:00 UTC\nTable 'SPMA_55 1' 6-max Seat #1 is the button\nSeat 1: A (1000 in chips)\nSeat 2: B (1000 in chips)\nA: posts small blind 50\nB: posts big blind 100\n*** HOLE CARDS ***\nA: folds\nUncalled bet (50) returned to B\nB collected 100 from pot\n*** SUMMARY ***\nTotal pot 100 | Rake 0\n",
                Room::Suprema,
            ),
            (
                "PokerStars Hand #1006: Tournament #55, $2 USD Hold'em No Limit - Level I (50/100) - 2026/01/01 10:00:00 UTC\nTable 'WPTG_55 1' 6-max Seat #1 is the button\nSeat 1: A (1000 in chips)\nSeat 2: B (1000 in chips)\nA: posts small blind 50\nB: posts big blind 100\n*** HOLE CARDS ***\nA: folds\nUncalled bet (50) returned to B\nB collected 100 from pot\n*** SUMMARY ***\nTotal pot 100 | Rake 0\n",
                Room::WptGlobal,
            ),
            (
                "PokerStars Hand #1007: Tournament #55, $2 USD Hold'em No Limit - Level I (50/100) - 2026/01/01 10:00:00 UTC\nTable 'PPP_55 0' 8-max Seat #1 is the button\nSeat 1: A (1000 in chips)\nSeat 2: B (1000 in chips)\nA: posts small blind 50\nB: posts big blind 100\n*** HOLE CARDS ***\nA: folds\nUncalled bet (50) returned to B\nB collected 100 from pot\n*** SUMMARY ***\nTotal pot 100 | Rake 0\n",
                Room::PPPoker,
            ),
            (
                "PokerStars Hand #1008: Tournament #55, $2 USD Hold'em No Limit - Level I (50/100) - 2026/01/01 10:00:00 UTC\nTable 'PDOM_55 0' 8-max Seat #1 is the button\nSeat 1: A (1000 in chips)\nSeat 2: B (1000 in chips)\nA: posts small blind 50\nB: posts big blind 100\n*** HOLE CARDS ***\nA: folds\nUncalled bet (50) returned to B\nB collected 100 from pot\n*** SUMMARY ***\nTotal pot 100 | Rake 0\n",
                Room::Pokerdom,
            ),
            (
                "PokerStars Hand #1009: Tournament #55, $2 USD Hold'em No Limit - Level I (50/100) - 2026/01/01 10:00:00 UTC\nTable 'XPK_55 0' 8-max Seat #1 is the button\nSeat 1: A (1000 in chips)\nSeat 2: B (1000 in chips)\nA: posts small blind 50\nB: posts big blind 100\n*** HOLE CARDS ***\nA: folds\nUncalled bet (50) returned to B\nB collected 100 from pot\n*** SUMMARY ***\nTotal pot 100 | Rake 0\n",
                Room::XPoker,
            ),
            (
                "PokerStars Hand #1010: Tournament #55, $2 USD Hold'em No Limit - Level I (50/100) - 2026/01/01 10:00:00 UTC\nTable 'VBET_55 0' 8-max Seat #1 is the button\nSeat 1: A (1000 in chips)\nSeat 2: B (1000 in chips)\nA: posts small blind 50\nB: posts big blind 100\n*** HOLE CARDS ***\nA: folds\nUncalled bet (50) returned to B\nB collected 100 from pot\n*** SUMMARY ***\nTotal pot 100 | Rake 0\n",
                Room::VBet,
            ),
        ];
        for (i, &(raw, expected)) in cases.iter().enumerate() {
            let parsed = crate::parse_hand_auto(raw)
                .unwrap_or_else(|e| panic!("case #{i} ({expected:?}) failed: {e}"));
            assert_eq!(parsed.room, expected, "case #{i} misrouted!");
            let ch = canonicalize_and_verify(parsed, (i + 1) as u64, 1).unwrap();
            assert_eq!(ch.accounting.imbalance_units, 0);
        }
    }

    #[test]
    fn archive_stream_plus_parse_hand_auto_end_to_end() {
        // Verify archive::split_hands_stream -> parse_hand_auto -> canonicalize_and_verify
        // end-to-end on real files configured via PD_TEST_* env vars.
        let file_specs: &[(&str, Room, usize)] = &[
            ("PD_TEST_CLUBGG_PLO6", Room::ClubGG, 97),
            ("PD_TEST_WINAMAX_SAMPLE", Room::Winamax, 90),
            ("PD_TEST_WPN_MTT", Room::Wpn, 60),
            ("PD_TEST_CHICO_OLD", Room::Chico, 111),
        ];
        for &(var_name, expected_room, expected_min) in file_specs {
            let Ok(path_str) = std::env::var(var_name) else {
                continue;
            };
            let p = Path::new(&path_str);
            if !p.exists() {
                continue;
            }
            let f = File::open(p).unwrap();
            let mut ok = 0usize;
            let mut bad = 0usize;
            crate::archive::split_hands_stream(f, |raw_hand| {
                match crate::parse_hand_auto(&raw_hand)
                    .and_then(|r| {
                        assert_eq!(r.room, expected_room, "wrong auto room for {path_str}");
                        canonicalize_and_verify(r, (ok + bad + 1) as u64, 1)
                    }) {
                    Ok(_) => ok += 1,
                    Err(e) => {
                        bad += 1;
                        eprintln!("E2E ERR ({path_str}): {e}");
                    }
                }
            })
            .unwrap();
            eprintln!("[E2E archive+auto {expected_room:?}] ok={ok} bad={bad}");
            assert!(ok >= expected_min && bad == 0, "E2E failure on {path_str}: ok={ok} bad={bad}");
        }

        // Also test iPoker XML through archive::split_hands_stream -> parse_hand_auto!
        if let Ok(ip_env) = std::env::var("PD_TEST_IPOKER_ZIP") {
            let ip_zip = Path::new(&ip_env);
            if ip_zip.exists() {
                let f = File::open(ip_zip).unwrap();
                let mut z = zip::ZipArchive::new(f).unwrap();
                let mut ok = 0usize;
                let mut bad = 0usize;
                for i in 0..z.len() {
                    let entry = z.by_index(i).unwrap();
                    if !entry.name().unwrap().ends_with(".xml") || entry.size() < 200 {
                        continue;
                    }
                    crate::archive::split_hands_stream(entry, |raw_hand| {
                        match crate::parse_hand_auto(&raw_hand).and_then(|r| {
                            assert_eq!(r.room, Room::IPoker);
                            canonicalize_and_verify(r, (ok + bad + 1) as u64, 1)
                        }) {
                            Ok(_) => ok += 1,
                            Err(e) => {
                                bad += 1;
                                eprintln!("E2E iPoker XML ERR: {e}");
                            }
                        }
                    })
                    .unwrap();
                    break;
                }
                eprintln!("[E2E archive+auto iPoker XML] ok={ok} bad={bad}");
                assert!(ok > 100 && bad == 0, "E2E iPoker XML failure: ok={ok} bad={bad}");
            }
        }
    }

    #[test]
    fn clubgg_zero_sb_dead_sb_and_sb_on_btn_assign_exact_positions() {
        use pd_model::{pf_flags, Position};

        // 1. Live zero-SB seat between BTN (#4) and BB (#6) — real ClubGG #436857411:
        //    80353976 (Seat 6) posted BB ¥400 and defended BB vs UTG (86615635, Seat 8).
        //    Must NOT be mislabeled UTG (which caused false Cold Call EP)!
        let h_zero_sb = "\
PokerStars Hand #436857411: Tournament #3249036, Freeroll Hold'em No Limit - Level (0/400) - 2026/04/03 18:35:54 UTC
Table 'CGG_3249036 1' 8-max Seat #4 is the button
Seat 1: 75694279 (¥16756 in chips)
Seat 2: 76019333 (¥27509 in chips)
Seat 3: 94056528 (¥61788 in chips)
Seat 4: 34814470 (¥19312 in chips)
Seat 5: 81159934 (¥23563 in chips)
Seat 6: 80353976 (¥37089 in chips)
Seat 8: 86615635 (¥17122 in chips)
75694279: posts the ante ¥50
76019333: posts the ante ¥50
94056528: posts the ante ¥50
34814470: posts the ante ¥50
81159934: posts the ante ¥50
80353976: posts the ante ¥50
86615635: posts the ante ¥50
80353976: posts big blind ¥400
*** HOLE CARDS ***
Dealt to 80353976 [Kh 3h]
86615635: raises ¥400 to ¥800
75694279: folds
76019333: folds
94056528: folds
34814470: folds
81159934: folds
80353976: calls ¥400
*** FLOP *** [Ah 6c 6s]
80353976: checks
86615635: bets ¥1075
80353976: raises ¥2838 to ¥3913
86615635: calls ¥2838
*** TURN *** [Ah 6c 6s] [4d]
80353976: checks
86615635: checks
*** RIVER *** [Ah 6c 6s 4d] [Ks]
80353976: checks
86615635: checks
*** SHOW DOWN ***
80353976: shows [Kh 3h] (two pair, Kings and Sixes)
86615635: shows [As Qc] (two pair, Aces and Sixes)
86615635 collected ¥9776 from pot
*** SUMMARY ***
Total pot ¥9776 | Rake ¥0
Board [Ah 6c 6s 4d Ks]
Seat 1: 75694279 folded before Flop (didn't bet)
Seat 2: 76019333 folded before Flop (didn't bet)
Seat 3: 94056528 folded before Flop (didn't bet)
Seat 4: 34814470 (button) folded before Flop (didn't bet)
Seat 5: 81159934 (big blind) folded before Flop (didn't bet)
Seat 6: 80353976 showed [Kh 3h] and lost with two pair, Kings and Sixes
Seat 8: 86615635 showed [As Qc] and won (¥9776) with two pair, Aces and Sixes
";
        let ch1 = canonicalize_and_verify(crate::parse_hand_auto(h_zero_sb).unwrap(), 1, 1).unwrap();
        let pos_of = |ch: &pd_model::CanonicalHand, name: &str| {
            Position::from_u8(
                ch.players
                    .iter()
                    .find(|p| p.player_name == name)
                    .unwrap()
                    .rec
                    .position,
            )
        };
        assert_eq!(pos_of(&ch1, "34814470"), Position::Btn);
        assert_eq!(pos_of(&ch1, "81159934"), Position::Sb);
        assert_eq!(pos_of(&ch1, "80353976"), Position::Bb);
        assert_eq!(pos_of(&ch1, "86615635"), Position::Utg);
        assert_eq!(pos_of(&ch1, "75694279"), Position::Lj);
        assert_eq!(pos_of(&ch1, "76019333"), Position::Hj);
        assert_eq!(pos_of(&ch1, "94056528"), Position::Co);
        assert_eq!(ch1.hand_rec.flags & pd_model::hand_flags::HAS_DEAD_SB, 0);

        // 2. Genuine dead SB (Seat 1 empty between BTN #8 and BB #2) — real ClubGG #436855057:
        let h_dead_sb = "\
PokerStars Hand #436855057: Tournament #3249036, Freeroll Hold'em No Limit - Level (0/400) - 2026/04/03 18:32:27 UTC
Table 'CGG_3249036 1' 8-max Seat #8 is the button
Seat 2: 76019333 (¥23839 in chips)
Seat 3: 94056528 (¥65608 in chips)
Seat 4: 34814470 (¥20112 in chips)
Seat 5: 81159934 (¥23213 in chips)
Seat 6: 80353976 (¥36189 in chips)
Seat 8: 86615635 (¥17322 in chips)
76019333: posts the ante ¥50
94056528: posts the ante ¥50
34814470: posts the ante ¥50
81159934: posts the ante ¥50
80353976: posts the ante ¥50
86615635: posts the ante ¥50
76019333: posts big blind ¥400
*** HOLE CARDS ***
Dealt to 80353976 [Jc Ts]
94056528: folds
34814470: folds
81159934: folds
80353976: raises ¥400 to ¥800
86615635: folds
76019333: calls ¥400
*** FLOP *** [6d Kc 5h]
76019333: checks
80353976: bets ¥627
76019333: folds
Uncalled bet (¥627) returned to 80353976
80353976 collected ¥1900 from pot
*** SUMMARY ***
Total pot ¥1900 | Rake ¥0
Board [6d Kc 5h]
Seat 2: 76019333 (big blind) folded on the Flop
Seat 3: 94056528 folded before Flop (didn't bet)
Seat 4: 34814470 folded before Flop (didn't bet)
Seat 5: 81159934 folded before Flop (didn't bet)
Seat 6: 80353976 collected (¥1900)
Seat 8: 86615635 (button) folded before Flop (didn't bet)
";
        let ch2 = canonicalize_and_verify(crate::parse_hand_auto(h_dead_sb).unwrap(), 2, 1).unwrap();
        assert_eq!(pos_of(&ch2, "86615635"), Position::Btn);
        assert_eq!(pos_of(&ch2, "76019333"), Position::Bb);
        assert_eq!(pos_of(&ch2, "94056528"), Position::Utg);
        assert_eq!(pos_of(&ch2, "80353976"), Position::Co);
        assert_ne!(ch2.hand_rec.flags & pd_model::hand_flags::HAS_DEAD_SB, 0);

        // 3. 3+-handed SB-on-BTN (Seat 8 posts SB and is BTN; Seat 1 posts BB immediately after BTN):
        let h_sb_on_btn = "\
PokerStars Hand #401281057: Tournament #2960815, Freeroll Hold'em No Limit - Level (100/200) - 2026/01/27 16:27:57 UTC
Table 'CGG_2960815 1' 8-max Seat #8 is the button
Seat 1: 71655548 (¥14310 in chips)
Seat 4: 25747428 (¥15000 in chips)
Seat 5: 93979602 (¥15260 in chips)
Seat 7: 48372422 (¥27565 in chips)
Seat 8: 40874063 (¥17046 in chips)
71655548: posts the ante ¥30
25747428: posts the ante ¥30
93979602: posts the ante ¥30
48372422: posts the ante ¥30
40874063: posts the ante ¥30
71655548: posts big blind ¥200
40874063: posts small blind ¥100
*** HOLE CARDS ***
Dealt to 48372422 [Ts 8h]
25747428: raises ¥200 to ¥400
93979602: folds
48372422: folds
40874063: folds
71655548: calls ¥200
*** FLOP *** [8d 8s 6h]
71655548: checks
25747428: checks
*** TURN *** [8d 8s 6h] [Jh]
71655548: checks
25747428: bets ¥787
71655548: calls ¥787
*** RIVER *** [8d 8s 6h Jh] [Qs]
71655548: checks
25747428: bets ¥2624
71655548: folds
Uncalled bet (¥2624) returned to 25747428
25747428 collected ¥2624 from pot
*** SUMMARY ***
Total pot ¥2624 | Rake ¥0
Board [8d 8s 6h Jh Qs]
Seat 1: 71655548 (big blind) folded on the River
Seat 4: 25747428 collected (¥2624)
Seat 5: 93979602 folded before Flop (didn't bet)
Seat 7: 48372422 folded before Flop (didn't bet)
Seat 8: 40874063 (button) folded before Flop
";
        let ch3 = canonicalize_and_verify(crate::parse_hand_auto(h_sb_on_btn).unwrap(), 3, 1).unwrap();
        assert_eq!(pos_of(&ch3, "40874063"), Position::Btn);
        assert_eq!(pos_of(&ch3, "71655548"), Position::Bb);
        assert_eq!(pos_of(&ch3, "25747428"), Position::Lj);
        assert_eq!(pos_of(&ch3, "93979602"), Position::Hj);
        assert_eq!(pos_of(&ch3, "48372422"), Position::Co);
        let btn_p = ch3.players.iter().find(|p| p.player_name == "40874063").unwrap();
        assert_ne!(btn_p.rec.preflop_flags & pf_flags::SB_ON_BTN, 0);
    }

    #[test]
    fn ipoker_missing_win_quarantines_and_winamax_ko_word_boundary() {
        // 1) iPoker Cash XML with missing <win> on pot ($20) must quarantine, NOT become 100% rake!
        let ipoker_no_win = r#"<session sessioncode="12345">
<general>
  <gametype>Holdem NL €0.50/€1</gametype>
  <smallblind>€0.50</smallblind>
  <bigblind>€1</bigblind>
  <currency>EUR</currency>
</general>
<game gamecode="987654321">
  <general>
    <startdate>2026-05-01 12:00:00</startdate>
    <players>
      <player seat="1" name="Hero" chips="€100" dealer="1" win="€0" bet="€10"/>
      <player seat="2" name="Villain" chips="€100" dealer="0" win="€0" bet="€10"/>
    </players>
  </general>
  <round no="0">
    <action no="1" player="Hero" type="1" sum="€0.50"/>
    <action no="2" player="Villain" type="2" sum="€1"/>
  </round>
  <round no="1">
    <cards type="Pocket" player="Hero">Ah Kh</cards>
    <action no="3" player="Hero" type="23" sum="€10"/>
    <action no="4" player="Villain" type="3" sum="€9"/>
  </round>
  <round no="2"><cards type="Flop">2c 7d 9h</cards></round>
  <round no="3"><cards type="Turn">Jc</cards></round>
  <round no="4"><cards type="River">4s</cards></round>
</game>
</session>"#;
        let parsed = ipoker::parse_xml_session(ipoker_no_win);
        assert_eq!(parsed.len(), 1);
        let raw_ip = parsed.into_iter().next().unwrap().expect("xml structural parse");
        assert_eq!(raw_ip.rake_units, 0, "100% missing pot must not become rake");
        let res = canonicalize_and_verify(raw_ip, 401, 1);
        assert!(res.is_err(), "missing win in iPoker cash hand must quarantine");

        // 2) Winamax MTT whose title contains "ko" inside another word ("Kokoro") must stay MTT, not PKO
        let wmx_mtt = "\
Winamax Poker - Tournament \"Kokoro Deepstack\" buyIn: 9€ + 1€ level: 1 - HandId: #123456789-1-1777636800 - Holdem no limit (50/100) - 2026/05/01 12:00:00 UTC
Table: 'Kokoro Deepstack(123456789)#001' 6-max (real money) Seat #1 is the button
Seat 1: Hero (10000)
Seat 2: Villain (10000)
*** ANTE/BLINDS ***
Hero posts small blind 50
Villain posts big blind 100
Dealt to Hero [As Ah]
*** PRE-FLOP ***
Hero raises 150 to 250
Villain folds
*** SUMMARY ***
Total pot 350 | No rake
Seat 1: Hero (small blind) (button) won 350
Seat 2: Villain (big blind) folded on the pre-flop
";
        let raw_wmx = crate::parse_hand_auto(wmx_mtt).expect("parse winamax Kokoro MTT");
        assert_eq!(raw_wmx.format, GameFormat::Mtt);

        // 3) iPoker XML with <currency>Chips</currency> + <tournamentcurrency>EUR</tournamentcurrency> resolves EUR buy-in
        let ipoker_tcur = ipoker_no_win
            .replace("<gametype>Holdem NL €0.50/€1</gametype>", "<tournamentcode>7788</tournamentcode>\n  <tournamentname>Daily Deepstack</tournamentname>\n  <buyin>10+1</buyin>\n  <currency>Chips</currency>\n  <tournamentcurrency>EUR</tournamentcurrency>\n  <gametype>Holdem NL</gametype>")
            .replace("<smallblind>€0.50</smallblind>", "<smallblind>50</smallblind>")
            .replace("<bigblind>€1</bigblind>", "<bigblind>100</bigblind>")
            .replace("chips=\"€100\"", "chips=\"10000\"")
            .replace("win=\"€0\" bet=\"€10\"", "win=\"0\" bet=\"1000\"")
            .replace("sum=\"€0.50\"", "sum=\"50\"")
            .replace("sum=\"€1\"", "sum=\"100\"")
            .replace("sum=\"€10\"", "sum=\"1000\"")
            .replace("sum=\"€9\"", "sum=\"900\"");
        let parsed_tcur = ipoker::parse_xml_session(&ipoker_tcur);
        assert_eq!(parsed_tcur.len(), 1);
        let raw_tcur = parsed_tcur.into_iter().next().unwrap().expect("parse ipoker tournamentcurrency");
        assert!(raw_tcur.buyin_known);
        assert_eq!(raw_tcur.buyin_currency, Currency::Eur);
        assert_eq!(raw_tcur.buyin_cents, 1100);
    }

    #[test]
    fn wave4_parser_utf8_bounds_overflow_and_blinds_perf() {
        assert!(!common::table_has_prefix("Я", "ABC"));
        assert!(!common::table_has_prefix("Table 'Я'", "ABC"));
        assert!(!common::table_has_prefix("Table: 'é'", "EUR"));
        assert!(common::table_has_prefix("Table 'Яблоко 1'", "Яблоко"));

        assert_eq!(common::parse_level(&"M".repeat(100)), i16::MAX);
        assert_eq!(
            common::parse_timestamp_utc("2026/05/01 12:00:00 +99:99"),
            common::parse_timestamp_utc("2026/05/01 12:00:00 UTC")
        );

        let t0 = std::time::Instant::now();
        let evil = format!("{}(50/100)", "(".repeat(50_000));
        assert_eq!(
            common::parse_blinds_paren(&evil),
            Some((50 * UNIT_SCALE, 100 * UNIT_SCALE, 0))
        );
        assert!(
            t0.elapsed().as_millis() < 200,
            "parse_blinds_paren took too long: {:?}",
            t0.elapsed()
        );

        let mut extra_seats = String::new();
        for s in 3..=34u8 {
            extra_seats.push_str(&format!("Seat {s}: Extra{s} (10000)\n"));
        }
        let wmx_malformed = format!(
            "Winamax Poker - Tournament \"Hardening\" buyIn: 9€ + 1€ level: 1 - HandId: #999000111-1-1777636800 - Holdem no limit (50/100) - 2026/05/01 12:00:00 UTC\n\
Table: 'Hardening(999000111)#001' 6-max (real money) Seat #1 is the button\n\
Seat 1: Hero (10000)\n\
Seat 1: Dup (10000)\n\
Seat 99: Ghost (10000)\n\
Seat 2: Villain (10000)\n\
{extra_seats}\
*** ANTE/BLINDS ***\n\
Hero posts small blind 50\n\
Villain posts big blind 100\n\
Dealt to Hero [As Ah]\n\
*** PRE-FLOP ***\n\
Hero raises 150 to 250\n\
Villain folds\n\
*** SUMMARY ***\n\
Total pot 350 | No rake\n\
Seat 1: Hero (small blind) (button) won 350\n\
Seat 2: Villain (big blind) folded on the pre-flop\n"
        );
        let parsed = crate::parse_hand_auto(&wmx_malformed)
            .expect("malformed Winamax seat numbers must parse without panicking");
        assert!(parsed.seats.len() <= 31, "seats must be capped <= 31, got {}", parsed.seats.len());
        assert!(
            parsed.seats.iter().all(|s| s.seat_no > 0 && s.seat_no < 32 && s.player_name != "Ghost" && s.player_name != "Dup"),
            "Seat 99 and duplicate Seat 1 must be ignored"
        );
    }

    #[test]
    fn v5060_winamax_cash_variants_never_mtt_and_wpn_sitout_dropped() {
        let mk_wmx = |header_mid: &str, blinds: &str, stacks: &str, summary_extra: &str| {
            format!(
                "Winamax Poker - {header_mid} - HandId: #2199172320981942274-12-1777636800 - Holdem no limit ({blinds}) - 2026/05/01 12:00:00 UTC\n\
Table: 'Nevada' 6-max (real money) Seat #1 is the button\n\
{stacks}\
*** ANTE/BLINDS ***\n\
Hero posts small blind 0.25€\n\
Villain posts big blind 0.50€\n\
Dealt to Hero [Ah Ad]\n\
*** PRE-FLOP ***\n\
Hero folds\n\
*** SUMMARY ***\n\
{summary_extra}\
Seat 1: Hero (small blind) (button) folded on the Pre-Flop\n\
Seat 2: Villain (big blind) won\n"
            )
        };
        for (mid, expected_fmt) in [
            ("ESCAPE \"Nevada\"", GameFormat::SnapZoom),
            ("Hold-up \"Paris\"", GameFormat::SnapZoom),
            ("GoFast \"London\"", GameFormat::SnapZoom),
            ("Short Track \"Montreal\"", GameFormat::Cash),
            ("Incognito \"Rome\"", GameFormat::Cash),
            ("Fight Club \"Tokyo\"", GameFormat::Cash),
        ] {
            let hh = mk_wmx(
                mid,
                "0.25€/0.50€",
                "Seat 1: Hero (50€)\nSeat 2: Villain (50€)\n",
                "Total pot 0.75€ | No rake\n",
            );
            let raw = crate::parse_hand_auto(&hh).expect(mid);
            assert_eq!(raw.room, Room::Winamax, "{mid}");
            assert_eq!(raw.format, expected_fmt, "{mid} must never be MTT");
            assert_eq!(raw.currency, Currency::Eur, "{mid} currency must be EUR");
            assert!(raw.tournament_id.is_none(), "{mid} tournament_id must be None");
        }

        // Unmarked Winamax header with Rake > 0 must still be Cash
        let wmx_raked = "\
Winamax Poker - SpecialTable - HandId: #7770001-1-1777636800 - Holdem no limit (1/2) - 2026/05/01 12:00:00 UTC
Table: 'SpecialTable' 6-max (real money) Seat #1 is the button
Seat 1: Hero (200)
Seat 2: Villain (200)
*** ANTE/BLINDS ***
Hero posts small blind 1
Villain posts big blind 2
Dealt to Hero [As Ks]
*** PRE-FLOP ***
Hero calls 1
Villain checks
*** FLOP *** [2c 7d 9h]
Villain bets 4
Hero calls 4
*** SUMMARY ***
Total pot 10.50 | Rake 1.50€
Seat 2: Villain showed [Ah Kd] and won 10.50€
";
        let raw_raked = crate::parse_hand_auto(wmx_raked).expect("winamax raked");
        assert_eq!(raw_raked.format, GameFormat::Cash);
        assert_ne!(raw_raked.currency, Currency::Chips);

        // Real Winamax Tournament whose title happens to contain "Escape" MUST stay MTT!
        let wmx_escape_mtt = "\
Winamax Poker - Tournament \"Great Escape\" buyIn: 9€ + 1€ level: 1 - HandId: #8880001-1-1777636800 - Holdem no limit (50/100) - 2026/05/01 12:00:00 UTC
Table: 'Great Escape(8880001)#001' 6-max (real money) Seat #1 is the button
Seat 1: Hero (10000)
Seat 2: Villain (10000)
*** ANTE/BLINDS ***
Hero posts small blind 50
Villain posts big blind 100
Dealt to Hero [As Ah]
*** PRE-FLOP ***
Hero raises 150 to 250
Villain folds
*** SUMMARY ***
Total pot 350 | No rake
Seat 1: Hero (small blind) (button) won 350
Seat 2: Villain (big blind) folded on the pre-flop
";
        let raw_esc_mtt = crate::parse_hand_auto(wmx_escape_mtt).expect("winamax escape MTT");
        assert_eq!(raw_esc_mtt.format, GameFormat::Mtt);
        assert_eq!(raw_esc_mtt.currency, Currency::Chips);

        // WPN Cash hand (#1594967877 style): Seat 3 sitting out (omitted from SUMMARY) must be dropped,
        // while passive active folder (Seat 1 in SUMMARY) stays and gets synthesized fold.
        let wpn_sitout = "\
Hand #1594967877 - Holdem(No Limit) - $0.50/$1 - 2023/03/06 05:08:40 UTC
Lakewood 6-max Seat #2 is the button
Seat 1: PassiveAct ($100)
Seat 2: BtnPlayer ($100)
Seat 3: SitOutGhost ($100)
Seat 4: SbPlayer ($108.45)
Seat 5: BbPlayer ($45.98)
Seat 6: CoPlayer ($100)
SbPlayer posts the small blind $0.50
BbPlayer posts the big blind $1
*** HOLE CARDS ***
CoPlayer raises $3 to $3
BtnPlayer folds
SbPlayer folds
BbPlayer folds
Uncalled bet ($2) returned to CoPlayer
CoPlayer does not show
*** SUMMARY ***
Total pot $2.50
Seat 1: PassiveAct and did not bet
Seat 2: BtnPlayer (button) folded on the Pre-Flop
Seat 4: SbPlayer (small blind) folded on the Pre-Flop
Seat 5: BbPlayer (big blind) folded on the Pre-Flop
Seat 6: CoPlayer did not showed and won $2.50
";
        let raw_wpn = crate::parse_hand_auto(wpn_sitout).expect("parse WPN sitout cash");
        assert_eq!(raw_wpn.seats.len(), 5, "SitOutGhost absent from SUMMARY must be dropped");
        assert!(raw_wpn.seats.iter().all(|s| s.player_name != "SitOutGhost"));
        assert!(raw_wpn.seats.iter().any(|s| s.player_name == "PassiveAct"));
        let ch_wpn = canonicalize_and_verify(raw_wpn, 50, 1).expect("canonicalize WPN");
        assert_eq!(ch_wpn.players.len(), 5);
        assert!(ch_wpn.players.iter().all(|p| p.player_name != "SitOutGhost"));
    }
}
