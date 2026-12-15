//! Wave v5.0.103 regression tests for `pd-model` + `pd-parsers` (`C2`, `PAR-01`..`PAR-04`).

use pd_model::{canonicalize_and_verify, Currency, QuarantineReason};
use pd_parsers::archive::{
    split_hands_str, stream_hands_from_zip_reader_with_cancel,
};
use pd_parsers::parse_hand_auto;
use pd_parsers::tournament_meta::parse_tournament_buyin_with_context;
use std::io::{Cursor, Write as _};
use std::path::Path;
use std::sync::atomic::AtomicBool;

fn build_ps_625_hand(level: &str, sb: &str, bb: &str, call_amt: &str, raise_amt: &str, c1: &str, c4: &str) -> String {
    format!(
        "PokerStars Hand #625001: Tournament #9990001, $10+$1 USD Hold'em No Limit - Level {level} ({sb}/{bb}) - 2026/12/01 10:00:00 UTC\n\
         Table '9990001 1' 9-max Seat #1 is the button\n\
         Seat 1: Hero (5000 in chips)\n\
         Seat 2: S2 (5000 in chips)\n\
         Seat 3: S3 (5000 in chips)\n\
         Seat 4: Vil (5000 in chips)\n\
         Seat 5: S5 (5000 in chips)\n\
         Seat 6: S6 (5000 in chips)\n\
         Seat 7: S7 (5000 in chips)\n\
         Hero: posts the ante 6\n\
         S2: posts the ante 6\n\
         S3: posts the ante 6\n\
         Vil: posts the ante 6\n\
         S5: posts the ante 6\n\
         S6: posts the ante 6\n\
         S7: posts the ante 6\n\
         S2: posts small blind {sb}\n\
         S3: posts big blind {bb}\n\
         *** HOLE CARDS ***\n\
         Dealt to Hero [7c 6d]\n\
         Vil: raises {raise_amt} to 254\n\
         S5: folds\n\
         S6: folds\n\
         S7: folds\n\
         Hero: calls {call_amt}\n\
         S2: folds\n\
         S3: folds\n\
         *** FLOP *** [Qd Jd Ah]\n\
         Vil: checks\n\
         Hero: checks\n\
         *** TURN *** [Qd Jd Ah] [Jc]\n\
         Vil: checks\n\
         Hero: checks\n\
         *** RIVER *** [Qd Jd Ah Jc] [Kc]\n\
         Vil: checks\n\
         Hero: checks\n\
         *** SHOW DOWN ***\n\
         Vil: shows [8c 9c] (a pair of Jacks)\n\
         Hero: shows [7c 6d] (a pair of Jacks)\n\
         Hero collected {c1} from pot\n\
         Vil collected {c4} from pot\n\
         *** SUMMARY ***\n\
         Total pot 625 | Rake 0\n\
         Board [Qd Jd Ah Jc Kc]\n"
    )
}

#[test]
fn c2_actual625_pokerstars_odd_chip_split_and_negative_controls() {
    // Blinds 25/50, 7 antes of 6, two callers/raisers at 254, SB+BB fold -> pot 625 split 312 + 313.
    let actual625 = build_ps_625_hand("II", "25", "50", "254", "204", "312", "313");
    let res_ok = parse_hand_auto(&actual625).and_then(|raw| canonicalize_and_verify(raw, 1, 1));
    assert!(
        res_ok.is_ok(),
        "valid integer odd-chip 312/313 split of 625 at 25/50 must pass: {res_ok:?}"
    );

    // Negative controls at 25/50: payouts summing to 624 (311+313) or unequal 311/314 (diff=3 > 1) MUST reject.
    let bad625 = build_ps_625_hand("II", "25", "50", "254", "204", "311", "313");
    let res_bad = parse_hand_auto(&bad625).and_then(|raw| canonicalize_and_verify(raw, 1, 1));
    assert!(res_bad.is_err(), "624 collected vs 625 pot must reject");

    let bad625swap = build_ps_625_hand("II", "25", "50", "254", "204", "311", "314");
    let res_swap = parse_hand_auto(&bad625swap).and_then(|raw| canonicalize_and_verify(raw, 1, 1));
    assert!(res_swap.is_err(), "unequal 311/314 (diff=3 > 1) split must reject");

    // P1#6: Direct model-level `canonicalize_and_verify` bypass check (312/313 replaced by 311/314 on RawParsedHand directly)
    let mut raw_model = parse_hand_auto(&actual625).unwrap();
    let mut collects_seen = 0usize;
    for ev in &mut raw_model.events {
        if ev.action == pd_model::ActionKind::Collect {
            ev.amount = if collects_seen == 0 {
                311 * pd_model::UNIT_SCALE
            } else {
                314 * pd_model::UNIT_SCALE
            };
            collects_seen += 1;
        }
    }
    assert_eq!(collects_seen, 2);
    let model_reject = canonicalize_and_verify(raw_model, 1, 1);
    assert!(
        matches!(model_reject, Err(QuarantineReason::ChipImbalance { .. })),
        "P1#6 direct model canonicalize_and_verify must reject unequal 311/314 split: {model_reject:?}"
    );
}

#[test]
fn par01_04_xml_party_lowercase_utf8_unsupported_and_currency_checks() {
    // PAR-01a: iPoker XML `<game\tgamecode=...>` & `<game\ngamecode=...>` both split cleanly.
    let xml = "<session><game\tgamecode=\"1\"><a>1</a></game><game\ngamecode=\"2\"><a>2</a></game></session>";
    let xml_blocks = split_hands_str(xml);
    assert_eq!(xml_blocks.len(), 2, "tab/LF after <game must still split 2 XML blocks: {xml_blocks:?}");

    // PAR-01b: PartyPoker lowercase header banner splits cleanly alongside TitleCase banner.
    let party = concat!(
        "***** hand history for game 11 *****\n",
        "$0.50/$1 USD NL Texas Hold'em\n",
        "Table TEST\n",
        "\n",
        "***** Hand History For Game 12 *****\n",
        "$0.50/$1 USD NL Texas Hold'em\n",
        "Table TEST\n",
    );
    let party_blocks = split_hands_str(party);
    assert_eq!(party_blocks.len(), 2, "lowercase PartyPoker banner must split cleanly: {party_blocks:?}");

    // PAR-01c: ZIP streaming yields valid hands from good.txt AND reports corrupted compressed entry via on_entry_error!
    let mut buf = Vec::new();
    {
        let mut zw = zip::ZipWriter::new(Cursor::new(&mut buf));
        let opts_good = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        zw.start_file("good.txt", opts_good).unwrap();
        zw.write_all(b"PokerStars Hand #1: Hold'em No Limit ($0.50/$1.00 USD) - 2026/01/01 10:00:00 UTC\n").unwrap();
        let opts_bad = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zw.start_file("bad.txt", opts_bad).unwrap();
        zw.write_all(b"CORRUPT_TARGET_PAYLOAD_AAAABBBBCCCCDDDD1234567890").unwrap();
        zw.finish().unwrap();
    }
    // Flip compressed payload bytes right after local header `bad.txt` (leaving central directory intact)
    if let Some(pos) = buf.windows(7).position(|w| w == b"bad.txt") {
        let target_idx = pos + 7;
        if target_idx + 2 < buf.len() {
            buf[target_idx] ^= 0xFF;
            buf[target_idx + 1] ^= 0xFF;
        }
    }
    let cancel = AtomicBool::new(false);
    let mut seen_blocks = 0usize;
    let mut entry_errs: Vec<String> = Vec::new();
    stream_hands_from_zip_reader_with_cancel(
        Cursor::new(&buf),
        Path::new("test.zip"),
        None,
        0,
        Some(&cancel),
        &mut |_, _| seen_blocks += 1,
        &mut |entry, e| entry_errs.push(format!("{entry}: {e}")),
    )
    .unwrap();
    assert_eq!(seen_blocks, 1, "good.txt must still stream cleanly before bad.txt");
    assert!(!entry_errs.is_empty(), "PAR-01c negative control: corrupted compressed ZIP entry MUST trigger on_entry_error");

    // PAR-02: UTF-8 multi-byte seat name (`AЖ`) in Summary line must NEVER panic parser.
    let ps_utf8 = "\
PokerStars Hand #1006: Hold'em No Limit ($0.50/$1.00 USD) - 2026/01/01 10:00:00 UTC
Table 'ABC_55 0' 6-max Seat #1 is the button
Seat 1: AЖ ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
AЖ: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to AЖ [As Kd]
AЖ: folds
Uncalled bet ($0.50) returned to Bravo
Bravo collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0
Seat 1: AЖ (button) folded before Flop
";
    let parsed_u8 = parse_hand_auto(ps_utf8).unwrap();
    assert!(canonicalize_and_verify(parsed_u8, 1, 1).is_ok());

    // PAR-03: Unsupported `Omaha Hi/Lo Pot Limit` must NOT pass under generic prefix `PPP_55 0`.
    let hilo_ppp = "\
PokerStars Hand #1008: Omaha Hi/Lo Pot Limit ($0.50/$1.00 USD) - 2026/01/01 10:00:00 UTC
Table 'PPP_55 0' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Kd Qc Jd]
Alpha: folds
Uncalled bet ($0.50) returned to Bravo
Bravo collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0
";
    let hilo_res = parse_hand_auto(hilo_ppp);
    assert!(
        matches!(hilo_res, Err(QuarantineReason::ParseError(_))),
        "Omaha Hi/Lo on PPP_ table must reject as unsupported game type, got {hilo_res:?}"
    );

    // P1#7: `GGPoker Hand #1008: Omaha Hi/Lo Pot Limit ...` on regular table must also reject!
    let hilo_gg = hilo_ppp
        .replace("PokerStars Hand #1008:", "GGPoker Hand #1008:")
        .replace("Table 'PPP_55 0'", "Table 'GG_OMH 1'");
    let hilo_gg_res = parse_hand_auto(&hilo_gg);
    assert!(
        matches!(hilo_gg_res, Err(QuarantineReason::ParseError(_))),
        "P1#7 GGPoker Omaha Hi/Lo must reject cleanly, got {hilo_gg_res:?}"
    );

    // P1#8: Converted `PPP_` hand with explicit `(¥50/¥100 JPY)` must NOT misclassify `¥` as Currency::Cny!
    let ppp_jpy = "\
PokerStars Hand #1009: Hold'em No Limit (¥50/¥100 JPY) - 2026/01/01 10:00:00 UTC
Table 'PPP_55 0' 6-max Seat #1 is the button
Seat 1: Alpha (¥10000 in chips)
Seat 2: Bravo (¥10000 in chips)
Alpha: posts small blind ¥50
Bravo: posts big blind ¥100
*** HOLE CARDS ***
Alpha: folds
Uncalled bet (¥50) returned to Bravo
Bravo collected ¥100 from pot
*** SUMMARY ***
Total pot ¥100 | Rake ¥0
";
    let parsed_ppp_jpy = parse_hand_auto(ppp_jpy).unwrap();
    assert_eq!(
        parsed_ppp_jpy.currency,
        Currency::Other,
        "P1#8 converted PPP_ (¥50/¥100 JPY) must be Currency::Other (explicit JPY overrides ¥ symbol), got {:?}",
        parsed_ppp_jpy.currency
    );

    // PAR-04: Explicit JPY must NOT become `Currency::Cny`, and mixed `€5+£5+€1` buyin must NOT claim known.
    let ps_jpy = "\
PokerStars Hand #1007: Hold'em No Limit (50/100 JPY) - 2026/01/01 10:00:00 UTC
Table 'ABC_55 0' 6-max Seat #1 is the button
Seat 1: Alpha (10000 in chips)
Seat 2: Bravo (10000 in chips)
Alpha: posts small blind 50
Bravo: posts big blind 100
*** HOLE CARDS ***
Alpha: folds
Uncalled bet (50) returned to Bravo
Bravo collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
    let parsed_jpy = parse_hand_auto(ps_jpy).unwrap();
    assert_ne!(
        parsed_jpy.currency,
        Currency::Cny,
        "JPY hand must never be conflated with Currency::Cny"
    );
    let mixed_buyin = parse_tournament_buyin_with_context("€5+£5+€1 KO", Currency::Eur, true);
    assert!(
        !mixed_buyin.known,
        "mixed currency buyin €5+£5+€1 must stay unknown: {mixed_buyin:?}"
    );
}

#[test]
fn astra_r2_p1_7_whitespace_hilo_and_p1_8_ante_jpy_parens() {
    let template_ps = "\
PokerStars Hand #1010: {GAME} ($0.50/$1.00 USD) - 2026/01/01 10:00:00 UTC
Table 'T1' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Kd Qc Jd]
Alpha: folds
Uncalled bet ($0.50) returned to Bravo
Bravo collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0
";
    for game in ["Omaha  Hi/Lo Pot Limit", "Omaha\tHi/Lo Pot Limit"] {
        let ps_raw = template_ps.replace("{GAME}", game);
        assert!(
            matches!(parse_hand_auto(&ps_raw), Err(QuarantineReason::ParseError(_))),
            "R1 P1 #7 PS whitespace-normalized '{game:?}' must reject"
        );
        let gg_raw = ps_raw.replace("PokerStars Hand #1010:", "GGPoker Hand #1010:");
        assert!(
            matches!(parse_hand_auto(&gg_raw), Err(QuarantineReason::ParseError(_))),
            "R1 P1 #7 GG whitespace-normalized '{game:?}' must reject"
        );
    }

    let ppp_ante_jpy = "\
PokerStars Hand #1011: Hold'em No Limit (¥50/¥100(5) JPY) - 2026/01/01 10:00:00 UTC
Table 'PPP_55 0' 6-max Seat #1 is the button
Seat 1: Alpha (¥10000 in chips)
Seat 2: Bravo (¥10000 in chips)
Alpha: posts small blind ¥50
Bravo: posts big blind ¥100
*** HOLE CARDS ***
Alpha: folds
Uncalled bet (¥50) returned to Bravo
Bravo collected ¥100 from pot
*** SUMMARY ***
Total pot ¥100 | Rake ¥0
";
    let parsed = parse_hand_auto(ppp_ante_jpy).unwrap();
    assert_eq!(
        parsed.currency,
        Currency::Other,
        "R1 P1 #8 (¥50/¥100(5) JPY) must resolve to Currency::Other, got {:?}",
        parsed.currency
    );
}
