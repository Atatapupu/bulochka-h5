use std::collections::HashMap;
use std::path::Path;

use pd_model::{
    canonicalize_and_verify, compute_hand_dedup_key, hand_flags, pf_flags, ActionKind, Currency,
    GameFormat, GameType, QuarantineReason, Room, UNIT_SCALE,
};

use crate::archive::{split_hands_str, stream_hands_from_file};
use crate::group_a::ggpoker::{remap_hero_name, GGPokerParser};
use crate::parse_hand_auto;
use crate::RoomParser;

fn parse_simple_per_json(path: &Path) -> HashMap<String, f64> {
    let txt = std::fs::read_to_string(path).expect("read per-all.json");
    let mut map = HashMap::new();
    let trimmed = txt.trim().trim_start_matches('{').trim_end_matches('}');
    for entry in trimmed.split(',') {
        let Some((k, v)) = entry.split_once(':') else {
            continue;
        };
        let key = k.trim().trim_matches('"').to_owned();
        if let Ok(val) = v.trim().parse::<f64>() {
            map.insert(key, val);
        }
    }
    map
}

#[test]
fn real_coinpoker_merged_2721_zero_imbalance_and_exact_net() {
    let (Ok(merged_env), Ok(per_env)) = (
        std::env::var("PD_TEST_COINPOKER_MERGED"),
        std::env::var("PD_TEST_COINPOKER_PER"),
    ) else {
        return;
    };
    let path = Path::new(&merged_env);
    let per_path = Path::new(&per_env);
    if !path.exists() || !per_path.exists() {
        return;
    }
    let per = parse_simple_per_json(per_path);

    let mut total = 0usize;
    let mut ok = 0usize;
    let mut failures: Vec<(String, String)> = Vec::new();
    let mut net_diffs: Vec<(String, f64, f64)> = Vec::new();
    let mut rit_count = 0usize;
    let mut splash_count = 0usize;
    let mut straddle_count = 0usize;
    let mut hero_net_sum: i64 = 0;

    stream_hands_from_file(path, |_src, raw_txt| {
        total += 1;
        match parse_hand_auto(&raw_txt) {
            Ok(parsed) => {
                let hid = parsed.room_hand_id.clone();
                assert_eq!(parsed.room, Room::CoinPoker);
                match canonicalize_and_verify(parsed, total as u64, 1) {
                    Ok(ch) => {
                        ok += 1;
                        assert_eq!(ch.accounting.imbalance_units, 0, "imbalance on #{hid}");
                        if (ch.hand_rec.flags & hand_flags::HAS_RIT) != 0 {
                            rit_count += 1;
                        }
                        if ch.events.iter().any(|e| e.action == ActionKind::SplashDrop as u8) {
                            splash_count += 1;
                        }
                        if (ch.hand_rec.flags & hand_flags::HAS_STRADDLE) != 0 {
                            straddle_count += 1;
                        }
                        if let Some(hero) = ch.players.iter().find(|p| p.player_name == "Hero") {
                            hero_net_sum += hero.rec.net_units;
                            if let Some(&expected) = per.get(&hid) {
                                let actual = hero.rec.net_units as f64 / UNIT_SCALE as f64;
                                if (actual - expected).abs() > 0.015 {
                                    net_diffs.push((hid, actual, expected));
                                }
                            }
                        }
                    }
                    Err(e) => failures.push((hid, format!("canonicalize: {e}"))),
                }
            }
            Err(e) => failures.push((format!("idx={total}"), format!("parse: {e}"))),
        }
    })
    .expect("stream merged.txt");

    println!(
        "CoinPoker merged.txt: total={total}, ok={ok}, fail={}, rit={rit_count}, splash={splash_count}, straddle={straddle_count}, hero_net={:.2}",
        failures.len(),
        hero_net_sum as f64 / UNIT_SCALE as f64
    );
    for (id, msg) in failures.iter().take(10) {
        println!("  FAIL {id}: {msg}");
    }
    for (id, a, e) in net_diffs.iter().take(10) {
        println!("  NET DIFF {id}: actual={a:.2} expected={e:.2}");
    }

    assert_eq!(total, 2721);
    assert_eq!(failures.len(), 0, "CoinPoker merged.txt must have 0 failures");
    assert_eq!(net_diffs.len(), 0, "Hero net must match per-all.json on all 2721 hands");
    assert_eq!(splash_count, 7);
    assert_eq!(straddle_count, 11);
    assert!(rit_count >= 20);
}

#[test]
fn real_coinpoker_bombpot_and_h2n4_zip() {
    // 1. BombPot + multi-run in unconverted hand history file
    if let Ok(unconv_env) = std::env::var("PD_TEST_COINPOKER_UNCONV") {
        let unconv = Path::new(&unconv_env);
        if unconv.exists() {
        let mut checked = 0usize;
        let mut ok = 0usize;
        let mut bomb_pots = 0usize;
        let mut fails: Vec<(String, String)> = Vec::new();
        stream_hands_from_file(unconv, |_src, h| {
            if checked >= 3000 {
                return;
            }
            checked += 1;
            match parse_hand_auto(&h).and_then(|p| canonicalize_and_verify(p, checked as u64, 1)) {
                Ok(ch) => {
                    ok += 1;
                    if (ch.hand_rec.flags & hand_flags::HAS_BOMB_POT) != 0 {
                        bomb_pots += 1;
                        assert!(ch.hand_rec.num_boards >= 2);
                    }
                }
                Err(e) => {
                    let head = h.lines().next().unwrap_or("").to_owned();
                    fails.push((head, e.to_string()));
                }
            }
        })
        .expect("stream unconv");
        println!(
            "CoinPoker unconv sample: checked={checked}, ok={ok}, fail={}, bomb_pots={bomb_pots}",
            fails.len()
        );
        for (hd, err) in fails.iter().take(10) {
            println!("  UNCONV FAIL: {hd} -> {err}");
        }
        assert!(ok > 0);
        assert!(bomb_pots > 0, "expected BombPot hands in unconv sample");
        assert!(
            fails.len() * 100 <= checked,
            "unexpected failure rate in CoinPoker unconv: {}/{}",
            fails.len(),
            checked
        );
        }
    }

    // 2. H2N4 zip archive
    if let Ok(h2n4_env) = std::env::var("PD_TEST_COINPOKER_H2N4_ZIP") {
        let h2n4_zip = Path::new(&h2n4_env);
        if h2n4_zip.exists() {
        let mut checked = 0usize;
        let mut ok = 0usize;
        let mut fails: Vec<(String, String)> = Vec::new();
        stream_hands_from_file(h2n4_zip, |_src, h| {
            if checked >= 1500 {
                return;
            }
            checked += 1;
            match parse_hand_auto(&h).and_then(|p| canonicalize_and_verify(p, checked as u64, 1)) {
                Ok(ch) => {
                    ok += 1;
                    assert_eq!(ch.hand_rec.room_id, Room::CoinPoker as u8);
                }
                Err(e) => {
                    let head = h.lines().next().unwrap_or("").to_owned();
                    fails.push((head, e.to_string()));
                }
            }
        })
        .expect("stream h2n4 zip");
        println!(
            "CoinPoker H2N4 zip sample: checked={checked}, ok={ok}, quarantined={}",
            fails.len()
        );
        for (hd, err) in fails.iter().take(10) {
            println!("  H2N4 QUARANTINE: {hd} -> {err}");
        }
        assert!(ok >= 1490, "expected >= 99.3% clean on CoinPoker H2N4 zip, got {ok}/{checked}");
        // Every quarantined hand in Statname H2N4 mining zip must be an honest ChipImbalance (no parse errors)
        for (hd, err) in &fails {
            assert!(
                err.contains("chip conservation failed"),
                "unexpected non-accounting error on {hd}: {err}"
            );
        }
        }
    }
}

#[test]
fn real_poker888_corpora() {
    let mut files: Vec<(&str, std::path::PathBuf, usize)> = Vec::new();
    for (label, var_name) in [
        ("888 Cash", "PD_TEST_POKER888_CASH"),
        ("888 Snap", "PD_TEST_POKER888_SNAP"),
        ("888 MTT", "PD_TEST_POKER888_MTT"),
        ("888 BLAST", "PD_TEST_POKER888_BLAST"),
        ("888 PLO4", "PD_TEST_POKER888_PLO4"),
    ] {
        if let Ok(p) = std::env::var(var_name) {
            files.push((label, std::path::PathBuf::from(p), 2000usize));
        }
    }
    if let Ok(sng_dir) = std::env::var("PD_TEST_POKER888_SNG_DIR") {
        if let Ok(entries) = std::fs::read_dir(sng_dir) {
            let mut sng_paths: Vec<std::path::PathBuf> = entries
                .filter_map(|e| e.ok().map(|x| x.path()))
                .filter(|p| p.metadata().map(|m| m.len() > 0).unwrap_or(false))
                .collect();
            sng_paths.sort();
            if let Some(first_sng) = sng_paths.into_iter().next() {
                files.push(("888 SNG", first_sng, 2000usize));
            }
        }
    }

    for (label, p, limit) in files {
        if !p.exists() {
            continue;
        }
        let mut checked = 0usize;
        let mut ok = 0usize;
        let mut fixed_short_bb = 0usize;
        let mut plo4_count = 0usize;
        let mut fails: Vec<(String, String)> = Vec::new();

        stream_hands_from_file(&p, |_src, h| {
            if checked >= limit {
                return;
            }
            checked += 1;
            match parse_hand_auto(&h) {
                Ok(parsed) => {
                    let hid = parsed.room_hand_id.clone();
                    assert_eq!(parsed.room, Room::Poker888);
                    if parsed.fixed_short_bb {
                        fixed_short_bb += 1;
                    }
                    if parsed.game_type == GameType::Plo4 {
                        plo4_count += 1;
                    }
                    match canonicalize_and_verify(parsed, checked as u64, 1) {
                        Ok(_) => ok += 1,
                        Err(e) => fails.push((hid, format!("canonicalize: {e}"))),
                    }
                }
                Err(e) => {
                    let head = h.lines().next().unwrap_or("").to_owned();
                    fails.push((head, format!("parse: {e}")));
                }
            }
        })
        .expect("stream 888 file");

        println!(
            "{label}: checked={checked}, ok={ok}, fail={}, fixed_short_bb={fixed_short_bb}, plo4={plo4_count}",
            fails.len()
        );
        for (id, err) in fails.iter().take(10) {
            println!("  {label} FAIL {id}: {err}");
        }
        assert!(checked > 0);
        assert!(
            fails.len() * 200 <= checked,
            "{label}: too many failures ({}/{})",
            fails.len(),
            checked
        );
        if label == "888 PLO4" {
            assert!(plo4_count > 100, "expected PLO4 hands");
        }
    }
}

#[test]
fn real_pokerstars_and_ggpoker_corpora() {
    let mut ps_files: Vec<(&str, std::path::PathBuf, Room, usize)> = Vec::new();
    for (label, var_name, room, limit) in [
        ("PS PKO", "PD_TEST_PS_PKO", Room::PokerStars, 2000usize),
        ("PS $1050 HR PKO", "PD_TEST_PS_HR", Room::PokerStars, 2000usize),
        ("GG H2N3", "PD_TEST_GG_H2N3", Room::GGPoker, 2000usize),
        ("GG AoF #AF", "PD_TEST_GG_AOF", Room::GGPoker, 500usize),
        ("GG Spin&Gold #SG", "PD_TEST_GG_SPIN", Room::GGPoker, 500usize),
    ] {
        if let Ok(p) = std::env::var(var_name) {
            ps_files.push((label, std::path::PathBuf::from(p), room, limit));
        }
    }

    for (label, p, expected_room, limit) in ps_files {
        if !p.exists() {
            continue;
        }
        let mut checked = 0usize;
        let mut ok = 0usize;
        let mut fails: Vec<(String, String)> = Vec::new();

        stream_hands_from_file(&p, |_src, h| {
            if checked >= limit {
                return;
            }
            checked += 1;
            match parse_hand_auto(&h) {
                Ok(parsed) => {
                    let hid = parsed.room_hand_id.clone();
                    assert_eq!(parsed.room, expected_room, "{label} wrong room on #{hid}");
                    match canonicalize_and_verify(parsed, checked as u64, 1) {
                        Ok(_) => ok += 1,
                        Err(e) => fails.push((hid, format!("canonicalize: {e}"))),
                    }
                }
                Err(e) => {
                    let head = h.lines().next().unwrap_or("").to_owned();
                    fails.push((head, format!("parse: {e}")));
                }
            }
        })
        .expect("stream ps/gg file");

        println!("{label}: checked={checked}, ok={ok}, fail={}", fails.len());
        for (id, err) in fails.iter().take(10) {
            println!("  {label} FAIL {id}: {err}");
        }
        assert!(checked > 0);
        assert!(
            fails.len() * 100 <= checked,
            "{label}: too many failures ({}/{})",
            fails.len(),
            checked
        );
    }
}

#[test]
fn edge_cases_short_bb_888_leading_space_ps_clawpoker_gg_flip_and_1card_show() {
    // 1. 888 short-BB header corruption repair (3,250/1 -> 3,250/6,500)
    let raw_888_short_bb = "\
#Game No : 9990001
***** 888poker Hand History for Game 9990001 *****
3,250/1 Blinds No Limit Holdem - *** 02 05 2026 19:15:14
Tournament #123456789 $11.11 + $1.11 - Table #11 9 Max (Real Money)
Seat 10 is the button
Total number of players : 3
Seat 1: SbPlayer ( 50,000 )
Seat 3: ShortBB ( 801 )
Seat 5: BtnPlayer ( 40,000 )
SbPlayer posts ante [800]
ShortBB posts ante [800]
BtnPlayer posts ante [800]
SbPlayer posts small blind [3,250]
ShortBB posts big blind [1]
** Dealing down cards **
BtnPlayer folds
SbPlayer calls [1]
** Dealing flop ** [ 2d, 5c, 9h ]
** Dealing turn ** [ Ks ]
** Dealing river ** [ 3c ]
** Summary **
SbPlayer shows [ Ah, Qd ]
ShortBB shows [ 7c, 7d ]
BtnPlayer shows [ Js, 4s ]
ShortBB collected [ 2,402 ]
";
    let parsed_888 = parse_hand_auto(raw_888_short_bb).expect("parse 888 short BB");
    assert!(parsed_888.fixed_short_bb);
    assert_eq!(parsed_888.sb_units, 3_250 * UNIT_SCALE);
    assert_eq!(parsed_888.bb_units, 6_500 * UNIT_SCALE);
    let ch_888 = canonicalize_and_verify(parsed_888, 1, 1).expect("verify 888 short BB");
    assert_ne!(ch_888.hand_rec.flags & hand_flags::FIXED_SHORT_BB, 0);
    assert_eq!(ch_888.accounting.imbalance_units, 0);

    // 2. PokerStars Zoom Tournament + leading-space nickname (" LeadSpace1") + ClawPoker
    let raw_ps_space = "\
PokerStars Hand #261999999999: Zoom Tournament #4009999999, $50+$50+$9 USD Hold'em No Limit - Level IV (100/200) - 2026/06/08 14:00:00 ET
Table '4009999999 1' 6-max Seat #1 is the button
Seat 1:  LeadSpace1 (10000 in chips, $50 bounty)
Seat 2: Villain (10000 in chips, $50 bounty)
 LeadSpace1: posts small blind 100
Villain: posts big blind 200
*** HOLE CARDS ***
Dealt to  LeadSpace1 [As Kd]
 LeadSpace1: raises 300 to 500
Villain: folds
Uncalled bet (300) returned to  LeadSpace1
 LeadSpace1 collected 400 from pot
*** SUMMARY ***
Total pot 400 | Rake 0
Seat 1:  LeadSpace1 (button) (small blind) collected (400)
Seat 2: Villain (big blind) folded before Flop
";
    let parsed_ps = parse_hand_auto(raw_ps_space).expect("parse PS leading space");
    assert_eq!(parsed_ps.room, Room::PokerStars);
    assert_eq!(parsed_ps.format, GameFormat::Pko);
    assert_eq!(parsed_ps.seats[0].player_name, " LeadSpace1");
    let ch_ps = canonicalize_and_verify(parsed_ps, 2, 1).expect("verify PS leading space");
    assert_eq!(ch_ps.accounting.imbalance_units, 0);
    assert_eq!(ch_ps.players[0].rec.net_units, 200 * UNIT_SCALE);

    let raw_claw = raw_ps_space.replace("PokerStars Hand #", "ClawPoker Hand #");
    let parsed_claw = parse_hand_auto(&raw_claw).expect("parse ClawPoker");
    assert_eq!(parsed_claw.room, Room::ClawPoker);

    // 3. PokerStars yields WPT/Chico/WPN/iPoker/ClubGG/Suprema table prefixes to Group B
    for prefix in [
        "WPT_123",
        "WPTG_123",
        "PKNG_USD_1",
        "CHC_119",
        "WPN_999",
        "IP_777",
        "CGG_55",
        "SPMA_1",
        "PPP_1",
        "PDOM_1",
        "XPK_1",
        "VBET_1",
    ] {
        let foreign = format!(
            "PokerStars Hand #12345: Hold'em No Limit ($1/$2 USD) - 2026/01/01 12:00:00 UTC\nTable '{prefix}' 6-max Seat #1 is the button\n"
        );
        let ps = crate::group_a::pokerstars::PokerStarsParser;
        assert!(!ps.can_parse(&foreign), "PS must yield table prefix {prefix}");
    }

    // 4. GGPoker Flip&Go (posts auto-allin + 2-board RIT) + 1-card show + 2-max + Hero remap + H2N4 GG Network
    let raw_gg_flip = "\
Poker Hand #TM987654321: Tournament #777777, Flip & Go $20 Hold'em No Limit - Level1(50/100(10)) - 2026/05/01 12:00:00
Table '12' 2-max Seat #1 is the button
Seat 1: Hero (1,000 in chips)
Seat 2: abcd1234 (1,000 in chips)
Hero: posts auto-allin 1,000
abcd1234: posts auto-allin 1,000
*** HOLE CARDS ***
Dealt to Hero [Ah Kh]
Dealt to abcd1234 
*** FIRST FLOP *** [2h 7h 9c]
*** FIRST TURN *** [2h 7h 9c] [Qh]
*** FIRST RIVER *** [2h 7h 9c Qh] [3d]
*** SECOND FLOP *** [As Kd 4c]
*** SECOND TURN *** [As Kd 4c] [5s]
*** SECOND RIVER *** [As Kd 4c 5s] [8d]
*** FIRST SHOWDOWN ***
Hero: shows [Ah Kh]
abcd1234: shows [Qc Qd]
Hero collected 1,000 from pot
*** SECOND SHOWDOWN ***
Hero: shows [Ah Kh]
abcd1234: shows [Qc Qd]
Hero collected 1,000 from pot
*** SUMMARY ***
Total pot 2,000 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Hand was run twice
FIRST Board [2h 7h 9c Qh 3d]
SECOND Board [As Kd 4c 5s 8d]
Seat 1: Hero (button) showed [Ah Kh] and won (2,000)
Seat 2: abcd1234 showed [Qc Qd] and lost
";
    let mut parsed_gg = parse_hand_auto(raw_gg_flip).expect("parse GG Flip&Go");
    assert_eq!(parsed_gg.room, Room::GGPoker);
    assert!(parsed_gg.is_rit);
    assert_eq!(parsed_gg.boards.num_boards, 2);
    assert_eq!(parsed_gg.table_max, 2);
    assert_eq!(parsed_gg.seats[0].player_name, "Hero");
    remap_hero_name(&mut parsed_gg, "HeroAlphaGG");
    assert_eq!(parsed_gg.seats[0].player_name, "HeroAlphaGG");
    let ch_gg = canonicalize_and_verify(parsed_gg, 3, 1).expect("verify GG Flip&Go");
    assert_eq!(ch_gg.accounting.imbalance_units, 0);
    assert_eq!(ch_gg.players[0].rec.net_units, 1_000 * UNIT_SCALE);
    assert_ne!(ch_gg.hand_rec.flags & hand_flags::IS_HU_TABLE, 0);

    // 5. GGPoker 1-card show + all-in on ante post + H2N4 `GG Network Hand #`
    let raw_gg_1card = "\
GG Network Hand #555444333:  Tournament #999888, $10 Hold'em No Limit - Level IV (500/1000 - Ante 900) - 2026/05/01 12:00:00 UTC
Table '999888 1' 2-max Seat #1 is the button
Seat 1: Hero (686 in chips) is sitting out
Seat 2: Villain (5000 in chips)
Hero: posts the ante 900 and is all-in
Villain: posts the ante 900
Villain: posts big blind 1000
*** HOLE CARDS ***
Dealt to Hero [As Kd]
Uncalled bet (1000) returned to Villain
*** FLOP *** [2c 3d 4s]
*** TURN *** [2c 3d 4s] [9h]
*** RIVER *** [2c 3d 4s 9h] [Tc]
*** SHOWDOWN ***
Hero: shows [As]
Villain: shows [Jh 7d]
Hero collected 1586 from pot
*** SUMMARY ***
Total pot 1586 | Rake 0
Board [2c 3d 4s 9h Tc]
";
    let parsed_1c = GGPokerParser::new()
        .parse_hand(raw_gg_1card)
        .expect("parse GG H2N4 1-card + allin-on-ante");
    let ch_1c = canonicalize_and_verify(parsed_1c, 4, 1).expect("verify GG allin-on-ante");
    assert_eq!(ch_1c.accounting.imbalance_units, 0);
    // Hero only had 686 chips -> invested 686 (NOT 900!), collected 1586 => net = +900!
    assert_eq!(ch_1c.players[0].rec.net_units, 900 * UNIT_SCALE);

    // 6. CoinPoker H2N4 `9900`-prefixed ID dedup parity + `posts ante 0` + repeated folds + `*** SHOW DOWN ***`
    let k1 = compute_hand_dedup_key(Room::CoinPoker, "9900182535700158");
    let k2 = compute_hand_dedup_key(Room::CoinPoker, "182535700158");
    assert_eq!(k1, k2);

    let raw_coin_h2n4 = "\
CoinPoker Hand #990012345678: Hold'em No Limit (₮1.00/₮2.00 ante ₮0.00 CPCC) - 2026/05/01 12:00:00 GMT
Table 'NL ₮200 I' 6-max Seat #1 is the button
Seat 1: Alice (₮200.00 in chips)
Seat 2: Bob (₮200.00 in chips)
Seat 3: Carol (₮200.00 in chips)
Alice: posts the ante ₮0.00
Bob: posts the ante ₮0.00
Carol: posts the ante ₮0.00
Bob: posts small blind ₮1.00
Carol: posts big blind ₮2.00
*** HOLE CARDS ***
Dealt to Alice [Ac Ad]
Alice: raises ₮4.00 to ₮6.00
Bob: folds
Bob: folds
Carol: calls ₮4.00
*** FLOP *** [2s 7d 9c]
Carol: checks
Alice: checks
*** TURN *** [2s 7d 9c] [Kh]
Carol: checks
Alice: checks
*** RIVER *** [2s 7d 9c Kh] [3s]
Carol: checks
Alice: checks
*** SHOW DOWN ***
Alice: shows [Ac Ad]
Carol: shows [Qs Js]
Alice collected ₮12.35 from pot
*** SUMMARY ***
Total pot ₮13.00 | Rake ₮0.65
Board [2s 7d 9c Kh 3s]
";
    let parsed_cp_h2n4 = parse_hand_auto(raw_coin_h2n4).expect("parse CoinPoker H2N4 quirks");
    assert_eq!(parsed_cp_h2n4.currency, Currency::Usdt);
    let ch_cp = canonicalize_and_verify(parsed_cp_h2n4, 5, 1).expect("verify CoinPoker H2N4");
    assert_eq!(ch_cp.accounting.imbalance_units, 0);
    assert_ne!(ch_cp.players[0].rec.preflop_flags & pf_flags::WON_AT_SD, 0);
    // Repeated fold from Bob deduplicated to a single Fold event
    assert_eq!(
        ch_cp
            .events
            .iter()
            .filter(|e| e.action == ActionKind::Fold as u8)
            .count(),
        1
    );

    // Ensure QuarantineReason and split_hands_str stay exercised
    let split = split_hands_str(raw_coin_h2n4);
    assert_eq!(split.len(), 1);
    let bad = parse_hand_auto("not a poker hand");
    assert!(matches!(bad, Err(QuarantineReason::ParseError(_))));
}

#[test]
fn mega_audit_wtsd_clawpoker_cashout_as_hm3_chico_coinmtt_and_888_fixes() {
    // 1. ClawPoker native exposed cards on a fold: ALL players get hole cards, ZERO false WENT_TO_SD!
    let claw_fold = "\
ClawPoker Hand #930000000001: Tournament #93000000, $10+$0 USD Hold'em No Limit - Level I (50/100) - 2026/09/01 10:00:00 ET
Table '93000000 2' 8-max Seat #1 is the button
Seat 1: CpTest1 (10000 in chips)
Seat 2: CpTest2 (10000 in chips)
Seat 3: CpHero (10000 in chips)
CpTest1: posts the ante 13
CpTest2: posts the ante 13
CpHero: posts the ante 13
CpTest2: posts small blind 50
CpHero: posts big blind 100
*** HOLE CARDS ***
CpTest1: folds
CpTest2: raises 200 to 300
CpHero: calls 200
*** FLOP *** [5d Qc 4d]
CpTest2: bets 400
CpHero: folds
Uncalled bet (400) returned to CpTest2
CpTest2 collected 639 from pot
CpTest1: shows [5c 6d] (a pair of Fives)
CpTest2: shows [Kc Qd] (a pair of Queens)
CpHero: shows [Kh Jh] (high card King)
*** SUMMARY ***
Total pot 639 | Rake 0
Board [5d Qc 4d]
";
    let p_claw = parse_hand_auto(claw_fold).expect("parse clawpoker native");
    assert_eq!(p_claw.room, Room::ClawPoker);
    let ch_claw = canonicalize_and_verify(p_claw, 10, 1).expect("verify clawpoker native");
    assert_eq!(ch_claw.accounting.imbalance_units, 0);
    for pl in &ch_claw.players {
        assert_ne!(pl.rec.preflop_flags & pf_flags::HAS_HOLE_CARDS, 0, "all exposed cards kept");
        assert_eq!(
            pl.rec.preflop_flags & pf_flags::WENT_TO_SD,
            0,
            "fold with exposed shows must NEVER set WENT_TO_SD"
        );
    }

    // 2. PokerStars Cash Out with English word "as" in summary prose must not trigger DuplicateCard(As)
    let ps_cashout = "\
PokerStars Hand #253312979192:  Hold'em No Limit ($0.50/$1.00 - $20 Cap -  USD) - 2024/11/08 13:25:20 ET
Table 'Marion III' 6-max Seat #1 is the button
Seat 1: PlayerC1 ($45.78 in chips)
Seat 2: PlayerB2 ($41.92 in chips)
Seat 3: PlayerR3 ($20 in chips)
PlayerB2: posts small blind $0.50
PlayerR3: posts big blind $1
*** HOLE CARDS ***
PlayerC1: raises $2 to $3
PlayerB2: raises $17 to $20 and has reached the $20 cap
PlayerR3: folds
PlayerC1: calls $17 and has reached the $20 cap
*** FLOP *** [7h Js Ah]
*** TURN *** [7h Js Ah] [7s]
*** RIVER *** [7h Js Ah 7s] [4h]
*** SHOW DOWN ***
PlayerB2: shows [As Kd] (two pair, Aces and Sevens)
PlayerC1: shows [Th Qd] (a pair of Sevens)
PlayerB2 cashed out the hand for $25.28 | Cash Out Fee $0.52
*** SUMMARY ***
Total pot $41 | Rake $1
Board [7h Js Ah 7s 4h]
Seat 1: PlayerC1 (button) showed [Th Qd] and lost with a pair of Sevens
Seat 2: PlayerB2 (small blind) showed [As Kd] and won ($40) with two pair, Aces and Sevens (pot not awarded as player cashed out)
Seat 3: PlayerR3 (big blind) folded before Flop
";
    let p_co = parse_hand_auto(ps_cashout).expect("parse ps cashout");
    let ch_co = canonicalize_and_verify(p_co, 11, 1).expect("verify ps cashout");
    assert_eq!(ch_co.accounting.imbalance_units, 0);

    // 3. Chico `PokerStars Game #...` + `Table 'CHC_...'`
    let chico_game = "\
PokerStars Game #01397251721: Hold'em No Limit ($0.5/$1 USD) - 2024/11/01 13:37:51 ET
Table 'CHC_NLHE USD100: Full Ring ID_7841f334575' 9-max Seat #4 is the button
Seat 4: PlayerZ1 ($210.35 in chips)
Seat 5: PlayerM2 ($102 in chips)
Seat 8: PlayerT3 ($100 in chips)
PlayerM2: posts small blind $0.5
PlayerT3: posts big blind $1
*** HOLE CARDS ***
PlayerZ1: folds
PlayerM2: folds
Uncalled bet ($0.5) returned to PlayerT3
PlayerT3 collected $1 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0
";
    let p_ch = parse_hand_auto(chico_game).expect("parse chico game");
    assert_eq!(p_ch.room, Room::Chico);
    let ch_ch = canonicalize_and_verify(p_ch, 12, 1).expect("verify chico game");
    assert_eq!(ch_ch.accounting.imbalance_units, 0);

    // 4. HM3 iPoker Text (`GAME #...`)
    let hm3_ipk = "\
GAME #10397841139 Version:23.3.1.4 Uncalled:Y Texas Hold'em NL  Tournament 2023-11-14 20:46:48/GMT
Table Size 8
Table €1,000 GTD|Bounty Hunter Turbo, 1072823026, 1072184535 (Tournament: €1,000 GTD|Bounty Hunter Turbo Buy-In: €2.28 + €2.27 + €0.45)
Seat 1: IpkPlayer1 (€9,471.00 in chips)
Seat 2: IpkPlayer2 (€9,994.00 in chips)
Seat 5: IpkPlayer3 (€6,889.00 in chips)
Seat 6: IpkPlayer4 (€10,852.00 in chips)
Seat 10: IpkPlayer5 (€9,683.00 in chips)  DEALER
IpkPlayer1: Post Ante €6.00
IpkPlayer2: Post Ante €6.00
IpkPlayer3: Post Ante €6.00
IpkPlayer4: Post Ante €6.00
IpkPlayer5: Post Ante €6.00
IpkPlayer1: Post SB €40.00
IpkPlayer2: Post BB €80.00
*** HOLE CARDS ***
Dealt to IpkPlayer2 [SA S8]
IpkPlayer3: Raise (NF) €160.00
IpkPlayer4: Call €160.00
IpkPlayer5: Fold
IpkPlayer1: Raise (NF) €240.00
IpkPlayer2: Call €160.00
IpkPlayer3: Raise (NF) €640.00
IpkPlayer4: Call €480.00
IpkPlayer1: Call €400.00
IpkPlayer2: Fold
*** FLOP *** [H10 HJ D2]
IpkPlayer1: Check
IpkPlayer3: Check
IpkPlayer4: Check
*** TURN *** [S9]
IpkPlayer1: Check
IpkPlayer3: Check
IpkPlayer4: Bet €1,633.00
IpkPlayer1: Fold
IpkPlayer3: Call €1,633.00
*** RIVER *** [S4]
IpkPlayer3: Check
IpkPlayer4: Bet €8,573.00
IpkPlayer3: Fold
*** SUMMARY ***
Total pot €5,456.00 Rake €0.00
IpkPlayer4: wins €5,456.00
";
    assert_eq!(split_hands_str(hm3_ipk).len(), 1);
    let p_hm3 = parse_hand_auto(hm3_ipk).expect("parse hm3 ipoker");
    assert_eq!(p_hm3.room, Room::IPoker);
    let ch_hm3 = canonicalize_and_verify(p_hm3, 13, 1).expect("verify hm3 ipoker");
    assert_eq!(ch_hm3.accounting.imbalance_units, 0);

    // 5. CoinPoker MTT `₮` + mid-preflop duplicate `posts big blind` echo
    let cp_mtt = "\
PokerStars Hand #99004149790052: Tournament #54136, ₮22.73+₮2.27 USD Hold'em No Limit - Level X (500/1000) - 2026/05/05 20:33:48 UTC
Table '54136' 9-max Seat #3 is the button
Seat 1: CpPlayer1 (46084.03 in chips)
Seat 2: CpPlayer2 (10000 in chips)
Seat 3: CpPlayer3 (7850 in chips)
CpPlayer1: posts the ante 125
CpPlayer2: posts the ante 125
CpPlayer3: posts the ante 125
CpPlayer1: posts small blind 500
CpPlayer2: posts big blind 1000
*** HOLE CARDS ***
CpPlayer3: raises 6725 to 7725 and is all-in
CpPlayer1: folds
CpPlayer2: posts big blind 1000
CpPlayer2: posts big blind 1000
CpPlayer2: folds
Uncalled bet (6725) returned to CpPlayer3
CpPlayer3 collected 2875 from pot
*** SUMMARY ***
Total pot 2875 | Rake 0
";
    let p_cpm = parse_hand_auto(cp_mtt).expect("parse coinpoker mtt");
    assert_eq!(p_cpm.room, Room::CoinPoker);
    let ch_cpm = canonicalize_and_verify(p_cpm, 14, 1).expect("verify coinpoker mtt");
    assert_eq!(ch_cpm.accounting.imbalance_units, 0);
}

#[test]
fn quarantine_corrupted_allin_stack_and_allow_valid_allin_edge_cases() {
    use pd_model::QuarantineReason;

    // 1. Corrupted Chico hand #1610384969: ChcPlayer2 has fake 2,000,000 stack, no `and is all-in`,
    //    and FLOP/TURN/RIVER all run out with 0 actions while both players formally hold > 0 chips.
    let corrupted_chico = "\
PokerStars Hand #1610384969: Tournament #8d7-dc8b6a, $55 USD Hold'em No Limit - Level (22500/45000) - 2026/03/29 22:48:23 UTC
Table 'CHC_1072703383 53' 8-max Seat #2 is the button
Seat 1: ChcPlayer1 (1173773 in chips)
Seat 2: ChcPlayer2 (2000000 in chips)
Seat 3: ChcPlayer3 (1904736 in chips)
Seat 4: ChcPlayer4 (1904605 in chips)
Seat 5: ChcPlayer5 (1844874 in chips)
Seat 6: ChcPlayer6 (627680 in chips)
Seat 7: ChcPlayer7 (1717613 in chips)
Seat 8: ChcPlayer8 (463356 in chips)
ChcPlayer1: posts the ante 5400
ChcPlayer2: posts the ante 5400
ChcPlayer3: posts the ante 5400
ChcPlayer4: posts the ante 5400
ChcPlayer5: posts the ante 5400
ChcPlayer6: posts the ante 5400
ChcPlayer7: posts the ante 5400
ChcPlayer8: posts the ante 5400
ChcPlayer3: posts small blind 22500
ChcPlayer4: posts big blind 45000
*** HOLE CARDS ***
ChcPlayer5: folds
ChcPlayer6: folds
ChcPlayer7: folds
ChcPlayer8: folds
ChcPlayer1: raises 45000 to 90000
ChcPlayer2: raises 73224 to 163224
ChcPlayer3: folds
ChcPlayer4: folds
ChcPlayer1: calls 73224
*** FLOP *** [Ac 7c Kc]
*** TURN *** [Ac 7c Kc] [2s]
*** RIVER *** [Ac 7c Kc 2s] [6h]
*** SHOW DOWN ***
ChcPlayer1: shows [Qc Tc] (Flush, A high)
ChcPlayer2: shows [Kh Qs] (Pair, KK)
ChcPlayer1 collected 437148 from main pot
*** SUMMARY ***
Total pot 437148 | Rake 0
Board [Ac 7c Kc 2s 6h]
Seat 1: ChcPlayer1 showed [Qc Tc] and won (437148) with Flush, A high
Seat 2: ChcPlayer2 (button) showed [Kh Qs] and lost with
";
    let parsed_bad = parse_hand_auto(corrupted_chico).expect("raw parse chico");
    let err = canonicalize_and_verify(parsed_bad, 100, 1)
        .expect_err("corrupted Chico stack with unacted FLOP/TURN/RIVER must be quarantined");
    assert!(
        matches!(err, QuarantineReason::InvalidAction(ref msg) if msg.contains("unacted FLOP")),
        "unexpected quarantine reason: {err:?}"
    );

    // 2. Valid PokerStars all-in with `folds [3d Ac]` showing folded cards -> MUST pass cleanly!
    let valid_ps_fold_show = "\
PokerStars Hand #261602389350: Tournament #4018425020, $15+$15+$3 USD Hold'em No Limit - Level XXIV (7500/15000) - 2026/07/31 19:34:00 ET
Table '4018425020 19' 8-max Seat #5 is the button
Seat 3: PsFoldPlayer1 (94403 in chips)
Seat 4: PsFoldPlayer2 (618486 in chips)
Seat 5: PsFoldPlayer3 (218388 in chips)
Seat 6: PsFoldPlayer4 (527612 in chips)
Seat 7: PsFoldPlayer5 (133626 in chips)
PsFoldPlayer1: posts the ante 1850
PsFoldPlayer2: posts the ante 1850
PsFoldPlayer3: posts the ante 1850
PsFoldPlayer4: posts the ante 1850
PsFoldPlayer5: posts the ante 1850
PsFoldPlayer4: posts small blind 7500
PsFoldPlayer5: posts big blind 15000
*** HOLE CARDS ***
PsFoldPlayer1: raises 77553 to 92553 and is all-in
PsFoldPlayer2: raises 220556 to 313109
PsFoldPlayer3: folds
PsFoldPlayer4: folds
PsFoldPlayer5: folds [3d Ac]
Uncalled bet (220556) returned to PsFoldPlayer2
*** FLOP *** [2c 9c Th]
*** TURN *** [2c 9c Th] [8h]
*** RIVER *** [2c 9c Th 8h] [2d]
*** SHOW DOWN ***
PsFoldPlayer1: shows [Qs Qd] (two pair, Queens and Deuces)
PsFoldPlayer2: shows [As Qh] (a pair of Deuces)
PsFoldPlayer1 collected 216856 from pot
*** SUMMARY ***
Total pot 216856 | Rake 0
Board [2c 9c Th 8h 2d]
";
    let parsed_ps = parse_hand_auto(valid_ps_fold_show).expect("parse ps fold-show");
    let ch_ps = canonicalize_and_verify(parsed_ps, 101, 1)
        .expect("valid PS all-in with `folds [3d Ac]` must NOT be quarantined");
    let p5 = ch_ps.players.iter().find(|p| p.player_name == "PsFoldPlayer5").unwrap();
    assert!(p5.folded_street.is_some(), "PsFoldPlayer5 fold must be parsed");
    assert_eq!(p5.rec.hole_len, 2, "PsFoldPlayer5 shown folded cards [3d Ac] should be preserved");

    // 3. Valid CoinPoker `calls ... and is all-in` with slight stack discrepancy -> MUST mark all-in & pass!
    let valid_cp_call_allin = "\
CoinPoker Hand #2144860422: Hold'em No Limit (₮1.00/₮2.00 ante ₮0.32 CPCC) - 2026/04/02 20:34:04 GMT
Table 'NL ₮2 - 214486' 6-max Seat #3 is the button
Seat 1: CpAllinPlayer1 (₮201.18 in chips)
Seat 2: CpAllinPlayer2 (₮205.08 in chips)
Seat 3: CpAllinPlayer3 (₮318.94 in chips)
Seat 4: CpAllinPlayer4 (₮275.74 in chips)
Seat 5: CpAllinPlayer5 (₮227.44 in chips)
Seat 6: CpAllinPlayer6 (₮62.21 in chips)
CpAllinPlayer1: posts the ante ₮0.32
CpAllinPlayer2: posts the ante ₮0.32
CpAllinPlayer3: posts the ante ₮0.32
CpAllinPlayer4: posts the ante ₮0.32
CpAllinPlayer5: posts the ante ₮0.32
CpAllinPlayer6: posts the ante ₮0.32
CpAllinPlayer4: posts small blind ₮1.00
CpAllinPlayer5: posts big blind ₮2.00
*** HOLE CARDS ***
CpAllinPlayer1: folds
CpAllinPlayer2: folds
CpAllinPlayer3: folds
CpAllinPlayer4: raises ₮16.70 to ₮18.70
CpAllinPlayer5: folds
CpAllinPlayer6: calls ₮18.70
*** FLOP *** [Jc 7s 8h]
CpAllinPlayer4: bets ₮41.32
CpAllinPlayer6: calls ₮39.19 and is all-in
Uncalled bet (₮2.13) returned to CpAllinPlayer4
*** TURN *** [Jc 7s 8h] [5c]
*** RIVER *** [Jc 7s 8h 5c] [3s]
*** SHOW DOWN ***
CpAllinPlayer4: shows [Ad Kd] (High Card)
CpAllinPlayer6: shows [Js 4h] (One Pair)
CpAllinPlayer6 collected ₮113.52 from pot
*** SUMMARY ***
Total pot ₮119.70 | Rake ₮6.18
Board [Jc 7s 8h 5c 3s]
";
    let parsed_cp = parse_hand_auto(valid_cp_call_allin).expect("parse cp call allin");
    let ch_cp = canonicalize_and_verify(parsed_cp, 102, 1)
        .expect("valid CoinPoker call all-in must NOT be quarantined");
    let cp6 = ch_cp.players.iter().find(|p| p.player_name == "CpAllinPlayer6").unwrap();
    assert!(cp6.is_allin, "CpAllinPlayer6 `calls ... and is all-in` must set is_allin=true");

    // 3b. Companion check: CoinPoker hand with missing straddle (`Total pot ₮119.70` vs actual ₮115.70) must quarantine!
    let missing_straddle_cp = valid_cp_call_allin
        .replace("Seat 6: CpAllinPlayer6 (₮62.21 in chips)", "Seat 6: CpAllinPlayer6 (₮58.21 in chips)")
        .replace("CpAllinPlayer6: calls ₮18.70", "CpAllinPlayer6: calls ₮14.70")
        .replace("CpAllinPlayer6 collected ₮113.52 from pot", "CpAllinPlayer6 collected ₮109.52 from pot");
    let cp_bad = parse_hand_auto(&missing_straddle_cp);
    let err_cp_bad = match cp_bad {
        Err(e) => e,
        Ok(p) => canonicalize_and_verify(p, 103, 1).expect_err("Total pot vs net pot mismatch must quarantine"),
    };
    assert!(
        matches!(err_cp_bad, QuarantineReason::ChipImbalance { .. }),
        "expected ChipImbalance for missing straddle Total pot mismatch, got {err_cp_bad:?}"
    );
}

#[test]
fn ggpoker_shortdeck_missed_blind_and_flipout_regressions() {
    // 1. GG Short Deck single-number level + `posts button blind`
    let gg_shortdeck = "\
Poker Hand #TM69424770: Tournament #126813571, APL Series: ¥800 Short Deck 3-Stack [Cash Drops] ShortDeck No Limit - Level14(1,000) - 2024/02/12 19:37:55
Table '11' 6-max Seat #3 is the button
Seat 2: Hero (47,600 in chips)
Seat 3: 5406ffe6 (21,000 in chips)
Seat 4: 55d35b06 (136,015 in chips)
Seat 5: 77590dc9 (96,181 in chips)
55d35b06: posts the ante 1,000
Hero: posts the ante 1,000
77590dc9: posts the ante 1,000
5406ffe6: posts the ante 1,000
5406ffe6: posts button blind 1,000
*** HOLE CARDS ***
Dealt to Hero [Th Ac]
55d35b06: folds
77590dc9: raises 94,181 to 95,181 and is all-in
Hero: calls 46,600 and is all-in
5406ffe6: folds
Uncalled bet (48,581) returned to 77590dc9
77590dc9: shows [Jd Kc]
Hero: shows [Th Ac]
*** FLOP *** [Kd 6d 7d]
*** TURN *** [Kd 6d 7d] [Ad]
*** RIVER *** [Kd 6d 7d Ad] [7s]
*** SHOWDOWN ***
77590dc9 collected 98,200 from pot
*** SUMMARY ***
Total pot 98,200 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Board [Kd 6d 7d Ad 7s]
";
    let parsed_sd = parse_hand_auto(gg_shortdeck).expect("parse GG ShortDeck");
    assert_eq!(parsed_sd.game_type, GameType::ShortDeck);
    let ch_sd = canonicalize_and_verify(parsed_sd, 201, 1).expect("GG ShortDeck must pass accounting");
    assert_eq!(ch_sd.accounting.imbalance_units, 0);

    // 2. GG Cash / AoF `posts missed blind $5` (< bb_units -> 100% dead blind!)
    let gg_missed = "\
Poker Hand #HD1532136480: Hold'em No Limit ($5/$10) - 2023/12/11 21:15:11
Table 'NLHDiamond15' 6-max Seat #5 is the button
Seat 1: 2f099d61 ($1,000 in chips)
Seat 2: b1aee037 ($5,275.32 in chips)
Seat 3: cc90799b ($1,259.5 in chips)
Seat 4: 50f00ef7 ($200 in chips)
Seat 5: c7cc3ea6 ($1,468.25 in chips)
Seat 6: Hero ($1,122 in chips)
Hero: posts small blind $5
2f099d61: posts big blind $10
50f00ef7: posts missed blind $5
*** HOLE CARDS ***
Dealt to Hero [2h 5d]
b1aee037: raises $12 to $22
cc90799b: folds
50f00ef7: raises $42 to $64
c7cc3ea6: folds
Hero: folds
2f099d61: folds
b1aee037: folds
Uncalled bet ($42) returned to 50f00ef7
*** SHOWDOWN ***
50f00ef7 collected $60.8 from pot
*** SUMMARY ***
Total pot $64 | Rake $3.2 | Jackpot $0 | Bingo $0 | Fortune $0 | Tax $0
";
    let parsed_mb = parse_hand_auto(gg_missed).expect("parse GG missed blind");
    let ch_mb = canonicalize_and_verify(parsed_mb, 202, 1).expect("GG missed blind must pass accounting");
    assert_eq!(ch_mb.accounting.imbalance_units, 0);

    // 3. GG #ThanksGG Flipout phantom BB after all-in ante + matching uncalled return
    let gg_flipout = "\
Poker Hand #TM2723424098: Tournament #116166949, Daily $100,000 #ThanksGG Flipout Hold'em No Limit - Level1(500/1,000) - 2023/12/13 11:51:12
Table '1073' 9-max Seat #2 is the button
Seat 1: 492e874f (633,118 in chips)
Seat 2: 7c1f25b7 (198,381 in chips)
Seat 3: 58eaf7f3 (971,860 in chips)
Seat 4: 362d63e6 (1,047,545 in chips)
Seat 5: Hero (244,339 in chips)
492e874f: posts the ante 633,118
Hero: posts the ante 244,339
7c1f25b7: posts the ante 198,381
362d63e6: posts the ante 1,047,545
58eaf7f3: posts the ante 971,860
58eaf7f3: posts small blind 0
362d63e6: posts big blind 1,000
*** HOLE CARDS ***
Dealt to Hero [9h 4h]
Uncalled bet (75,685) returned to 362d63e6
Uncalled bet (1,000) returned to 362d63e6
58eaf7f3: shows [Kc Ts]
362d63e6: shows [5c Ac]
Hero: shows [9h 4h]
492e874f: shows [Qc 3h]
7c1f25b7: shows [Jh 5d]
*** FLOP *** [Tc 7d 3d]
*** TURN *** [Tc 7d 3d] [4c]
*** RIVER *** [Tc 7d 3d 4c] [3s]
*** SHOWDOWN ***
492e874f collected 991,905 from pot
492e874f collected 183,832 from pot
492e874f collected 1,166,337 from pot
58eaf7f3 collected 677,484 from pot
*** SUMMARY ***
Total pot 3,019,558 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Board [Tc 7d 3d 4c 3s]
";
    let parsed_fl = parse_hand_auto(gg_flipout).expect("parse GG Flipout");
    let ch_fl = canonicalize_and_verify(parsed_fl, 203, 1).expect("GG Flipout must pass accounting");
    assert_eq!(ch_fl.accounting.imbalance_units, 0);
}

#[test]
fn ev_cashout_losing_coinpoker_explicit_and_missing_collect_quarantine() {
    // 1) GG losing EV Cashout: Villain wins main pot ($19), Hero cashes out ($4.20) on turn all-in.
    // Previously `remaining_gap <= 100` skipped `CashOut` emission completely!
    let gg_losing_co = "\
Poker Hand #HD2723424111: Hold'em No Limit ($0.05/$0.10) - 2026/05/01 12:00:00
Table 'NLHGold1' 2-max Seat #1 is the button
Seat 1: Hero ($10 in chips)
Seat 2: Villain ($10 in chips)
Hero: posts small blind $0.05
Villain: posts big blind $0.10
*** HOLE CARDS ***
Dealt to Hero [Kh Kd]
Dealt to Villain [As Ad]
Hero: raises $0.20 to $0.25
Villain: raises $9.75 to $10 and is all-in
Hero: calls $9.75 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
Hero cashed out the hand for $1.50 | Cash Out Fee $0.05
*** SHOWDOWN ***
Villain: shows [As Ad] (a pair of Aces)
Hero: shows [Kh Kd] (a pair of Kings)
Villain collected $19 from pot
*** SUMMARY ***
Total pot $20 | Rake $1 | Jackpot $0 | Bingo $0 | Fortune $0 | Tax $0
Board [2c 7d 9h Jh 4s]
";
    let parsed_gg_lo = parse_hand_auto(gg_losing_co).expect("parse GG losing cashout");
    assert!(
        parsed_gg_lo
            .events
            .iter()
            .any(|e| e.action == ActionKind::CashOut && e.amount == 15_000),
        "losing EV cashout must emit CashOut event"
    );
    let ch_gg_lo = canonicalize_and_verify(parsed_gg_lo, 301, 1).expect("GG losing cashout verifies");
    assert_eq!(ch_gg_lo.accounting.imbalance_units, 0);
    assert_ne!(ch_gg_lo.hand_rec.flags & hand_flags::HAS_CASHOUT, 0);

    // 2) CoinPoker explicit winner cashout where payout + fee < pot (e.g. 70% equity)
    let cp_explicit = "\
CoinPoker Hand #199000111: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT
Table 'NLHE 200' 2-max Seat #1 is the button
Seat 1: Hero (₮200.00 in chips)
Seat 2: Villain (₮200.00 in chips)
Hero: posts small blind ₮1.00
Villain: posts big blind ₮2.00
*** HOLE CARDS ***
Dealt to Hero [As Kh]
Dealt to Villain [Qc Qd]
Hero: raises ₮199.00 to ₮200.00 and is all-in
Villain: calls ₮198.00 and is all-in
*** FLOP *** [Ah 7d 2c]
Hero cashed out the hand for ₮280.00 | Cash Out Fee ₮2.00
*** TURN *** [Ah 7d 2c] [9s]
*** RIVER *** [Ah 7d 2c 9s] [4h]
*** SHOW DOWN ***
Hero: shows [As Kh]
Villain: shows [Qc Qd]
*** SUMMARY ***
Total pot ₮400.00 | Rake ₮3.00 | Splash ₮0.20
Board [Ah 7d 2c 9s 4h]
";
    let parsed_cp = parse_hand_auto(cp_explicit).expect("parse CoinPoker explicit winner cashout");
    assert!(
        parsed_cp
            .events
            .iter()
            .any(|e| e.action == ActionKind::CashOut && e.amount == 2_800_000),
        "CoinPoker explicit winner cashout must emit CashOut even when payout+fee < pot"
    );
    let ch_cp = canonicalize_and_verify(parsed_cp, 302, 1).expect("CoinPoker cashout verifies");
    assert_eq!(ch_cp.accounting.imbalance_units, 0);

    // 3) GG all-in hand with missing `collected` line MUST quarantine, NOT be swallowed as `cashout_fee_units`
    let gg_missing_col = "\
Poker Hand #HD2723424222: Hold'em No Limit ($0.05/$0.10) - 2026/05/01 12:00:00
Table 'NLHGold1' 2-max Seat #1 is the button
Seat 1: Hero ($10 in chips)
Seat 2: Villain ($10 in chips)
Hero: posts small blind $0.05
Villain: posts big blind $0.10
*** HOLE CARDS ***
Dealt to Hero [Kh Kd]
Dealt to Villain [As Ad]
Hero: raises $9.95 to $10 and is all-in
Villain: calls $9.90 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
*** SHOWDOWN ***
Villain: shows [As Ad] (a pair of Aces)
Hero: shows [Kh Kd] (a pair of Kings)
*** SUMMARY ***
Total pot $20 | Rake $1 | Jackpot $0 | Bingo $0 | Fortune $0 | Tax $0
Board [2c 7d 9h Jh 4s]
";
    let parsed_missing = parse_hand_auto(gg_missing_col).expect("parses raw hand before canonicalize");
    let err = canonicalize_and_verify(parsed_missing, 303, 1)
        .expect_err("all-in without any collect/cashout must quarantine");
    assert!(matches!(err, QuarantineReason::ChipImbalance { .. }));
}

#[test]
fn quarantines_out_of_order_turn_before_flop_like_254169777228() {
    let broken_ps = "\
PokerStars Hand #254169777228: Tournament #999, $20+$2 USD Hold'em No Limit - Level I (50/100) - 2026/01/01 12:00:00 UTC
Table '999 1' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero [As Kd]
Hero: raises 150 to 250
Villain: calls 150
*** TURN *** [2c 7d 9h] [Jh]
Villain: checks
Hero: checks
*** FLOP *** [2c 7d 9h]
Villain: checks
Hero: bets 200
Villain: folds
Uncalled bet (200) returned to Hero
Hero collected 500 from pot
*** SUMMARY ***
Total pot 500 | Rake 0
";
    let err = parse_hand_auto(broken_ps)
        .expect_err("TURN appearing before FLOP must fail parser validation for quarantine");
    assert!(matches!(err, QuarantineReason::InvalidAction(_)));
}

#[test]
fn ps_et_timezone_respects_us_eastern_dst_and_888_clamps_ante_allin() {
    use crate::group_a::ps_common::parse_ymd_hms_tz;

    // 1. Winter EST (-5h): 2025/01/08 15:50:23 ET -> 20:50:23 UTC == 1736369423
    assert_eq!(
        parse_ymd_hms_tz("2025/01/08 15:50:23", Some("ET")),
        1_736_369_423
    );
    // Summer EDT (-4h): 2025/07/15 15:50:23 ET -> 19:50:23 UTC
    assert_eq!(
        parse_ymd_hms_tz("2025/07/15 15:50:23", Some("ET")),
        parse_ymd_hms_tz("2025/07/15 19:50:23", Some("UTC"))
    );
    // Spring forward 2025-03-09 at 02:00
    assert_eq!(
        parse_ymd_hms_tz("2025/03/09 01:59:59", Some("ET")),
        parse_ymd_hms_tz("2025/03/09 06:59:59", Some("UTC"))
    );
    assert_eq!(
        parse_ymd_hms_tz("2025/03/09 03:00:00", Some("ET")),
        parse_ymd_hms_tz("2025/03/09 07:00:00", Some("UTC"))
    );
    // Fall back 2025-11-02 at 02:00
    assert_eq!(
        parse_ymd_hms_tz("2025/11/02 01:59:59", Some("ET")),
        parse_ymd_hms_tz("2025/11/02 05:59:59", Some("UTC"))
    );
    assert_eq!(
        parse_ymd_hms_tz("2025/11/02 02:00:00", Some("ET")),
        parse_ymd_hms_tz("2025/11/02 07:00:00", Some("UTC"))
    );

    // 2. 888 MTT hand where a short stack goes all-in on ante (both exact == ante and < nominal ante)
    let p888_ante_allin = "\
#Game No : 777001
***** 888poker Hand History for Game 777001 *****
500/1,000 Blinds No Limit Holdem - *** 08 01 2025 15:50:23
Tournament #123456 $10 + $1 - Table #1 9 Max (Real Money)
Seat 1 is the button
Total number of players : 3
Seat 1: Shorty ( 80 )
Seat 2: BigB ( 10,000 )
Seat 3: Hero ( 10,000 )
Shorty posts ante [100]
BigB posts ante [100]
Hero posts ante [100]
BigB posts small blind [500]
Hero posts big blind [1,000]
** Dealing down cards **
Dealt to Hero [As Ks]
BigB folds
Hero collected [ 1,780 ]
** Summary **
Shorty shows [ Qh, Jd ]
Hero collected [ 1,780 ]
";
    let parsed = parse_hand_auto(p888_ante_allin).expect("parse 888 ante allin");
    let shorty_ante_ev = parsed
        .events
        .iter()
        .find(|e| e.actor_seat == 1 && e.action == pd_model::ActionKind::PostAnte)
        .expect("shorty ante event present");
    assert_eq!(
        shorty_ante_ev.amount,
        80 * pd_model::UNIT_SCALE,
        "clamped post ante event must equal stack when stack < nominal ante"
    );
    let canon = canonicalize_and_verify(parsed, 999, 1).expect("canonicalize 888 ante allin");
    assert_eq!(canon.accounting.imbalance_units, 0);
}

#[test]
fn ps_sitout_allin_on_ante_or_bb_followed_by_room_fold_canonicalizes_cleanly() {
    // Exact sanitized PokerStars hand #254295448218 from H2N5-5.0.47-recheck.md
    let ps_ante_sitout = "\
PokerStars Hand #254295448218: Tournament #3841736934, €4.50+€0.50 EUR Hold'em No Limit - Level XIV (1500/3000) - 2025/01/10 16:02:58 CET [2025/01/10 10:02:58 ET]
Table '3841736934 28' 6-max Seat #6 is the button
Seat 1: Player1 (278 in chips) is sitting out
Seat 2: Player2 (250925 in chips) is sitting out
Seat 3: Player3 (75269 in chips) 
Seat 4: Player4 (56375 in chips) 
Seat 5: Player5 (138387 in chips) is sitting out
Seat 6: Player6 (117469 in chips) 
Player1: posts the ante 278 and is all-in
Player2: posts the ante 375
Player3: posts the ante 375
Player4: posts the ante 375
Player5: posts the ante 375
Player6: posts the ante 375
Player2: posts big blind 3000
*** HOLE CARDS ***
Player3: folds 
Player4: raises 3000 to 6000
Player5: folds 
Player6: calls 6000
Player2: folds 
Player1: folds 
*** FLOP *** [Ts 3d 3s]
Player4: checks 
Player6: checks 
*** TURN *** [Ts 3d 3s] [4c]
Player4: bets 23670
Player6: folds [4d]
Uncalled bet (23670) returned to Player4
Player4 collected 17153 from pot
Player1 finished the tournament in 240th place
Player4: doesn't show hand 
*** SUMMARY ***
Total pot 17153 | Rake 0 
Board [Ts 3d 3s 4c]
Seat 1: Player1 folded before Flop (didn't bet)
Seat 2: Player2 (big blind) folded before Flop
Seat 3: Player3 folded before Flop (didn't bet)
Seat 4: Player4 collected (17153)
Seat 5: Player5 folded before Flop (didn't bet)
Seat 6: Player6 (button) folded on the Turn
";
    let parsed = parse_hand_auto(ps_ante_sitout).expect("parse #254295448218");
    let canon = canonicalize_and_verify(parsed, 1, 1).expect("sitout ante-allin hand must canonicalize");
    assert_eq!(canon.accounting.imbalance_units, 0);
    let p1_fold = canon
        .events
        .iter()
        .find(|e| e.actor_seat == 0 && e.action == pd_model::ActionKind::Fold as u8)
        .expect("Player1 (idx 0) forced fold recorded");
    assert_ne!(
        p1_fold.flags & pd_model::ev_flags::SYNTHESIZED_FOLD,
        0,
        "forced fold after allin-on-post must be tagged SYNTHESIZED_FOLD"
    );
    let p2_fold = canon
        .events
        .iter()
        .find(|e| e.actor_seat == 1 && e.action == pd_model::ActionKind::Fold as u8)
        .expect("Player2 (idx 1) voluntary fold recorded");
    assert_eq!(
        p2_fold.flags & pd_model::ev_flags::SYNTHESIZED_FOLD,
        0,
        "voluntary BB fold must NOT be tagged SYNTHESIZED_FOLD"
    );

    // BB sit-out all-in variant where player posts BB all-in and PokerStars writes `folds`
    let ps_bb_sitout = "\
PokerStars Hand #254295449999: Tournament #3841736934, €4.50+€0.50 EUR Hold'em No Limit - Level XIV (1500/3000) - 2025/01/10 16:05:00 CET [2025/01/10 10:05:00 ET]
Table '3841736934 28' 6-max Seat #1 is the button
Seat 1: ButtonP (50000 in chips)
Seat 2: SbP (50000 in chips)
Seat 3: BbSit (1200 in chips) is sitting out
SbP: posts small blind 1500
BbSit: posts big blind 1200 and is all-in
*** HOLE CARDS ***
ButtonP: folds
SbP: raises 1500 to 3000
BbSit: folds
Uncalled bet (1500) returned to SbP
SbP collected 2700 from pot
*** SUMMARY ***
Total pot 2700 | Rake 0
Seat 1: ButtonP (button) folded before Flop (didn't bet)
Seat 2: SbP (small blind) collected (2700)
Seat 3: BbSit (big blind) folded before Flop
";
    let parsed_bb = parse_hand_auto(ps_bb_sitout).expect("parse BB sitout allin hand");
    let canon_bb = canonicalize_and_verify(parsed_bb, 2, 1).expect("BB sitout allin must canonicalize");
    assert_eq!(canon_bb.accounting.imbalance_units, 0);
}

#[test]
fn p888_blast_autodetect_and_mtt_separation() {
    let datamined_blast_3max = "\
#Game No : 928102400
***** 888poker Hand History for Game 928102400 *****
10/20 Blinds No Limit Holdem - *** 02 05 2026 19:11:10
Tournament #123456789 $11.11 + $1.11 - Table #11 9 Max (Real Money)
Seat 10 is the button
Total number of players : 3
Seat 4: m33tballs ( 336 )
Seat 7: Jehbuffy ( 554 )
Seat 10: _gabriel_ara ( 10 )
_gabriel_ara posts ante [2]
Jehbuffy posts ante [2]
m33tballs posts ante [2]
m33tballs posts small blind [10]
Jehbuffy posts big blind [20]
** Dealing down cards **
_gabriel_ara folds
m33tballs calls [10]
Jehbuffy checks
** Dealing flop ** [ 2d, 5c, 9h ]
m33tballs checks
Jehbuffy checks
** Dealing turn ** [ Kd ]
m33tballs checks
Jehbuffy checks
** Dealing river ** [ As ]
m33tballs checks
Jehbuffy checks
** Summary **
Jehbuffy collected [ 46 ]
";
    let blast_parsed = parse_hand_auto(datamined_blast_3max).expect("parse 888 datamined BLAST");
    assert_eq!(blast_parsed.format, pd_model::GameFormat::BlastSpin);

    // Same placeholder header with genuine MTT stack totals must stay GameFormat::Mtt unless source path says BLAST.
    let mut mtt_3max_late = datamined_blast_3max
        .replace("Seat 4: m33tballs ( 336 )", "Seat 4: m33tballs ( 12000 )")
        .replace("Seat 7: Jehbuffy ( 554 )", "Seat 7: Jehbuffy ( 15000 )")
        .replace("Seat 10: _gabriel_ara ( 10 )", "Seat 10: _gabriel_ara ( 8000 )");
    let mtt_parsed = parse_hand_auto(&mtt_3max_late).expect("parse 888 deep MTT");
    assert_eq!(mtt_parsed.format, pd_model::GameFormat::Mtt);

    let mut with_hint = mtt_parsed.clone();
    crate::apply_source_format_hint(
        "/hands/888/BLAST/20260501_Tour_NoLimit_Holdem_COM_Blast.csv.txt",
        &mut with_hint,
    );
    assert_eq!(with_hint.format, pd_model::GameFormat::BlastSpin);

    let mut with_win_hint = mtt_parsed.clone();
    crate::apply_source_format_hint(
        r"hands\888\blast\20260501_tour.txt",
        &mut with_win_hint,
    );
    assert_eq!(with_win_hint.format, pd_model::GameFormat::BlastSpin);

    let mut mtt_path = mtt_parsed;
    crate::apply_source_format_hint(
        "/hands/888/MTT/20260501_Tour_NoLimit_Holdem_COM_MTT.csv.txt",
        &mut mtt_path,
    );
    assert_eq!(mtt_path.format, pd_model::GameFormat::Mtt);
    mtt_3max_late.clear();
}

#[test]
fn p888_full_stack_posted_bb_overrides_lagged_header_blinds() {
    // Real 888poker MTT hands (#1516580609 & #1355253194): header says `30/60 Blinds` while
    // full-stack players post SB 20 / BB 40.
    let h1 = "\
#Game No : 1516580609
***** 888poker Hand History for Game 1516580609 *****
30/60 Blinds No Limit Holdem - *** 25 01 2025 17:40:55
Tournament #266480199 $2.50 + $0.50 - Table #17 8 Max (Real Money)
Seat 5 is the button
Total number of players : 7
Seat 1: Player1 ( 4520 )
Seat 3: Player2 ( 4995 )
Seat 5: Player3 ( 4975 )
Seat 6: Hero ( 10105 )
Seat 7: Player5 ( 12455 )
Seat 8: Player6 ( 4855 )
Seat 10: Player7 ( 5378 )
Player3 posts ante [5]
Player2 posts ante [5]
Hero posts ante [5]
Player5 posts ante [5]
Player6 posts ante [5]
Player7 posts ante [5]
Player1 posts ante [5]
Hero posts small blind [20]
Player5 posts big blind [40]
** Dealing down cards **
Player6 folds
Player7 folds
Player1 folds
Player2 folds
Player3 folds
Hero raises [120]
Player5 calls [100]
** Dealing flop ** [ 7s, 9c, 8s ]
Hero checks
Player5 checks
** Dealing turn ** [ 3h ]
Hero checks
Player5 checks
** Dealing river ** [ 7d ]
Hero checks
Player5 checks
** Summary **
Hero shows [ Ac, 2h ]
Hero collected [ 315 ]
";
    let p1 = parse_hand_auto(h1).expect("parse 888 hand #1516580609");
    assert_eq!(p1.sb_units, 20 * UNIT_SCALE);
    assert_eq!(p1.bb_units, 40 * UNIT_SCALE);
    let ch1 = canonicalize_and_verify(p1, 100, 1).expect("canonicalize #1516580609");
    assert_eq!(ch1.accounting.imbalance_units, 0);
    let hero1 = ch1.players.iter().find(|p| p.player_name == "Hero").unwrap();
    // Hero put 5 + 140 = 145, collected 315 => net +170 chips = +4.25 bb at BB=40
    assert_eq!(hero1.rec.net_units, 170 * UNIT_SCALE);
    let hero1_bb = hero1.rec.net_units as f64 / ch1.hand_rec.bb_units as f64;
    assert!((hero1_bb - 4.25).abs() < 1e-9, "got {hero1_bb}");

    let h2 = "\
#Game No : 1355253194
***** 888poker Hand History for Game 1355253194 *****
30/60 Blinds No Limit Holdem - *** 18 01 2025 17:41:02
Tournament #266091580 $2.50 + $0.50 - Table #23 8 Max (Real Money)
Seat 5 is the button
Total number of players : 7
Seat 1: Hero ( 5060 )
Seat 2: Player2 ( 8701 )
Seat 5: Player3 ( 5000 )
Seat 6: Player4 ( 4374 )
Seat 7: Player5 ( 4749 )
Seat 8: Player6 ( 6101 )
Seat 10: Player7 ( 4859 )
Player3 posts ante [5]
Player4 posts ante [5]
Player5 posts ante [5]
Player6 posts ante [5]
Player7 posts ante [5]
Hero posts ante [5]
Player2 posts ante [5]
Player4 posts small blind [20]
Player5 posts big blind [40]
** Dealing down cards **
Player6 folds
Player7 folds
Hero folds
Player2 folds
Player3 raises [100]
Player4 calls [80]
Player5 calls [60]
** Dealing flop ** [ Th, Ts, 6d ]
Player4 checks
Player5 checks
Player3 bets [110]
Player4 folds
Player5 calls [110]
** Dealing turn ** [ 4d ]
Player5 checks
Player3 checks
** Dealing river ** [ Qc ]
Player5 checks
Player3 checks
** Summary **
Player5 shows [ 7s, 4s ]
Player5 collected [ 555 ]
";
    let p2 = parse_hand_auto(h2).expect("parse 888 hand #1355253194");
    assert_eq!(p2.sb_units, 20 * UNIT_SCALE);
    assert_eq!(p2.bb_units, 40 * UNIT_SCALE);
    let ch2 = canonicalize_and_verify(p2, 101, 1).expect("canonicalize #1355253194");
    assert_eq!(ch2.accounting.imbalance_units, 0);
    let hero2 = ch2.players.iter().find(|p| p.player_name == "Hero").unwrap();
    let hero2_bb = hero2.rec.net_units as f64 / ch2.hand_rec.bb_units as f64;
    assert!((hero2_bb - (-0.125)).abs() < 1e-9, "got {hero2_bb}");
}

#[test]
fn v5060_a1_bulochka_stat_diffs_ghost_sitouts_and_p888_trailing_currency() {
    use pd_model::{pf_flags, Currency, GameFormat, Position, Room};

    // Hand #1001: inactive P4 (¥0) + inactive Hero (no post/action, only SUMMARY folded) dropped!
    let h1001 = "\
PokerStars Hand #1001: Hold'em No Limit (¥1/¥2 CNY) - 2023/08/31 21:10:49 UTC
Table 'T1' 6-max Seat #2 is the button
Seat 1: P1 (¥303 in chips)
Seat 2: P2 (¥209.96 in chips)
Seat 3: P3 (¥304.22 in chips)
Seat 4: P4 (¥0 in chips)
Seat 5: P5 (¥271.62 in chips)
Seat 6: Hero (¥300 in chips)
P3: posts small blind ¥1
P5: posts big blind ¥2
*** HOLE CARDS ***
P1: folds
P2: raises ¥2 to ¥4
P3: folds
P5: folds
Uncalled bet (¥2) returned to P2
P2 collected ¥5 from pot
*** SUMMARY ***
Total pot ¥5 | Rake ¥0
Seat 1: P1 folded before Flop (didn't bet)
Seat 2: P2 (button) collected (¥5)
Seat 3: P3 (small blind) folded before Flop
Seat 4: P4 folded before Flop (didn't bet)
Seat 5: P5 (big blind) folded before Flop
Seat 6: Hero folded before Flop (didn't bet)
";
    let ch1 = canonicalize_and_verify(parse_hand_auto(h1001).unwrap(), 1001, 1).unwrap();
    assert_eq!(ch1.players.len(), 4);
    assert!(ch1.players.iter().all(|p| p.player_name != "Hero" && p.player_name != "P4"));

    // Hand #1002: dead BTN Seat 4 (P3) and Seat 3 (P2) dropped -> 3-max where Hero is BTN!
    let h1002 = "\
PokerStars Hand #1002: Hold'em No Limit (¥1/¥2 CNY) - 2021/12/26 10:18:54 UTC
Table 'T1' 6-max Seat #4 is the button
Seat 1: P1 (¥300 in chips)
Seat 2: Hero (¥397.06 in chips)
Seat 3: P2 (¥232.90 in chips)
Seat 4: P3 (¥200 in chips)
Seat 6: P4 (¥207.40 in chips)
P4: posts small blind ¥1
P1: posts big blind ¥2
*** HOLE CARDS ***
Hero: raises ¥3 to ¥5
P4: folds
P1: raises ¥15 to ¥20
Hero: calls ¥15
*** FLOP *** [Jc 9d Td]
P1: bets ¥27.33
Hero: calls ¥27.33
*** TURN *** [Jc 9d Td] [6s]
P1: checks
Hero: bets ¥63.77
P1: folds
Uncalled bet (¥63.77) returned to Hero
Hero collected ¥92.66 from pot
*** SUMMARY ***
Total pot ¥95.66 | Rake ¥3.00
Board [Jc 9d Td 6s]
Seat 1: P1 (big blind) folded on the Turn
Seat 2: Hero collected (¥92.66)
Seat 3: P2 folded before Flop (didn't bet)
Seat 4: P3 (button) folded before Flop (didn't bet)
Seat 6: P4 (small blind) folded before Flop
";
    let ch2 = canonicalize_and_verify(parse_hand_auto(h1002).unwrap(), 1002, 1).unwrap();
    assert_eq!(ch2.players.len(), 3);
    let hero2 = ch2.players.iter().find(|p| p.player_name == "Hero").unwrap();
    assert_eq!(Position::from_u8(hero2.rec.position), Position::Btn);
    assert_ne!(hero2.rec.preflop_flags & pf_flags::RFI, 0);

    // Hand #1003: Seat 4 (P3) dropped -> 5-max where Hero is CO!
    let h1003 = "\
PokerStars Hand #1003: Hold'em No Limit (¥1/¥2 CNY) - 2023/08/22 01:31:12 UTC
Table 'T1' 6-max Seat #5 is the button
Seat 1: P1 (¥300 in chips)
Seat 2: P2 (¥304.83 in chips)
Seat 3: Hero (¥309 in chips)
Seat 4: P3 (¥196.72 in chips)
Seat 5: P4 (¥217.38 in chips)
Seat 6: P5 (¥301 in chips)
P5: posts small blind ¥1
P1: posts big blind ¥2
*** HOLE CARDS ***
P2: folds
Hero: raises ¥3 to ¥5
P4: folds
P5: folds
P1: folds
Uncalled bet (¥3) returned to Hero
Hero collected ¥5 from pot
*** SUMMARY ***
Total pot ¥5 | Rake ¥0
Seat 1: P1 (big blind) folded before Flop
Seat 2: P2 folded before Flop (didn't bet)
Seat 3: Hero collected (¥5)
Seat 4: P3 folded before Flop (didn't bet)
Seat 5: P4 (button) folded before Flop (didn't bet)
Seat 6: P5 (small blind) folded before Flop
";
    let ch3 = canonicalize_and_verify(parse_hand_auto(h1003).unwrap(), 1003, 1).unwrap();
    assert_eq!(ch3.players.len(), 5);
    let hero3 = ch3.players.iter().find(|p| p.player_name == "Hero").unwrap();
    assert_eq!(Position::from_u8(hero3.rec.position), Position::Co);
    assert_ne!(hero3.rec.preflop_flags & pf_flags::RFI, 0);

    // Hand #1004: Seat 3 (P2) dropped; Hero shoves River, P4 folds -> WENT_TO_SD == 0, WON_AT_SD == 0!
    let h1004 = "\
PokerStars Hand #1004: Hold'em No Limit (¥1/¥2 CNY) - 2023/08/24 07:45:47 UTC
Table 'T1' 6-max Seat #5 is the button
Seat 1: P1 (¥303 in chips)
Seat 2: Hero (¥333.48 in chips)
Seat 3: P2 (¥200 in chips)
Seat 4: P3 (¥284.45 in chips)
Seat 5: P4 (¥286.57 in chips)
Seat 6: P5 (¥270.08 in chips)
P5: posts small blind ¥1
P1: posts big blind ¥2
*** HOLE CARDS ***
Hero: raises ¥3 to ¥5
P3: folds
P4: raises ¥10 to ¥15
P5: folds
P1: folds
Hero: calls ¥10
*** FLOP *** [8d Jc Ad]
Hero: checks
P4: bets ¥13
Hero: raises ¥29 to ¥42
P4: calls ¥29
*** TURN *** [8d Jc Ad] [Jd]
Hero: bets ¥58.50
P4: calls ¥58.50
*** RIVER *** [8d Jc Ad Jd] [3h]
Hero: bets ¥217.98 and is all-in
P4: folds
Uncalled bet (¥217.98) returned to Hero
Hero collected ¥227.50 from pot
*** SUMMARY ***
Total pot ¥234 | Rake ¥6.50
Board [8d Jc Ad Jd 3h]
Seat 1: P1 (big blind) folded before Flop
Seat 2: Hero collected (¥227.50)
Seat 3: P2 folded before Flop (didn't bet)
Seat 4: P3 folded before Flop (didn't bet)
Seat 5: P4 (button) folded on the River
Seat 6: P5 (small blind) folded before Flop
";
    let ch4 = canonicalize_and_verify(parse_hand_auto(h1004).unwrap(), 1004, 1).unwrap();
    assert_eq!(ch4.players.len(), 5);
    let hero4 = ch4.players.iter().find(|p| p.player_name == "Hero").unwrap();
    assert_eq!(hero4.rec.preflop_flags & pf_flags::WENT_TO_SD, 0);
    assert_eq!(hero4.rec.preflop_flags & pf_flags::WON_AT_SD, 0);

    // 888poker trailing currency (`0.50€/1€ Blinds`) -> Cash + Eur
    let p888_eur = "\
#Game No : 99887766
***** 888poker Hand History for Game 99887766 *****
0.50€/1€ Blinds No Limit Holdem - *** 05 12 2026 12:00:00
Table Madrid 6 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Hero ( 100€ )
Seat 2: Villain ( 100€ )
Hero posts small blind [0.50€]
Villain posts big blind [1€]
** Dealing down cards **
Dealt to Hero [ Ac Ad ]
Hero folds
** Summary **
Villain collected [ 1.50€ ]
";
    let raw_888 = parse_hand_auto(p888_eur).expect("parse 888 trailing EUR");
    assert_eq!(raw_888.room, Room::Poker888);
    assert_eq!(raw_888.format, GameFormat::Cash);
    assert_eq!(raw_888.currency, Currency::Eur);
}

#[test]
fn p0_03_gg_cash_sub_percent_deficit_and_tampered_total_pot_quarantined() {
    let valid_gg = "\
Poker Hand #HD123456789: Hold'em No Limit ($50/$100) - 2026/05/01 12:00:00
Table 'HighStakes' 6-max Seat #1 is the button
Seat 1: Hero ($5000 in chips)
Seat 2: Villain ($5000 in chips)
Hero: posts small blind $50
Villain: posts big blind $100
*** HOLE CARDS ***
Dealt to Hero [As Ah]
Hero: raises $200 to $250
Villain: calls $150
*** FLOP *** [2c 7d 9h]
Villain: checks
Hero: bets $200
Villain: folds
Uncalled bet ($200) returned to Hero
Hero collected $500 from pot
*** SUMMARY ***
Total pot $500 | Rake $0
Board [2c 7d 9h]
Seat 1: Hero (button) (small blind) collected ($500)
";
    let ok = canonicalize_and_verify(parse_hand_auto(valid_gg).unwrap(), 1, 1);
    assert!(ok.is_ok(), "exact $500 pot must pass: {ok:?}");

    // $0.99 deficit at $50/$100 (< 1% BB = $1.00, > $0.01) MUST quarantine!
    let deficit_99c = valid_gg.replace("Hero collected $500 from pot", "Hero collected $499.01 from pot");
    let err_99c = parse_hand_auto(&deficit_99c).and_then(|r| canonicalize_and_verify(r, 2, 1));
    assert!(
        matches!(err_99c, Err(pd_model::QuarantineReason::ChipImbalance { .. })),
        "$0.99 deficit on $50/$100 cash must quarantine: {err_99c:?}"
    );

    // Tampered Total pot ($500 -> $1499) with balanced payouts MUST also quarantine!
    let tampered_tp = valid_gg.replace("Total pot $500 | Rake $0", "Total pot $1499 | Rake $0");
    let err_tp = parse_hand_auto(&tampered_tp).and_then(|r| canonicalize_and_verify(r, 3, 1));
    assert!(
        matches!(err_tp, Err(pd_model::QuarantineReason::ChipImbalance { .. })),
        "tampered GG Total pot must quarantine: {err_tp:?}"
    );
}

#[test]
fn v5100_pot_parsing_per_pot_caps_and_non_split_strictness() {
    use crate::group_a::ps_common::parse_summary_pot_line_strict;

    // 1. Space-separated Side pot index (`Side pot 1 $3`) vs bare (`Side pot 3 | Rake 0`)
    let s1 = parse_summary_pot_line_strict("Total pot $10 | Main pot $4 | Side pot 1 $3 | Side pot 2 $3 | Rake $0");
    assert_eq!(s1.total_pot, Some(Ok(10 * UNIT_SCALE)));
    assert_eq!(s1.main_pot, Some(4 * UNIT_SCALE));
    assert_eq!(s1.side_pots, vec![3 * UNIT_SCALE, 3 * UNIT_SCALE]);

    let s2 = parse_summary_pot_line_strict("Total pot $10 Main pot $7 Side pot $3 | Rake $0");
    assert_eq!(s2.side_pots, vec![3 * UNIT_SCALE]);

    // 2. Unparseable Total pot token must quarantine (`ParseError`), lowercase `total pot` must parse
    let base_side = "\
PokerStars Hand #99001122: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC
Table 'SidePotCap' 6-max Seat #1 is the button
Seat 1: Alpha ($20.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Seat 3: Charlie ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Charlie: raises $99.00 to $100.00 and is all-in
Alpha: calls $19.50 and is all-in
Bravo: calls $99.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [Jc]
*** RIVER *** [4s]
Bravo collected $160.00 from side pot
Alpha collected $60.00 from main pot
*** SUMMARY ***
Total pot $220.00 Main pot $60.00. Side pot $160.00. | Rake $0
";
    let ok_base = parse_hand_auto(base_side).and_then(|r| canonicalize_and_verify(r, 1, 1));
    assert!(ok_base.is_ok(), "balanced side pot hand must pass: {ok_base:?}");

    let lower_tp = base_side.replace("Total pot $220.00", "total pot $220.00");
    assert!(
        parse_hand_auto(&lower_tp)
            .and_then(|r| canonicalize_and_verify(r, 2, 1))
            .is_ok(),
        "lowercase total pot must parse"
    );

    let bad_tp = base_side.replace("Total pot $220.00", "Total pot ???");
    let bad_res = parse_hand_auto(&bad_tp);
    assert!(
        matches!(bad_res, Err(QuarantineReason::ParseError(_))),
        "unparseable Total pot must quarantine: {bad_res:?}"
    );

    // 3. Declared Main + Side mismatch (`60 + 150 != 220`) must quarantine
    let mismatch_parts = base_side.replace("Side pot $160.00.", "Side pot $150.00.");
    assert!(
        parse_hand_auto(&mismatch_parts)
            .and_then(|r| canonicalize_and_verify(r, 3, 1))
            .is_err()
    );

    // 4. Over-payout on Main pot masked by under-payout on Side pot must quarantine
    let over_main = base_side
        .replace("Alpha collected $60.00 from main pot", "Alpha collected $65.00 from main pot")
        .replace("Bravo collected $160.00 from side pot", "Bravo collected $155.00 from side pot");
    assert!(
        matches!(
            parse_hand_auto(&over_main).and_then(|r| canonicalize_and_verify(r, 4, 1)),
            Err(QuarantineReason::ChipImbalance { .. })
        ),
        "over-payout on main pot must quarantine"
    );

    // 5. Over-payout on Side pot 1 masked by under-payout on Side pot 2 must quarantine
    let two_sides = "\
PokerStars Hand #99001133: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'TwoSides' 6-max Seat #1 is the button
Seat 1: Alpha ($10.00 in chips)
Seat 2: Bravo ($25.00 in chips)
Seat 3: Charlie ($50.00 in chips)
Seat 4: Delta ($50.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Charlie: calls $1.00
Delta: raises $49.00 to $50.00 and is all-in
Alpha: calls $9.50 and is all-in
Bravo: calls $24.00 and is all-in
Charlie: calls $49.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [Jc]
*** RIVER *** [4s]
Delta collected $50.00 from side pot-2
Bravo collected $45.00 from side pot-1
Alpha collected $40.00 from main pot
*** SUMMARY ***
Total pot $135.00 Main pot $40.00. Side pot-1 $45.00. Side pot-2 $50.00. | Rake $0
";
    assert!(
        parse_hand_auto(two_sides)
            .and_then(|r| canonicalize_and_verify(r, 5, 1))
            .is_ok(),
        "exact 2-side-pot hand must pass"
    );
    let masked_side1 = two_sides
        .replace("Bravo collected $45.00 from side pot-1", "Bravo collected $50.00 from side pot-1")
        .replace("Delta collected $50.00 from side pot-2", "Delta collected $45.00 from side pot-2");
    assert!(
        matches!(
            parse_hand_auto(&masked_side1).and_then(|r| canonicalize_and_verify(r, 6, 1)),
            Err(QuarantineReason::ChipImbalance { .. })
        ),
        "over-payout on side pot-1 masked by side pot-2 must quarantine"
    );

    // 6. Non-split multi-winner on SEPARATE pots gets 0 cent tolerance (`$0.01` imbalance quarantines!)
    let non_split_1c = base_side.replace(
        "Bravo collected $160.00 from side pot",
        "Bravo collected $159.99 from side pot",
    );
    assert!(
        matches!(
            parse_hand_auto(&non_split_1c).and_then(|r| canonicalize_and_verify(r, 7, 1)),
            Err(QuarantineReason::ChipImbalance { .. })
        ),
        "1-cent imbalance on non-split separate-pot winners must quarantine"
    );
}

#[test]
fn v5100_wave4_exact_pot_layers_untagged_and_indices_strictness() {
    use pd_model::pot_layers::parse_summary_pot_line_strict;

    // 1. Strict SummaryPotLine parser: out-of-order Side pots ok, after-Rake parsed, dup/gap/bad rejected
    let rev = parse_summary_pot_line_strict(
        "Total pot $135 | Main pot $40 | Rake $0 | Side pot 2 $50 | Side pot 1 $45",
    );
    assert_eq!(rev.main_pot, Some(40 * UNIT_SCALE));
    assert_eq!(rev.side_pots, vec![45 * UNIT_SCALE, 50 * UNIT_SCALE]);
    assert!(rev.side_pots_error.is_none());

    let dup = parse_summary_pot_line_strict(
        "Total pot $10 | Main pot $4 | Side pot 1 $3 | Side pot 1 $3 | Rake $0",
    );
    assert!(dup.side_pots_error.is_some());

    let gap = parse_summary_pot_line_strict(
        "Total pot $10 | Main pot $4 | Side pot 3 $6 | Rake $0",
    );
    assert!(gap.side_pots_error.is_some());

    let bad_side = parse_summary_pot_line_strict(
        "Total pot $10 | Main pot $4 | Side pot 1 $bad | Rake $0",
    );
    assert!(bad_side.side_pots_error.is_some());

    let bad_main = parse_summary_pot_line_strict("Total pot $10 | Main pot ??? | Rake $0");
    assert!(bad_main.main_pot_error.is_some());

    // 2. Unequal individual antes 1/110/110 (Short only entitled to 3): winning 21 or 221 must quarantine
    let short_ante_template = |collect_lines: &str, summary: &str| {
        format!(
            "\
PokerStars Hand #99002211: Tournament #777001, $10 Hold'em No Limit - Level IV (50/100 - Ante 10) - 2026/12/01 12:00:00 UTC
Table 'Ante110' 3-max Seat #1 is the button
Seat 1: Short (1 in chips)
Seat 2: DeepA (110 in chips)
Seat 3: DeepB (110 in chips)
Short: posts the ante 1 and is all-in
DeepA: posts the ante 10
DeepB: posts the ante 10
DeepA: posts small blind 50
DeepB: posts big blind 100
*** HOLE CARDS ***
Dealt to Short [As Ah]
Dealt to DeepA [Qc Qd]
Dealt to DeepB [Js Jd]
DeepA: calls 50
*** FLOP *** [2c 7d 9h]
*** TURN *** [5s]
*** RIVER *** [4c]
{collect_lines}
*** SUMMARY ***
{summary}
"
        )
    };
    let h_valid_3 = short_ante_template(
        "Short collected 3 from main pot\nDeepA collected 218 from side pot",
        "Total pot 221 | Main pot 3 | Side pot 218 | Rake 0",
    );
    assert!(parse_hand_auto(&h_valid_3).and_then(|r| canonicalize_and_verify(r, 10, 1)).is_ok());

    for bad_col in [
        "Short collected 21 from main pot\nDeepA collected 200 from side pot",
        "Short collected 221 from pot",
        "Short collected 3 from main pot\nShort collected 218 from side pot",
    ] {
        let h_bad = short_ante_template(bad_col, "Total pot 221 | Main pot 3 | Side pot 218 | Rake 0");
        assert!(
            parse_hand_auto(&h_bad).and_then(|r| canonicalize_and_verify(r, 11, 1)).is_err(),
            "impossible payout `{bad_col}` must be quarantined"
        );
    }

    // 3. 100/200/200 untagged collects: impossible [499, 1], wrong swap, [299.99, 200.01], and +-1c non-split reject, while genuine split [150, 349.99] passes
    let mk_3way_100 = |c_short: &str, c_deep_a: &str, summary: &str| {
        format!(
            "\
PokerStars Hand #99002222: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:10:00 UTC
Table 'Layers500' 6-max Seat #1 is the button
Seat 1: Short ($100.00 in chips)
Seat 2: DeepA ($200.00 in chips)
Seat 3: DeepB ($200.00 in chips)
Short: posts small blind $0.50
DeepA: posts big blind $1.00
*** HOLE CARDS ***
DeepB: raises $199.00 to $200.00 and is all-in
Short: calls $99.50 and is all-in
DeepA: calls $199.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [Jc]
*** RIVER *** [4s]
{c_short}
{c_deep_a}
*** SUMMARY ***
{summary}
"
        )
    };
    let untagged_499 = mk_3way_100(
        "Short collected $499.00 from pot",
        "DeepA collected $1.00 from pot",
        "Total pot $500.00 Main pot $300.00. Side pot $200.00. | Rake $0",
    );
    assert!(parse_hand_auto(&untagged_499).and_then(|r| canonicalize_and_verify(r, 12, 1)).is_err());

    let untagged_299_200 = mk_3way_100(
        "Short collected $299.99 from pot",
        "DeepA collected $200.01 from pot",
        "Total pot $500.00 Main pot $300.00. Side pot $200.00. | Rake $0",
    );
    assert!(parse_hand_auto(&untagged_299_200).and_then(|r| canonicalize_and_verify(r, 13, 1)).is_err());

    let genuine_split = mk_3way_100(
        "Short collected $150.00 from pot",
        "DeepA collected $350.00 from pot",
        "Total pot $500.00 Main pot $300.00. Side pot $200.00. | Rake $0",
    );
    assert!(parse_hand_auto(&genuine_split).and_then(|r| canonicalize_and_verify(r, 14, 1)).is_ok());

    let false_short_cent = mk_3way_100(
        "Short collected $150.00 from pot",
        "DeepA collected $349.99 from pot",
        "Total pot $499.99 Main pot $300.00. Side pot $199.99. | Rake $0",
    );
    assert!(parse_hand_auto(&false_short_cent).and_then(|r| canonicalize_and_verify(r, 140, 1)).is_err());

    let main_bad_tok = mk_3way_100(
        "Short collected $300.00 from main pot",
        "DeepA collected $200.00 from side pot",
        "Total pot $500.00 Main pot ??? Side pot $200.00 | Rake $0",
    );
    assert!(matches!(parse_hand_auto(&main_bad_tok), Err(QuarantineReason::ParseError(_))));

    // 4. GGPoker real HU single-layer internal multi-collect (`main pot` + `side pot` without declared side pots) passes;
    // PokerStars same single-layer side collect or GG with bogus side pot-2 fails
    let gg_multi_single_layer = "\
Poker Hand #TM6731547299: Tournament #249218499, $10+$1 Hold'em No Limit - Level22(5,000/10,000) - 2026/12/04 12:30:00
Table '42' 6-max Seat #1 is the button
Seat 1: Hero (245,921 in chips)
Seat 2: Op1 (245,921 in chips)
Op1: posts small blind 5,000
Hero: posts big blind 10,000
*** HOLE CARDS ***
Dealt to Hero [As Ks]
Op1: raises 235,921 to 245,921 and is all-in
Hero: calls 235,921 and is all-in
*** FLOP *** [2s 7s 9h]
*** TURN *** [5s]
*** RIVER *** [Qs]
*** SHOWDOWN ***
Op1: shows [Qh Qd]
Hero: shows [As Ks]
Hero collected 426,534 from main pot
Hero collected 65,308 from side pot
*** SUMMARY ***
Total pot 491,842 | Rake 0
";
    assert!(parse_hand_auto(gg_multi_single_layer).and_then(|r| canonicalize_and_verify(r, 15, 1)).is_ok());
    let gg_bogus_side2 = gg_multi_single_layer.replace("from side pot", "from side pot-2");
    assert!(parse_hand_auto(&gg_bogus_side2).is_err());
}

#[test]
fn v5100_wave5_b3_joint_payout_and_nlh_tie_checks() {
    use pd_model::canonicalize_and_verify;

    let mk_hand = |is_gg: bool, hole_a: &str, c_short: &str, c_deep_a: &str| {
        if is_gg {
            format!(
                "\
Poker Hand #HD99002222: Hold'em No Limit ($0.50/$1.00) - 2026/12/01 12:10:00
Table 'GG500' 6-max Seat #3 is the button
Seat 1: Short ($100.00 in chips)
Seat 2: DeepA ($200.00 in chips)
Seat 3: DeepB ($200.00 in chips)
Short: posts small blind $0.50
DeepA: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Short [As Ah]
Dealt to DeepA [{hole_a}]
Dealt to DeepB [Qc Qd]
DeepB: raises $199.00 to $200.00 and is all-in
Short: calls $99.50 and is all-in
DeepA: calls $199.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [Jc]
*** RIVER *** [4s]
*** SHOWDOWN ***
Short: shows [As Ah]
DeepA: shows [{hole_a}]
DeepB: shows [Qc Qd]
{c_short}
{c_deep_a}
*** SUMMARY ***
Total pot $500.00 | Main pot $300.00 | Side pot $200.00 | Rake $0.00
"
            )
        } else {
            format!(
                "\
PokerStars Hand #99002222: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:10:00 UTC
Table 'Layers500' 6-max Seat #3 is the button
Seat 1: Short ($100.00 in chips)
Seat 2: DeepA ($200.00 in chips)
Seat 3: DeepB ($200.00 in chips)
Short: posts small blind $0.50
DeepA: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Short [As Ah]
Dealt to DeepA [{hole_a}]
Dealt to DeepB [Qc Qd]
DeepB: raises $199.00 to $200.00 and is all-in
Short: calls $99.50 and is all-in
DeepA: calls $199.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [Jc]
*** RIVER *** [4s]
*** SHOW DOWN ***
Short: shows [As Ah]
DeepA: shows [{hole_a}]
DeepB: shows [Qc Qd]
{c_short}
{c_deep_a}
*** SUMMARY ***
Total pot $500.00 Main pot $300.00. Side pot $200.00. | Rake $0
"
            )
        }
    };

    // All 7 Astra R5 failing scenarios across both PokerStars and GGPoker (14 rejects)
    let bad_cases = [
        ("part_contradiction", "Kc Kd", "Short collected $300 from pot", "DeepA collected $200 from main pot"),
        ("part_contradiction2", "Kc Kd", "Short collected $299 from pot", "DeepA collected $201 from main pot"),
        ("cash_mp_shift", "Kc Kd", "Short collected $299.99 from main pot", "DeepA collected $200.01 from pot"),
        ("unmarked_2c", "Kc Kd", "Short collected $299.98 from pot", "DeepA collected $200.02 from pot"),
        ("unmarked_1dollar", "Kc Kd", "Short collected $299 from pot", "DeepA collected $201 from pot"),
        ("unmarked_1dollar_total_off", "Kc Kd", "Short collected $299 from pot", "DeepA collected $200.99 from pot"),
        ("split_false", "Kc Kd", "Short collected $150 from pot", "DeepA collected $349.99 from pot"),
    ];
    for (tag, hole_a, c1, c2) in bad_cases {
        for is_gg in [false, true] {
            let txt = mk_hand(is_gg, hole_a, c1, c2);
            let res = parse_hand_auto(&txt).and_then(|r| canonicalize_and_verify(r, 100, 1));
            assert!(res.is_err(), "{tag} (gg={is_gg}) must be quarantined, got {res:?}");
        }
    }

    // Zero-rake even-divisible +-1c shortfall must be quarantined (`cash_split` false 1c drop)
    let bad_zero_rake_cent = mk_hand(false, "Ac Ad", "Short collected $150.00 from pot", "DeepA collected $349.99 from pot");
    assert!(parse_hand_auto(&bad_zero_rake_cent).and_then(|r| canonicalize_and_verify(r, 102, 1)).is_err());
    let bad_zero_rake_cent_gg = mk_hand(true, "Ac Ad", "Short collected $150.00 from pot", "DeepA collected $349.99 from pot");
    assert!(parse_hand_auto(&bad_zero_rake_cent_gg).and_then(|r| canonicalize_and_verify(r, 103, 1)).is_err());

    // All positive controls across both PokerStars and GGPoker
    let good_cases = [
        ("partreal", "Ac Ad", "Short collected $150 from main pot", "DeepA collected $350 from pot"),
        ("cash_split_exact", "Ac Ad", "Short collected $150.00 from pot", "DeepA collected $350.00 from pot"),
        ("mixed_separate", "Kc Kd", "Short collected $300 from main pot", "DeepA collected $200 from pot"),
        ("mixed_separate2", "Kc Kd", "Short collected $300 from pot", "DeepA collected $200 from side pot"),
    ];
    for (tag, hole_a, c1, c2) in good_cases {
        for is_gg in [false, true] {
            let txt = mk_hand(is_gg, hole_a, c1, c2);
            let res = parse_hand_auto(&txt).and_then(|r| canonicalize_and_verify(r, 101, 1));
            assert!(res.is_ok(), "{tag} (gg={is_gg}) must be accepted, got {res:?}");
        }
    }

    // 7-card NLH evaluator sanity checks: wheel vs 6-high, straight flush, tie across suits
    let c = |s: &str| pd_model::Card::parse(s).unwrap();
    let board = [c("2c"), c("3d"), c("4h"), c("9s"), c("Kd")];
    let wheel = pd_model::pot_layers::eval_nlh_7([c("As"), c("5c")], board).unwrap();
    let six_hi = pd_model::pot_layers::eval_nlh_7([c("5d"), c("6c")], board).unwrap();
    assert!(six_hi > wheel, "6-high straight must beat A-2-3-4-5 wheel");
    let tie_a = pd_model::pot_layers::eval_nlh_7([c("Ah"), c("Qs")], [c("Ac"), c("7d"), c("9c"), c("Js"), c("2h")]).unwrap();
    let tie_b = pd_model::pot_layers::eval_nlh_7([c("Ad"), c("Qh")], [c("Ac"), c("7d"), c("9c"), c("Js"), c("2h")]).unwrap();
    assert_eq!(tie_a, tie_b);
}

#[test]
fn v5100_wave5b_b3_two_deep_preorder_and_stronger_short() {
    use pd_model::canonicalize_and_verify;

    let mk_3way_cards = |is_gg: bool,
                         cards: (&str, &str, &str),
                         collects: &str,
                         include_dealt: bool,
                         summary_line: Option<&str>| {
        let (c_short, c_a, c_b) = cards;
        let dealt = if include_dealt {
            format!("Dealt to Short [{c_short}]\nDealt to DeepA [{c_a}]\nDealt to DeepB [{c_b}]\n")
        } else {
            String::new()
        };
        if is_gg {
            let sum_l = summary_line
                .unwrap_or("Total pot $500.00 | Main pot $300.00 | Side pot $200.00 | Rake $0.00");
            format!(
                "\
Poker Hand #HD99003333: Hold'em No Limit ($0.50/$1.00) - 2026/12/01 12:10:00
Table 'GG500' 6-max Seat #3 is the button
Seat 1: Short ($100.00 in chips)
Seat 2: DeepA ($200.00 in chips)
Seat 3: DeepB ($200.00 in chips)
Short: posts small blind $0.50
DeepA: posts big blind $1.00
*** HOLE CARDS ***
{dealt}DeepB: raises $199.00 to $200.00 and is all-in
Short: calls $99.50 and is all-in
DeepA: calls $199.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jc]
*** RIVER *** [2c 7d 9h Jc] [4s]
*** SHOWDOWN ***
Short: shows [{c_short}]
DeepA: shows [{c_a}]
DeepB: shows [{c_b}]
{collects}
*** SUMMARY ***
{sum_l}
"
            )
        } else {
            let sum_l = summary_line
                .unwrap_or("Total pot $500.00 Main pot $300.00. Side pot $200.00. | Rake $0");
            format!(
                "\
PokerStars Hand #99003333: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:10:00 UTC
Table 'Layers500' 6-max Seat #3 is the button
Seat 1: Short ($100.00 in chips)
Seat 2: DeepA ($200.00 in chips)
Seat 3: DeepB ($200.00 in chips)
Short: posts small blind $0.50
DeepA: posts big blind $1.00
*** HOLE CARDS ***
{dealt}DeepB: raises $199.00 to $200.00 and is all-in
Short: calls $99.50 and is all-in
DeepA: calls $199.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jc]
*** RIVER *** [2c 7d 9h Jc] [4s]
*** SHOW DOWN ***
Short: shows [{c_short}]
DeepA: shows [{c_a}]
DeepB: shows [{c_b}]
{collects}
*** SUMMARY ***
{sum_l}
"
            )
        }
    };

    let aa_tie_cards = ("Qc Qd", "As Ah", "Ac Ad");
    let diff_cards = ("Qc Qd", "As Ah", "Kc Kd");
    let strong_short_cards = ("As Ah", "Kc Kd", "Ks Kh");
    let short_tie_cards = ("As Ah", "Ac Ad", "Qc Qd");

    // 11 rejected scenarios from Astra R6 two_deep suite across both PokerStars and GGPoker (22 rejects)
    let bad_two_deep = [
        (
            "tie_exact",
            aa_tie_cards,
            "DeepA collected $150.00 from pot\nDeepB collected $350.00 from pot",
            true,
            None,
        ),
        (
            "tie_cent",
            aa_tie_cards,
            "DeepA collected $150.00 from pot\nDeepB collected $349.99 from pot",
            true,
            None,
        ),
        (
            "tie_partial",
            aa_tie_cards,
            "DeepA collected $150.00 from main pot\nDeepB collected $349.99 from pot",
            true,
            None,
        ),
        (
            "tie_main_only",
            aa_tie_cards,
            "DeepA collected $150.00 from main pot\nDeepB collected $150.00 from main pot\nDeepB collected $200.00 from side pot",
            true,
            None,
        ),
        (
            "tie_no_split",
            aa_tie_cards,
            "DeepA collected $300.00 from main pot\nDeepB collected $200.00 from side pot",
            true,
            None,
        ),
        (
            "different_ranks",
            diff_cards,
            "DeepA collected $300.00 from main pot\nDeepB collected $200.00 from side pot",
            true,
            None,
        ),
        (
            "untagged_non_split",
            diff_cards,
            "DeepA collected $300.00 from pot\nDeepB collected $200.00 from pot",
            true,
            None,
        ),
        (
            "unequal_try_split",
            diff_cards,
            "DeepA collected $150.00 from pot\nDeepB collected $349.99 from pot",
            true,
            None,
        ),
        (
            "stronger_short",
            strong_short_cards,
            "DeepA collected $250.00 from pot\nDeepB collected $249.99 from pot",
            true,
            None,
        ),
        (
            "tie_nondealt",
            aa_tie_cards,
            "DeepA collected $150.00 from pot\nDeepB collected $349.99 from pot",
            false,
            None,
        ),
        (
            "tie_minimal",
            aa_tie_cards,
            "DeepA collected $150.00 from pot\nDeepB collected $349.99 from pot",
            false,
            Some("Total pot $500.00 | Rake $0"),
        ),
        (
            "tie_even_shortfall_cent",
            aa_tie_cards,
            "DeepA collected $250.00 from pot\nDeepB collected $249.99 from pot",
            true,
            None,
        ),
        (
            "short_true_tie_even_shortfall_cent",
            short_tie_cards,
            "Short collected $150.00 from pot\nDeepA collected $349.99 from pot",
            true,
            None,
        ),
    ];

    for (tag, cards, collects, dealt, sum_line) in bad_two_deep {
        for is_gg in [false, true] {
            let txt = mk_3way_cards(is_gg, cards, collects, dealt, sum_line);
            let res = parse_hand_auto(&txt).and_then(|r| canonicalize_and_verify(r, 200, 1));
            assert!(res.is_err(), "{tag} (gg={is_gg}) must be quarantined, got {res:?}");
        }
    }

    // All positive two_deep controls across both PokerStars and GGPoker
    let good_two_deep = [
        (
            "tie_control",
            aa_tie_cards,
            "DeepA collected $250.00 from pot\nDeepB collected $250.00 from pot",
        ),
        (
            "tie_control_explicit",
            aa_tie_cards,
            "DeepA collected $150.00 from main pot\nDeepB collected $150.00 from main pot\nDeepA collected $100.00 from side pot\nDeepB collected $100.00 from side pot",
        ),
        (
            "winner_scoops",
            diff_cards,
            "DeepA collected $500.00 from pot",
        ),
        (
            "stronger_short_control",
            strong_short_cards,
            "Short collected $300.00 from main pot\nDeepA collected $100.00 from side pot\nDeepB collected $100.00 from side pot",
        ),
        (
            "short_true_tie_exact",
            short_tie_cards,
            "Short collected $150.00 from pot\nDeepA collected $350.00 from pot",
        ),
    ];

    for (tag, cards, collects) in good_two_deep {
        for is_gg in [false, true] {
            let txt = mk_3way_cards(is_gg, cards, collects, true, None);
            let res = parse_hand_auto(&txt).and_then(|r| canonicalize_and_verify(r, 201, 1));
            assert!(res.is_ok(), "{tag} (gg={is_gg}) must be accepted, got {res:?}");
        }
    }

    // Exact odd-cent zero-rake positive controls ($500.01 via $0.01 dead ante -> $250.01/$250.00 & $150.01/$350.00;
    // $20.01 HU -> $10.01/$10.00 & $10.00/$10.01) + even $20.00 -> $10.01/$9.99 rejection
    let mk_odd_3way = |c_str: &str, col_a: &str, col_b: &str| {
        let _ = c_str;
        format!(
            "\
PokerStars Hand #99004444: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:15:00 UTC
Table 'OddCent' 6-max Seat #3 is the button
Seat 1: Short ($100.01 in chips)
Seat 2: DeepA ($200.00 in chips)
Seat 3: DeepB ($200.00 in chips)
Short: posts the ante $0.01
DeepA: posts the ante $0.01
DeepB: posts the ante $0.01
Short: posts small blind $0.50
DeepA: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Short [Qc Qd]
Dealt to DeepA [As Ah]
Dealt to DeepB [Ac Ad]
DeepB: raises $198.99 to $199.99 and is all-in
Short: calls $99.50 and is all-in
DeepA: calls $198.99 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jc]
*** RIVER *** [2c 7d 9h Jc] [4s]
*** SHOW DOWN ***
Short: shows [Qc Qd]
DeepA: shows [As Ah]
DeepB: shows [Ac Ad]
{col_a}
{col_b}
*** SUMMARY ***
Total pot $500.01 Main pot $300.03. Side pot $199.98. | Rake $0
"
        )
    };
    assert!(parse_hand_auto(&mk_odd_3way("aa", "DeepA collected $250.01 from pot", "DeepB collected $250.00 from pot"))
        .and_then(|r| canonicalize_and_verify(r, 202, 1))
        .is_ok());
    assert!(parse_hand_auto(&mk_odd_3way("aa", "DeepA collected $250.02 from pot", "DeepB collected $249.99 from pot"))
        .and_then(|r| canonicalize_and_verify(r, 203, 1))
        .is_err());

    let mk_hu_cent = |total_pot: &str, ante: &str, c1: &str, c2: &str| {
        format!(
            "\
PokerStars Hand #99004445: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:16:00 UTC
Table 'HuOdd' 6-max Seat #1 is the button
Seat 1: Alpha ($10.01 in chips)
Seat 2: Bravo ($10.00 in chips)
{ante}Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Kd]
Dealt to Bravo [Ah Ks]
Alpha: raises $9.50 to $10.00 and is all-in
Bravo: calls $9.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jc]
*** RIVER *** [2c 7d 9h Jc] [4s]
*** SHOW DOWN ***
Alpha: shows [As Kd]
Bravo: shows [Ah Ks]
{c1}
{c2}
*** SUMMARY ***
Total pot {total_pot} | Rake $0
"
        )
    };
    assert!(parse_hand_auto(&mk_hu_cent("$20.01", "Alpha: posts the ante $0.01\n", "Alpha collected $10.01 from pot", "Bravo collected $10.00 from pot"))
        .and_then(|r| canonicalize_and_verify(r, 204, 1))
        .is_ok());
    assert!(parse_hand_auto(&mk_hu_cent("$20.01", "Alpha: posts the ante $0.01\n", "Alpha collected $10.00 from pot", "Bravo collected $10.01 from pot"))
        .and_then(|r| canonicalize_and_verify(r, 205, 1))
        .is_ok());
    // Even $20.00 zero-rake split cannot pay $10.01 / $9.99
    assert!(parse_hand_auto(&mk_hu_cent("$20.00", "", "Alpha collected $10.01 from pot", "Bravo collected $9.99 from pot"))
        .and_then(|r| canonicalize_and_verify(r, 206, 1))
        .is_err());
}

#[test]
fn v5100_wave10_r10_b3_negfees_and_r9_b3_summary_pot_quarantine() {
    let mk_hu_summary = |is_gg: bool, summary: &str| {
        if is_gg {
            format!(
                "\
Poker Hand #HD99007777: Hold'em No Limit ($0.50/$1.00) - 2026/12/01 12:30:00
Table 'GGFees' 2-max Seat #1 is the button
Seat 1: Alpha ($50.00 in chips)
Seat 2: Bravo ($50.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Ah]
Dealt to Bravo [Ks Kd]
Alpha: raises $9.00 to $10.00
Bravo: calls $9.00
*** FLOP *** [2c 7d 9h]
Bravo: checks
Alpha: checks
*** TURN *** [2c 7d 9h] [Jh]
Bravo: checks
Alpha: checks
*** RIVER *** [2c 7d 9h Jh] [4s]
Bravo: checks
Alpha: checks
*** SHOWDOWN ***
Alpha: shows [As Ah]
Bravo: shows [Ks Kd]
Alpha collected $20.00 from pot
*** SUMMARY ***
{summary}
"
            )
        } else {
            format!(
                "\
PokerStars Hand #99007777: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:30:00 UTC
Table 'PSFees' 2-max Seat #1 is the button
Seat 1: Alpha ($50.00 in chips)
Seat 2: Bravo ($50.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Ah]
Dealt to Bravo [Ks Kd]
Alpha: raises $9.00 to $10.00
Bravo: calls $9.00
*** FLOP *** [2c 7d 9h]
Bravo: checks
Alpha: checks
*** TURN *** [2c 7d 9h] [Jh]
Bravo: checks
Alpha: checks
*** RIVER *** [2c 7d 9h Jh] [4s]
Bravo: checks
Alpha: checks
*** SHOW DOWN ***
Alpha: shows [As Ah]
Bravo: shows [Ks Kd]
Alpha collected $20.00 from pot
*** SUMMARY ***
{summary}
"
            )
        }
    };

    for (tag, sum_text, expected_sub) in [
        ("negfees_neg_rake_pos_splash", "Total pot $20.00 | Rake -$1.00 | Splash fee $1.00", "negative Rake"),
        ("negfees_pos_rake_neg_splash", "Total pot $20.00 | Rake $1.00 | Splash fee -$1.00", "negative Splash fee"),
        ("negfees_neg_splash_dollar", "Total pot $20.00 | Rake $1.00 | Splash fee $-1.00", "negative Splash fee"),
        ("negfees_neg_rake_pos_jackpot", "Total pot $20.00 | Rake -$1.00 | Jackpot $1.00", "negative Rake"),
        ("dup_same_line_total", "Total pot $20.00 | Total pot $20.00 | Rake $0.00", "duplicate Total pot"),
        ("dup_two_line_total", "Total pot $20.00 | Rake $0.00\nTotal pot $20.00 | Rake $0.00", "duplicate Total pot"),
        ("total_pot_qm", "Total pot ??? | Rake $0.00", "invalid Total pot"),
        ("neg_first_total_pot", "Total pot -$20.00 | Rake $0.00", "negative"),
        ("rake_qm", "Total pot $20.00 | Rake ???", "invalid Rake"),
        ("rake_inline_side0", "Total pot $20.00 | Rake $0 Side pot-0 $1", "invalid Side pot index 0"),
    ] {
        for is_gg in [false, true] {
            let txt = mk_hu_summary(is_gg, sum_text);
            let err = parse_hand_auto(&txt)
                .and_then(|r| canonicalize_and_verify(r, 300, 1))
                .expect_err(&format!("{tag} (gg={is_gg}) must quarantine"));
            let msg = err.to_string();
            assert!(
                msg.contains(expected_sub),
                "{tag} (gg={is_gg}) unexpected error `{msg}` (expected `{expected_sub}`)"
            );
        }
    }

    // Valid control across PS and GG
    for is_gg in [false, true] {
        let txt = mk_hu_summary(is_gg, "Total pot $20.00 | Rake $0.00");
        parse_hand_auto(&txt)
            .and_then(|r| canonicalize_and_verify(r, 301, 1))
            .unwrap_or_else(|e| panic!("valid control (gg={is_gg}) must pass, got: {e}"));
    }

    // Cashout hand with malformed summary (`Rake ???`) must still be quarantined; valid negative cashout fee passes.
    let mk_cashout = |is_gg: bool, summary: &str| {
        if is_gg {
            format!(
                "\
Poker Hand #HD99007778: Hold'em No Limit ($0.05/$0.10) - 2026/12/01 12:35:00
Table 'GGCashout' 2-max Seat #1 is the button
Seat 1: Hero ($10 in chips)
Seat 2: Villain ($10 in chips)
Hero: posts small blind $0.05
Villain: posts big blind $0.10
*** HOLE CARDS ***
Dealt to Hero [Kh Kd]
Dealt to Villain [As Ad]
Hero: raises $0.20 to $0.25
Villain: raises $9.75 to $10 and is all-in
Hero: calls $9.75 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
Hero cashed out the hand for $1.50 | Cash Out Fee $0.05
*** SHOWDOWN ***
Villain: shows [As Ad]
Hero: shows [Kh Kd]
Villain collected $19 from pot
*** SUMMARY ***
{summary}
"
            )
        } else {
            format!(
                "\
PokerStars Hand #99007778: Hold'em No Limit ($0.05/$0.10 USD) - 2026/12/01 12:35:00 UTC
Table 'PSCashout' 2-max Seat #1 is the button
Seat 1: Hero ($10 in chips)
Seat 2: Villain ($10 in chips)
Hero: posts small blind $0.05
Villain: posts big blind $0.10
*** HOLE CARDS ***
Dealt to Hero [Kh Kd]
Dealt to Villain [As Ad]
Hero: raises $0.20 to $0.25
Villain: raises $9.75 to $10 and is all-in
Hero: calls $9.75 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
Hero cashed out the hand for $1.50 | Cash Out Fee $0.05
*** SHOW DOWN ***
Villain: shows [As Ad]
Hero: shows [Kh Kd]
Villain collected $19 from pot
*** SUMMARY ***
{summary}
"
            )
        }
    };
    for is_gg in [false, true] {
        let good_co = mk_cashout(is_gg, "Total pot $20 | Rake $1");
        let ch = parse_hand_auto(&good_co)
            .and_then(|r| canonicalize_and_verify(r, 302, 1))
            .expect("valid negative cashout_fee control must pass");
        assert_eq!(ch.accounting.cashout_fee_units, -15_000);

        let bad_co = mk_cashout(is_gg, "Total pot $20 | Rake ???");
        assert!(
            parse_hand_auto(&bad_co).and_then(|r| canonicalize_and_verify(r, 303, 1)).is_err(),
            "cashout with Rake ??? (gg={is_gg}) must quarantine"
        );
    }

    // CoinPoker negative Rake (`Total pot ₮190 | Rake ₮-26`) inferred splash drop recovery must STILL pass!
    let cp_splash_drop_neg_rake = "\
CoinPoker Hand #2144869999: Hold'em No Limit (₮1.00/₮2.00 ante ₮0.00 CPCC) - 2026/12/01 12:40:00 GMT
Table 'NL ₮2 - 214486' 2-max Seat #1 is the button
Seat 1: CpA (₮200.00 in chips)
Seat 2: CpB (₮200.00 in chips)
CpA: posts small blind ₮1.00
CpB: posts big blind ₮2.00
*** HOLE CARDS ***
CpA: raises ₮79.00 to ₮80.00
CpB: calls ₮78.00
*** FLOP *** [Jc 7s 8h]
CpA: checks
CpB: checks
*** TURN *** [Jc 7s 8h] [5c]
CpA: checks
CpB: checks
*** RIVER *** [Jc 7s 8h 5c] [3s]
CpA: checks
CpB: checks
*** SHOW DOWN ***
CpA: shows [As Ah]
CpB: shows [Ks Kd]
CpA collected ₮186.00 from pot
*** SUMMARY ***
Total pot ₮190.00 | Rake ₮-26.00
Board [Jc 7s 8h 5c 3s]
";
    let ch_cp_drop = parse_hand_auto(cp_splash_drop_neg_rake)
        .and_then(|r| canonicalize_and_verify(r, 304, 1))
        .expect("CoinPoker inferred splash drop recovery with negative Rake must pass");
    assert_eq!(ch_cp_drop.accounting.splash_dropped_units, 300_000);
    assert_eq!(ch_cp_drop.accounting.rake_units, 40_000);
}
