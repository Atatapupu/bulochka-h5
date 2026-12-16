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

#[test]
fn r8_domain1_parser_regressions() {
    let parse_or_canon_err = |raw: &str, label: &str| {
        let res = parse_hand_auto(raw).and_then(|p| canonicalize_and_verify(p, 901, 1).map(|_| ()));
        assert!(res.is_err(), "{label} must quarantine");
    };

    // R8-P1-02: WPN_Audit and CGG_Audit reject 405/285; CoinPoker rejects Total pot mismatch & Rake ₮xyz
    let ps_405_285 = "\
PokerStars Hand #88001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/01/01 10:00:00 UTC
Table 'R7DeclNet' 6-max Seat #1 is the button
Seat 1: Dead ($5.00 in chips)
Seat 2: Short ($1.00 in chips)
Seat 3: DeepA ($2.50 in chips)
Seat 4: DeepB ($2.50 in chips)
Dead: posts small blind $0.50
Short: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Short [As Ac]
DeepA: raises $1.50 to $2.50 and is all-in
DeepB: calls $2.50 and is all-in
Dead: calls $0.50
Dead: folds
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Js]
*** RIVER *** [2c 7d 9h Js] [4s]
*** SHOW DOWN ***
Short: shows [As Ac]
DeepA: shows [Ks Kd]
DeepB: shows [Qh Qd]
Short collected $3.90 from main pot
DeepA collected $3.00 from pot
*** SUMMARY ***
Total pot $7.00 Main pot $4.05 Side pot $2.85 | Rake $0.10
Board [2c 7d 9h Js 4s]
";
    parse_or_canon_err(ps_405_285, "PS 405/285");
    parse_or_canon_err(&ps_405_285.replace("R7DeclNet", "WPN_Audit"), "WPN_Audit 405/285");
    parse_or_canon_err(&ps_405_285.replace("R7DeclNet", "CGG_Audit"), "CGG_Audit 405/285");

    let cp_base = "\
CoinPoker Hand #88002: Hold'em No Limit (₮0.50/₮1.00) 2026/05/01 12:00:00 GMT
Table 'NLHE 100' 2-max Seat #1 is the button
Seat 1: Hero (₮100.00 in chips)
Seat 2: Villain (₮100.00 in chips)
Hero: posts small blind ₮0.50
Villain: posts big blind ₮1.00
*** HOLE CARDS ***
Dealt to Hero [As Ah]
Dealt to Villain [Ks Kd]
Hero: raises ₮99.50 to ₮100.00 and is all-in
Villain: calls ₮99.00 and is all-in
SPLASH dropped ₮20.00
*** FLOP *** [Jc 7s 8h]
*** TURN *** [Jc 7s 8h] [5c]
*** RIVER *** [Jc 7s 8h 5c] [3s]
*** SHOW DOWN ***
Hero: shows [As Ah]
Villain: shows [Ks Kd]
Hero collected ₮215.00 from pot
*** SUMMARY ***
Total pot ₮220.00 | Rake ₮5.00
Board [Jc 7s 8h 5c 3s]
";
    canonicalize_and_verify(parse_hand_auto(cp_base).unwrap(), 902, 1).unwrap();
    parse_or_canon_err(&cp_base.replace("Total pot ₮220.00", "Total pot ₮820.00"), "CoinPoker Total pot ₮820");

    let cp_420 = "\
CoinPoker Hand #88003: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT
Table 'NLHE 200' 2-max Seat #1 is the button
Seat 1: Hero (₮100.00 in chips)
Seat 2: Villain (₮100.00 in chips)
Hero: posts small blind ₮1.00
Villain: posts big blind ₮2.00
*** HOLE CARDS ***
Dealt to Hero [As Ah]
Dealt to Villain [2c 3d]
Hero: calls ₮1.00
Villain: checks
*** FLOP *** [Jc 7s 8h]
Villain: checks
Hero: checks
*** TURN *** [Jc 7s 8h] [5c]
Villain: checks
Hero: checks
*** RIVER *** [Jc 7s 8h 5c] [3s]
Villain: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [As Ah]
Villain: shows [2c 3d]
Hero collected ₮4.20 from pot
*** SUMMARY ***
Total pot ₮4.20 | Rake ₮0.00
Board [Jc 7s 8h 5c 3s]
";
    let cp_420_fixed = cp_420
        .replace("Hero: calls ₮1.00", "Hero: raises ₮1.10 to ₮2.10")
        .replace("*** HOLE CARDS ***\nDealt to Hero [As Ah]\nDealt to Villain [2c 3d]\nHero: raises ₮1.10 to ₮2.10\nVillain: checks",
                 "*** HOLE CARDS ***\nDealt to Hero [As Ah]\nDealt to Villain [2c 3d]\nHero: raises ₮1.10 to ₮2.10\nVillain: calls ₮0.10");
    canonicalize_and_verify(parse_hand_auto(&cp_420_fixed).unwrap(), 903, 1).unwrap();
    parse_or_canon_err(&cp_420_fixed.replace("Rake ₮0.00", "Rake ₮xyz"), "CoinPoker malformed Rake ₮xyz");

    // R8-P1-04: CoinPoker royal flush sole winner, CoinPoker AA vs KK with KK winning, PS hidden RF winner
    let cp_rf_sole = "\
CoinPoker Hand #88004: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT
Table 'RF 200' 2-max Seat #1 is the button
Seat 1: Hero (₮100.00 in chips)
Seat 2: Villain (₮100.00 in chips)
Hero: posts small blind ₮1.00
Villain: posts big blind ₮2.00
*** HOLE CARDS ***
Dealt to Hero [2c 3d]
Dealt to Villain [4h 5c]
Hero: calls ₮1.00
Villain: checks
*** FLOP *** [As Ks Qs]
Villain: checks
Hero: checks
*** TURN *** [As Ks Qs] [Js]
Villain: checks
Hero: checks
*** RIVER *** [As Ks Qs Js] [Ts]
Villain: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [2c 3d]
Villain: shows [4h 5c]
Hero collected ₮4.00 from pot
*** SUMMARY ***
Total pot ₮4.00 | Rake ₮0.00
Board [As Ks Qs Js Ts]
";
    assert!(
        matches!(
            parse_hand_auto(cp_rf_sole).and_then(|p| canonicalize_and_verify(p, 904, 1)),
            Err(QuarantineReason::ChipImbalance { .. })
        ),
        "CoinPoker royal flush sole winner must fail with ChipImbalance"
    );
    assert!(
        matches!(
            parse_hand_auto(&cp_base.replace("Hero collected ₮215.00 from pot", "Villain collected ₮215.00 from pot"))
                .and_then(|p| canonicalize_and_verify(p, 905, 1)),
            Err(QuarantineReason::ChipImbalance { .. })
        ),
        "CoinPoker AA vs KK with KK winning must fail with ChipImbalance"
    );

    let ps_rf_hidden = "\
PokerStars Hand #88005: Hold'em No Limit ($1.00/$2.00 USD) - 2026/01/01 10:00:00 UTC
Table 'RFT' 2-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: Villain ($100.00 in chips)
Hero: posts small blind $1.00
Villain: posts big blind $2.00
*** HOLE CARDS ***
Dealt to Villain [2c 3d]
Hero: calls $1.00
Villain: checks
*** FLOP *** [As Ks Qs]
Villain: checks
Hero: checks
*** TURN *** [As Ks Qs] [Js]
Villain: checks
Hero: checks
*** RIVER *** [As Ks Qs Js] [Ts]
Villain: checks
Hero: checks
*** SHOW DOWN ***
Villain: shows [2c 3d]
Hero collected $3.90 from pot
*** SUMMARY ***
Total pot $4.00 | Rake $0.10
Board [As Ks Qs Js Ts]
";
    assert!(
        matches!(
            parse_hand_auto(ps_rf_hidden).and_then(|p| canonicalize_and_verify(p, 906, 1)),
            Err(QuarantineReason::ChipImbalance { .. })
        ),
        "PS royal flush hidden winner sole collect must fail with ChipImbalance"
    );

    // R8-P1-05: CoinPoker 95-unit imbalance still rejected under InsuranceFan & CashoutClub names,
    // while explicit `cashed out the hand for` still passes cleanly.
    let cp_imbal = cp_base
        .replace("Hero collected ₮215.00 from pot", "Hero collected ₮100.00 from pot");
    parse_or_canon_err(&cp_imbal, "CoinPoker 95u imbalance baseline");
    parse_or_canon_err(&cp_imbal.replace("Villain", "InsuranceFan"), "CoinPoker player InsuranceFan");
    parse_or_canon_err(&cp_imbal.replace("NLHE 100", "CashoutClub"), "CoinPoker table CashoutClub");

    let cp_explicit_cashout_ok = "\
CoinPoker Hand #88008: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT
Table 'CashoutClub' 2-max Seat #1 is the button
Seat 1: Hero (₮200.00 in chips)
Seat 2: InsuranceFan (₮200.00 in chips)
Hero: posts small blind ₮1.00
InsuranceFan: posts big blind ₮2.00
*** HOLE CARDS ***
Dealt to Hero [As Kh]
Dealt to InsuranceFan [Qc Qd]
Hero: raises ₮199.00 to ₮200.00 and is all-in
InsuranceFan: calls ₮198.00 and is all-in
*** FLOP *** [Ah 7d 2c]
Hero cashed out the hand for ₮280.00 | Cash Out Fee ₮2.00
*** TURN *** [Ah 7d 2c] [9s]
*** RIVER *** [Ah 7d 2c 9s] [4h]
*** SHOW DOWN ***
Hero: shows [As Kh]
InsuranceFan: shows [Qc Qd]
*** SUMMARY ***
Total pot ₮400.00 | Rake ₮3.00 | Splash ₮0.20
Board [Ah 7d 2c 9s 4h]
";
    let ch_co = canonicalize_and_verify(parse_hand_auto(cp_explicit_cashout_ok).unwrap(), 907, 1).unwrap();
    assert_eq!(ch_co.accounting.imbalance_units, 0);

    // R8-P1-07: GGPoker 2^64 aggregate fee wrap rejected strictly as ParseError (tied hands control)
    let gg_wrap = "\
Poker Hand #GG88006: Hold'em No Limit ($1.00/$2.00) - 2026/01/01 10:00:00
Table 'WrapT' 2-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: Villain ($100.00 in chips)
Hero: posts small blind $1.00
Villain: posts big blind $2.00
*** HOLE CARDS ***
Hero: calls $1.00
Villain: checks
*** FLOP *** [2c 7d 9h]
Villain: checks
Hero: checks
*** TURN *** [2c 7d 9h] [Js]
Villain: checks
Hero: checks
*** RIVER *** [2c 7d 9h Js] [4s]
Villain: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [As Ks]
Villain: shows [Ad Kd]
Hero collected $2.00 from pot
Villain collected $2.00 from pot
*** SUMMARY ***
Total pot $4.00 | Rake $922337203685477.5807 | Splash fee $0.0002 | Jackpot $922337203685477.5807
Board [2c 7d 9h Js 4s]
";
    assert!(
        matches!(parse_hand_auto(gg_wrap), Err(QuarantineReason::ParseError(_))),
        "GGPoker 2^64 aggregate fee wrap must return ParseError"
    );

    // R8-P1-08: PokerStars duplicate Rake and duplicate Splash fee rejected (tied hands control)
    let ps_dup_clean = "\
PokerStars Hand #88007: Hold'em No Limit ($1.00/$2.00 USD) - 2026/01/01 10:00:00 UTC
Table 'DupFeeT' 2-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: Villain ($100.00 in chips)
Hero: posts small blind $1.00
Villain: posts big blind $2.00
*** HOLE CARDS ***
Hero: calls $1.00
Villain: checks
*** FLOP *** [2c 7d 9h]
Villain: checks
Hero: checks
*** TURN *** [2c 7d 9h] [Js]
Villain: checks
Hero: checks
*** RIVER *** [2c 7d 9h Js] [4s]
Villain: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [As Ks]
Villain: shows [Ad Kd]
Hero collected $1.95 from pot
Villain collected $1.95 from pot
*** SUMMARY ***
Total pot $4.00 | Rake $0.10
Board [2c 7d 9h Js 4s]
";
    canonicalize_and_verify(parse_hand_auto(ps_dup_clean).unwrap(), 908, 1).unwrap();
    let ps_dup_base = ps_dup_clean.replace("Rake $0.10", "Rake $2.00 | Rake $0.10");
    assert!(
        matches!(parse_hand_auto(&ps_dup_base), Err(QuarantineReason::ParseError(_))),
        "PS duplicate Rake must return ParseError"
    );
    let ps_dup_sf = ps_dup_clean.replace("Rake $0.10", "Rake $0.10 | Splash fee $2.00 | Splash fee $0.00");
    assert!(
        matches!(parse_hand_auto(&ps_dup_sf), Err(QuarantineReason::ParseError(_))),
        "PS duplicate Splash fee must return ParseError"
    );
}

#[test]
fn r9_domain1_parser_and_canonicalize_regressions() {
    let mut seq = 9200u64;
    let mut next_uid = || {
        seq += 1;
        seq
    };

    // R9-P1-01: WPN forged body Main pot / bad Side pot rejected, while valid net Total pot + valid Main/Side pot passes
    let wpn_valid = "\
Hand #990101 - Holdem (No Limit) - $1.00/$2.00 - 2026/01/01 10:00:00 UTC
Table 'WpnT' 6-max Seat #1 is the button
Seat 1: Btn ($100.00)
Seat 2: Sb ($20.00)
Seat 3: Bb ($50.00)
Sb posts the small blind $1.00
Bb posts the big blind $2.00
*** HOLE CARDS ***
Dealt to Btn [As Ac]
Btn raises $50.00 to $50.00
Sb calls $19.00 and is all-in
Bb calls $48.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Js]
*** RIVER *** [2c 7d 9h Js] [4s]
*** SHOW DOWN ***
Main pot $58.00 | Rake $2.00
Side pot(1) $59.00 | Rake $1.00
Btn shows [As Ac]
Sb shows [Kh Kd]
Bb shows [Qh Qd]
Btn collected $58.00 from main pot
Btn collected $59.00 from side pot
*** SUMMARY ***
Total pot $117.00 | Main pot $58.00 | Side pot(1) $59.00 | Rake $3.00
Board [2c 7d 9h Js 4s]
";
    canonicalize_and_verify(parse_hand_auto(wpn_valid).expect("valid WPN sidepot"), next_uid(), 1)
        .expect("canonicalize valid WPN sidepot");

    let wpn_forged_body = wpn_valid.replace("Main pot $58.00 | Rake $2.00", "Main pot $99.00 | Rake $2.00");
    assert!(
        parse_hand_auto(&wpn_forged_body).is_err(),
        "WPN forged body Main pot must reject"
    );
    let wpn_bad_side = wpn_valid.replace("Side pot(1) $59.00", "Side pot(2) $59.00");
    assert!(
        matches!(parse_hand_auto(&wpn_bad_side), Err(QuarantineReason::ParseError(_))),
        "WPN non-contiguous Side pot(2) in body must reject"
    );

    // R9-P1-02: PS & GG multi-line summary pot accepted and duplicate Total pot / Rake on separate lines rejected
    let ps_multi = "\
PokerStars Hand #990102: Hold'em No Limit ($1.00/$2.00 USD) - 2026/01/01 10:00:00 UTC
Table 'MultiT' 3-max Seat #1 is the button
Seat 1: Btn ($100.00 in chips)
Seat 2: Sb ($20.00 in chips)
Seat 3: Bb ($50.00 in chips)
Sb: posts small blind $1.00
Bb: posts big blind $2.00
*** HOLE CARDS ***
Btn: raises $48.00 to $50.00
Sb: calls $19.00 and is all-in
Bb: calls $48.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Js]
*** RIVER *** [2c 7d 9h Js] [4s]
*** SHOW DOWN ***
Btn: shows [As Ac]
Sb: shows [Kh Kd]
Bb: shows [Qh Qd]
Btn collected $59.00 from main pot
Btn collected $58.00 from side pot
*** SUMMARY ***
Total pot $120.00
Main pot $59.00
Side pot $58.00
Rake $3.00
Board [2c 7d 9h Js 4s]
";
    canonicalize_and_verify(parse_hand_auto(ps_multi).expect("PS multi-line summary"), next_uid(), 1)
        .expect("canonicalize PS multi-line");
    let ps_multi_dup = ps_multi.replace("Rake $3.00", "Rake $1.50\nRake $1.50");
    assert!(
        matches!(parse_hand_auto(&ps_multi_dup), Err(QuarantineReason::ParseError(_))),
        "PS multi-line duplicate Rake must reject"
    );
    let gg_multi = ps_multi.replace("PokerStars Hand #990102:", "Poker Hand #HD990102:");
    canonicalize_and_verify(parse_hand_auto(&gg_multi).expect("GG multi-line summary"), next_uid(), 1)
        .expect("canonicalize GG multi-line");

    // R9-P1-03: partial side-pot declaration with valid Side(2) collect passes cleanly
    let ps_partial_side2 = "\
PokerStars Hand #990103: Hold'em No Limit ($1.00/$2.00 USD) - 2026/01/01 10:00:00 UTC
Table 'PartS2' 4-max Seat #1 is the button
Seat 1: Btn ($60.00 in chips)
Seat 2: Sb ($20.00 in chips)
Seat 3: Bb ($40.00 in chips)
Seat 4: Co ($60.00 in chips)
Sb: posts small blind $1.00
Bb: posts big blind $2.00
*** HOLE CARDS ***
Co: raises $58.00 to $60.00 and is all-in
Btn: calls $60.00 and is all-in
Sb: calls $19.00 and is all-in
Bb: calls $38.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Js]
*** RIVER *** [2c 7d 9h Js] [4s]
*** SHOW DOWN ***
Btn: shows [As Ac]
Sb: shows [Kh Kd]
Bb: shows [Qh Qd]
Co: shows [Tc Td]
Btn collected $80.00 from main pot
Btn collected $60.00 from side pot 1
Btn collected $40.00 from side pot 2
*** SUMMARY ***
Total pot $180.00 Main pot $80.00 Side pot $60.00 | Rake $0.00
Board [2c 7d 9h Js 4s]
";
    canonicalize_and_verify(
        parse_hand_auto(ps_partial_side2).expect("partial side-pot Side(2) collect"),
        next_uid(),
        1,
    )
    .expect("canonicalize partial Side(2)");

    // R9-P1-06 & R9-P1-08: CoinPoker declined cashout does not mask imbalance; malformed cashout or Jackpot rejected
    let cp_base = "\
CoinPoker Hand #990104: Hold'em No Limit (₮1.00/₮2.00) 2026/01/01 10:00:00 GMT
Table 'CPTest' 2-max Seat #1 is the button
Seat 1: Hero (₮100.00 in chips)
Seat 2: Villain (₮100.00 in chips)
Hero: posts small blind ₮1.00
Villain: posts big blind ₮2.00
*** HOLE CARDS ***
Hero: calls ₮1.00
Villain: checks
*** FLOP *** [2c 7d 9h]
Villain: checks
Hero: checks
*** TURN *** [2c 7d 9h] [Js]
Villain: checks
Hero: checks
*** RIVER *** [2c 7d 9h Js] [4s]
Villain: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [As Ac]
Villain: shows [Ad Kd]
Hero collected ₮4.00 from pot
*** SUMMARY ***
Total pot ₮4.00 | Rake ₮0.00
Board [2c 7d 9h Js 4s]
";
    let cp_declined_imbal = cp_base
        .replace("Hero collected ₮4.00 from pot", "Hero: declined insurance\nHero collected ₮2.00 from pot");
    assert!(
        parse_hand_auto(&cp_declined_imbal).is_err(),
        "CoinPoker declined insurance must not forgive short collect"
    );
    let cp_bad_cashout = cp_base.replace(
        "Hero collected ₮4.00 from pot",
        "Hero cashed out the hand for ₮xyz",
    );
    assert!(
        matches!(parse_hand_auto(&cp_bad_cashout), Err(QuarantineReason::ParseError(_))),
        "CoinPoker malformed cashout amount must fail with ParseError"
    );
    let cp_bad_negrake = "\
CoinPoker Hand #990105: Hold'em No Limit (₮1.00/₮2.00) 2026/01/01 10:00:00 GMT
Table 'CPNeg' 2-max Seat #1 is the button
Seat 1: Hero (₮100.00 in chips)
Seat 2: Villain (₮100.00 in chips)
Hero: posts small blind ₮1.00
Villain: posts big blind ₮2.00
*** HOLE CARDS ***
Hero: raises ₮78.00 to ₮80.00
Villain: calls ₮78.00
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Js]
*** RIVER *** [2c 7d 9h Js] [4s]
*** SHOW DOWN ***
Hero: shows [As Ac]
Villain: shows [Kd Kc]
Hero collected ₮186.00 from pot
*** SUMMARY ***
Total pot ₮190.00 | Rake ₮-26.00 | Jackpot ₮xyz
Board [2c 7d 9h Js 4s]
";
    assert!(
        matches!(parse_hand_auto(cp_bad_negrake), Err(QuarantineReason::ParseError(_))),
        "CoinPoker negative rake must NOT clear malformed Jackpot error"
    );

    // R9-P1-07 & R9-P1-09: negative imbalance rejected + 888/PS monetary sum overflow rejected cleanly
    let ps_ovf = ps_multi
        .replace("Btn collected $59.00 from main pot", "Btn collected $922337203685477.5807 from main pot\nBtn collected $922337203685477.5807 from main pot");
    assert!(
        matches!(parse_hand_auto(&ps_ovf), Err(QuarantineReason::ParseError(_))),
        "PokerStars collect overflow must return ParseError without panic"
    );
    let h888_ovf = "\
#Game No : 990106
***** 888poker Hand History for Game 990106 *****
$1/$2 Blinds No Limit Holdem - *** 01 01 2026 10:00:00
Table T888 2 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Hero ( $100 )
Seat 2: Villain ( $100 )
Hero posts small blind [$1]
Villain posts big blind [$2]
** Dealing down cards **
Hero calls [$1]
Villain checks
** Dealing flop ** [ 2c, 7d, 9h ]
Villain checks
Hero checks
** Dealing turn ** [ Js ]
Villain checks
Hero checks
** Dealing river ** [ 4s ]
Villain checks
Hero checks
** Summary **
Hero shows [ As, Ac ]
Villain shows [ Ad, Kd ]
Hero collected [ $922337203685477.5807 ]
Hero collected [ $922337203685477.5807 ]
";
    assert!(
        matches!(parse_hand_auto(h888_ovf), Err(QuarantineReason::ParseError(_))),
        "888poker collect overflow must return ParseError without panic"
    );
    // Single-board negative imbalance rejected in canonicalize_and_verify
    let ps_neg_imb = "\
PokerStars Hand #990107: Hold'em No Limit ($1.00/$2.00 USD) - 2026/01/01 10:00:00 UTC
Table 'NegImb' 2-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: Villain ($100.00 in chips)
Hero: posts small blind $1.00
Villain: posts big blind $2.00
*** HOLE CARDS ***
Hero: calls $1.00
Villain: checks
*** FLOP *** [2c 7d 9h]
Villain: checks
Hero: checks
*** TURN *** [2c 7d 9h] [Js]
Villain: checks
Hero: checks
*** RIVER *** [2c 7d 9h Js] [4s]
Villain: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [As Ac]
Villain: shows [Kd Kc]
Hero collected $2.00 from pot
*** SUMMARY ***
Total pot $4.00 | Rake $0.00
Board [2c 7d 9h Js 4s]
";
    assert!(
        parse_hand_auto(ps_neg_imb)
            .and_then(|p| canonicalize_and_verify(p, next_uid(), 1))
            .is_err(),
        "negative uncollected imbalance must fail validation/canonicalization"
    );
    let _ = Currency::Usd;
}

#[test]
fn r10_domain1_parser_and_canonicalize_regressions() {
    let mut seq = 9500u64;
    let mut next_uid = || {
        seq += 1;
        seq
    };
    let assert_rejects = |raw_txt: &str, uid: u64, msg: &str| {
        let res = parse_hand_auto(raw_txt).and_then(|p| canonicalize_and_verify(p, uid, 1));
        assert!(res.is_err(), "expected rejection for `{msg}`, got Ok");
    };

    // R10-P1-01 & R10-P1-02 & R10-P1-03 (WPN):
    let wpn_hu = "\
Hand #100101 - Holdem (No Limit) - $1.00/$2.00 - 2026/05/01 12:00:00 UTC
Table 'WpnR10' 2-max Seat #1 is the button
Seat 1: CashHero ($30.00)
Seat 2: CashVil ($30.00)
CashHero posts the small blind $1.00
CashVil posts the big blind $2.00
*** HOLE CARDS ***
Dealt to CashHero [As Ac]
CashHero raises $29.00 to $30.00 and is all-in
CashVil calls $28.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Js]
*** RIVER *** [2c 7d 9h Js] [4s]
Main pot $57.00 | Rake $3.00
*** SHOW DOWN ***
CashHero shows [As Ac]
CashVil shows [Kh Kd]
CashHero collected $57.00 from pot
*** SUMMARY ***
Total pot $57.00 | Rake $3.00
Board [2c 7d 9h Js 4s]
";
    canonicalize_and_verify(parse_hand_auto(wpn_hu).expect("valid WPN HU"), next_uid(), 1)
        .expect("canonicalize valid WPN HU");

    assert_rejects(
        &wpn_hu.replace(
            "Main pot $57.00 | Rake $3.00",
            "Main pot $56.00 | Side pot $1.00 | Rake $3.00",
        ),
        next_uid(),
        "WPN HU spurious Side pot $1.00",
    );
    assert_rejects(
        &wpn_hu.replace("Main pot $57.00 | Rake $3.00", "Main pot $60.00 | Rake $820.00"),
        next_uid(),
        "WPN HU impossible $820.00 snapshot rake",
    );
    assert_rejects(
        &wpn_hu.replace("Total pot $57.00 | Rake $3.00", "Total pot $57.00 | Rake $820.00"),
        next_uid(),
        "WPN HU contradictory $820.00 summary rake",
    );
    assert_rejects(
        &wpn_hu.replace("*** SHOW DOWN ***", "Rake $xyz\n*** SHOW DOWN ***"),
        next_uid(),
        "WPN standalone Rake $xyz in body",
    );

    // R10-P1-02: gross WPN explicit `main pot` collect accepted cleanly alongside untagged `pot`
    let wpn_gross_main = wpn_hu
        .replace("CashHero collected $57.00 from pot", "CashHero collected $60.00 from main pot")
        .replace("Total pot $57.00 | Rake $3.00", "Total pot $60.00 | Rake $3.00");
    canonicalize_and_verify(
        parse_hand_auto(&wpn_gross_main).expect("WPN gross explicit main pot parse"),
        next_uid(),
        1,
    )
    .expect("R10-P1-02: WPN gross explicit main pot canonicalize");

    // R10-P1-03: WPN multiline summary Main pot accepted cleanly
    let wpn_multi_sum = wpn_hu.replace(
        "Total pot $57.00 | Rake $3.00",
        "Total pot $57.00 | Rake $3.00\nMain pot $57.00",
    );
    canonicalize_and_verify(
        parse_hand_auto(&wpn_multi_sum).expect("WPN valid multiline Main pot parse"),
        next_uid(),
        1,
    )
    .expect("R10-P1-03: WPN multiline Main pot canonicalize");

    // R10-P1-03: pipe-prefixed multiline contradictory pots across PS, converted WPN, ClubGG, iPoker,
    // plus GG tab/duplicate Jackpot.
    let ps_base_multi = "\
PokerStars Hand #100102: Hold'em No Limit ($1.00/$2.00 USD) - 2026/05/01 12:00:00 UTC
Table '__TBL__' 2-max Seat #1 is the button
Seat 1: A ($100.00 in chips)
Seat 2: B ($100.00 in chips)
A: posts small blind $1.00
B: posts big blind $2.00
*** HOLE CARDS ***
A: raises $4.00 to $6.00
B: calls $4.00
*** FLOP *** [2c 7d 9h]
B: checks
A: checks
*** TURN *** [2c 7d 9h] [Js]
B: checks
A: checks
*** RIVER *** [2c 7d 9h Js] [4s]
B: checks
A: checks
*** SHOW DOWN ***
A: shows [As Ac]
B: shows [Kh Kd]
A collected $11.50 from pot
*** SUMMARY ***
Total pot $12.00 | Rake $0.50
| Main pot $4.05. Side pot $2.85.
Board [2c 7d 9h Js 4s]
";
    for tbl in ["PsR10", "WPN_R10", "CGG_R10", "IP_R10"] {
        assert_rejects(
            &ps_base_multi.replace("__TBL__", tbl),
            next_uid(),
            &format!("pipe-prefixed contradictory pots in `{tbl}`"),
        );
    }
    let gg_tab_dup_jp = ps_base_multi
        .replace("PokerStars Hand #100102:", "Poker Hand #HD100102:")
        .replace(
            "Total pot $12.00 | Rake $0.50\n| Main pot $4.05. Side pot $2.85.",
            "Total pot $12.00 | Rake $0.00\tJackpot $2.00",
        );
    assert_rejects(&gg_tab_dup_jp, next_uid(), "GG tab-separated inline Jackpot");
    assert_rejects(
        &gg_tab_dup_jp.replace(
            "Rake $0.00\tJackpot $2.00",
            "Rake $0.50 | Jackpot $0.00\n| Jackpot $2.00",
        ),
        next_uid(),
        "GG pipe duplicate Jackpot line",
    );

    // R10-P1-03 & R10-P1-05 (888): repaired with explicit postflop actions so baseline passes!
    let h888_clean = "\
#Game No : 100103
***** 888poker Hand History for Game 100103 *****
$1/$2 Blinds No Limit Holdem - *** 01 05 2026 12:00:00
Table T888R10 2 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: A888 ( $100 )
Seat 2: B888 ( $100 )
A888 posts small blind [$1]
B888 posts big blind [$2]
** Dealing down cards **
A888 raises [$11.01]
B888 calls [$10.01]
** Dealing flop ** [ 2c, 7d, 9h ]
B888 checks
A888 checks
** Dealing turn ** [ Js ]
B888 checks
A888 checks
** Dealing river ** [ 4s ]
B888 checks
A888 checks
** Summary **
Total pot $24.02 | Rake $0
A888 shows [ As, Ac ]
B888 shows [ Kh, Kd ]
A888 collected [ $24.02 ]
";
    canonicalize_and_verify(parse_hand_auto(h888_clean).expect("valid 888 baseline parse"), next_uid(), 1)
        .expect("R11-P1-03 valid 888 baseline must canonicalize");
    canonicalize_and_verify(
        parse_hand_auto(&h888_clean.replace("B888", "Rake")).expect("player named Rake 888 parse"),
        next_uid(),
        1,
    )
    .expect("R11-P1-03 player literally named Rake in 888 must pass");
    assert!(matches!(
        parse_hand_auto(&h888_clean.replace("Total pot $24.02 | Rake $0", "Total pot $24.02 Rake $9.00"))
            .and_then(|r| canonicalize_and_verify(r, next_uid(), 1)),
        Err(pd_model::QuarantineReason::ParseError(ref msg)) if msg.contains("mismatches summary")
    ), "888 unpiped inline Rake must fail with summary mismatch");
    assert!(matches!(
        parse_hand_auto(&h888_clean.replace("Total pot $24.02 | Rake $0", "Total pot $24.02 | Rake $9.00"))
            .and_then(|r| canonicalize_and_verify(r, next_uid(), 1)),
        Err(pd_model::QuarantineReason::ParseError(ref msg)) if msg.contains("mismatches summary")
    ), "888 piped mismatched Rake must fail with summary mismatch");
    assert!(matches!(
        parse_hand_auto(&h888_clean.replace("Total pot $24.02 | Rake $0", "Total pot $24.02 | Rake\t$9.00"))
            .and_then(|r| canonicalize_and_verify(r, next_uid(), 1)),
        Err(pd_model::QuarantineReason::ParseError(ref msg)) if msg.contains("mismatches summary")
    ), "888 tabbed mismatched Rake must fail with summary mismatch");
    assert!(matches!(
        parse_hand_auto(&h888_clean.replace("Total pot $24.02 | Rake $0", "Total pot $24.02 Rake"))
            .and_then(|r| canonicalize_and_verify(r, next_uid(), 1)),
        Err(pd_model::QuarantineReason::ParseError(ref msg)) if !msg.contains("mismatches summary")
    ), "888 trailing bare Rake must fail with strict ParseError");

    // R10-P1-03 & R10-P1-05 (HM3 iPoker):
    let hm3_clean = "\
GAME #100104 Version:25.1.1.9 Uncalled:Y Texas Hold'em NL €2/€4 2026/05/01 12:00:00
Table 'IpHm3R10'
Seat 1: IpA (€100.00 in chips) DEALER
Seat 2: IpB (€100.00 in chips)
*** HOLE CARDS ***
IpA: Post SB €2.00
IpB: Post BB €4.00
IpA: Call €2.00
IpB: Check
*** FLOP *** [2c 7d 9h]
IpB: Check
IpA: Check
*** TURN *** [Js]
IpB: Check
IpA: Check
*** RIVER *** [4s]
IpB: Check
IpA: Check
*** SUMMARY ***
Total pot €8.00 | Rake €0.00
IpA: wins €8.00
";
    canonicalize_and_verify(parse_hand_auto(hm3_clean).expect("valid HM3 iPoker"), next_uid(), 1)
        .expect("canonicalize valid HM3 iPoker");
    assert_rejects(
        &hm3_clean.replace("Total pot €8.00", "Total pot €19.00"),
        next_uid(),
        "HM3 iPoker bogus Total pot",
    );
    assert_rejects(
        &hm3_clean.replace("Total pot €8.00 | Rake €0.00", "Total pot €8.00\nRake €9.00"),
        next_uid(),
        "HM3 iPoker bogus multiline Rake",
    );

    // R10-P1-04: Native iPoker XML malformed & duplicate <rake> + overflow win=
    let ip_xml_ok = r#"<game gamecode="11174811552">
  <general>
   <startdate>2024-12-30 22:46:52</startdate>
   <rake>€0.02</rake>
   <players>
    <player win="€0.38" seat="3" name="P1" rakeamount="€0.02" chips="€10" bet="€0.20" dealer="0"/>
    <player win="€0" seat="8" name="P2" chips="€10" bet="€0.20" dealer="1"/>
   </players>
  </general>
  <round no="0"><action no="1" player="P2" sum="€0.05" type="1"/><action no="2" player="P1" sum="€0.10" type="2"/></round>
  <round no="1"><action no="3" player="P2" sum="€0.20" type="23"/><action no="4" player="P1" sum="€0.10" type="3"/></round>
  <round no="2"><cards type="Flop">C2 D7 H9</cards><action no="5" player="P1" sum="0" type="4"/><action no="6" player="P2" sum="0" type="4"/></round>
  <round no="3"><cards type="Turn">CJ</cards><action no="7" player="P1" sum="0" type="4"/><action no="8" player="P2" sum="0" type="4"/></round>
  <round no="4"><cards type="River">S4</cards><action no="9" player="P1" sum="0" type="4"/><action no="10" player="P2" sum="0" type="4"/></round>
</game>"#;
    canonicalize_and_verify(parse_hand_auto(ip_xml_ok).expect("valid XML rake"), next_uid(), 1)
        .expect("canonicalize valid XML rake");
    assert_rejects(&ip_xml_ok.replace("<rake>€0.02</rake>", "<rake>xyz</rake>"), next_uid(), "XML malformed <rake>xyz</rake>");
    assert_rejects(&ip_xml_ok.replace("<rake>€0.02</rake>", "<rake>€0.40</rake><rake>€0.02</rake>"), next_uid(), "XML duplicate <rake>");
    assert_rejects(&ip_xml_ok.replace("win=\"€0.38\"", "win=\"€922337203685477.5808\""), next_uid(), "XML overflow win=");

    // R10-P1-05: Individual 2^63-unit collected/wins tokens must fail closed across all 7 paths!
    let ps_2p63 = ps_base_multi
        .replace("__TBL__", "OvT")
        .replace("\n| Main pot $4.05. Side pot $2.85.", "")
        .replace(
            "A collected $11.50 from pot",
            "A collected $922337203685477.5808 from main pot\nA collected $11.50 from pot",
        );
    assert_rejects(&ps_2p63, next_uid(), "PS 2^63 collect overflow");
    assert_rejects(&ps_2p63.replace("PokerStars Hand #100102:", "Poker Hand #HD100102:"), next_uid(), "GG 2^63 collect overflow");
    assert_rejects(
        &ps_2p63
            .replace("PokerStars Hand #100102: Hold'em No Limit ($1.00/$2.00 USD) - 2026/05/01 12:00:00 UTC", "CoinPoker Hand #100102: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT")
            .replace("$", "₮"),
        next_uid(),
        "CoinPoker 2^63 collect overflow",
    );
    assert_rejects(
        &wpn_hu.replace(
            "CashHero collected $57.00 from pot",
            "CashHero collected $922337203685477.5808 from main pot\nCashHero collected $57.00 from pot",
        ),
        next_uid(),
        "Native WPN 2^63 collect overflow",
    );
    assert_rejects(&ps_2p63.replace("Table 'OvT'", "Table 'WPN_OvT'"), next_uid(), "Converted WPN 2^63 collect overflow");
    assert_rejects(
        &h888_clean.replace(
            "A888 collected [ $24.02 ]",
            "A888 collected [ $922337203685477.5808 ]\nA888 collected [ $24.02 ]",
        ),
        next_uid(),
        "888 2^63 collect overflow",
    );
    assert_rejects(
        &hm3_clean.replace(
            "IpA: wins €8.00",
            "IpA: wins €922337203685477.5808\nIpA: wins €8.00",
        ),
        next_uid(),
        "HM3 iPoker 2^63 wins overflow",
    );

    // R10-P1-06 & R10-P1-07: Non-executed cashouts, malformed cashout fees, and impossible payouts/fees
    let cp_deficit = "\
CoinPoker Hand #100105: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT
Table 'CashoutR10' 2-max Seat #1 is the button
Seat 1: CpOutA (₮100.00 in chips)
Seat 2: CpOutB (₮100.00 in chips)
CpOutA: posts small blind ₮1.00
CpOutB: posts big blind ₮2.00
*** HOLE CARDS ***
CpOutA: raises ₮99.00 to ₮100.00 and is all-in
CpOutB: calls ₮98.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Js]
*** RIVER *** [2c 7d 9h Js] [4s]
*** SHOW DOWN ***
CpOutA: shows [As Ac]
CpOutB: shows [Kh Kd]
__CASHOUT_LINE__
CpOutA collected ₮100.00 from pot
*** SUMMARY ***
Total pot ₮200.00 | Rake ₮5.00
Board [2c 7d 9h Js 4s]
";
    // R10-P1-06 cases
    assert_rejects(&cp_deficit.replace("__CASHOUT_LINE__", "Insurance quote ₮1.00"), next_uid(), "CoinPoker Insurance quote");
    assert_rejects(&cp_deficit.replace("__CASHOUT_LINE__", "Insurance offer ₮95.00"), next_uid(), "CoinPoker Insurance offer");
    assert_rejects(&cp_deficit.replace("__CASHOUT_LINE__", "CpOutB: insurance ₮1.00 fee xyz"), next_uid(), "CoinPoker insurance fee xyz");
    let gg_deficit = cp_deficit
        .replace("CoinPoker Hand #100105: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT", "Poker Hand #HD100105: Hold'em No Limit ($1.00/$2.00) - 2026/05/01 12:00:00")
        .replace("₮", "$");
    assert_rejects(&gg_deficit.replace("__CASHOUT_LINE__", "CpOutB: insurance declined"), next_uid(), "GG insurance declined");
    let ps_deficit = cp_deficit
        .replace("CoinPoker Hand #100105: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT", "PokerStars Hand #100105: Hold'em No Limit ($1.00/$2.00 USD) - 2026/05/01 12:00:00 UTC")
        .replace("₮", "$");
    assert_rejects(&ps_deficit.replace("__CASHOUT_LINE__", "CpOutB cashed out the hand for $xyz"), next_uid(), "PS cashed out $xyz");

    // R10-P1-07 cases: all 6 impossible payout/fee combinations across CoinPoker, GG, PS
    for (room_lbl, tpl, cur) in [
        ("CoinPoker", cp_deficit, "₮"),
        ("GGPoker", gg_deficit.as_str(), "$"),
        ("PokerStars", ps_deficit.as_str(), "$"),
    ] {
        assert_rejects(
            &tpl.replace(
                "__CASHOUT_LINE__",
                &format!("CpOutB cashed out the hand for {cur}9500.00 | Cash Out Fee {cur}0.10"),
            ),
            next_uid(),
            &format!("{room_lbl} impossible payout 9500"),
        );
        assert_rejects(
            &tpl.replace(
                "__CASHOUT_LINE__",
                &format!("CpOutB cashed out the hand for {cur}1.00 | Cash Out Fee {cur}9999.00"),
            ),
            next_uid(),
            &format!("{room_lbl} impossible fee 9999"),
        );
    }
}

#[test]
fn r11_domain1_parser_and_canonicalize_regressions() {
    use pd_model::{canonicalize_and_verify, QuarantineReason};

    let mut uid = 110_000u64;
    let mut next_uid = || {
        uid += 1;
        uid
    };
    let run_hand = |txt: &str, u: u64| {
        parse_hand_auto(txt).and_then(|r| canonicalize_and_verify(r, u, 1))
    };

    // R11-P1-01 & R11-P1-03: Native WPN whitespace/case/pipe body & summary rake variants
    let wpn_hu = "\
Game Hand #100201 - Tournament #88201 - Holdem(No Limit) - Level 1 (0.50/1.00) - 2026/05/01 12:00:00 UTC
Table 'WpnR11' 2-max Seat #1 is the button
Seat 1: CashHero ($100.00)
Seat 2: CashVil ($100.00)
CashHero posts the small blind $0.50
CashVil posts the big blind $1.00
*** HOLE CARDS ***
Dealt to CashHero [As Ac]
CashHero raises $29.50 to $30.00 and is all-in
CashVil calls $29.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Js]
*** RIVER *** [2c 7d 9h Js] [4s]
Main pot $57.00 | Rake $3.00
*** SHOW DOWN ***
CashHero shows [As Ac] (a pair of Aces)
CashVil shows [Kh Kd] (a pair of Kings)
CashHero collected $57.00 from pot
*** SUMMARY ***
Total pot $57.00 | Rake $3.00
Board [2c 7d 9h Js 4s]
Seat 1: CashHero (button) (small blind) showed [As Ac] and won ($57.00)
Seat 2: CashVil (big blind) showed [Kh Kd] and lost
";
    run_hand(wpn_hu, next_uid()).expect("R11 WPN HU clean baseline");
    for (label, body_decl) in [
        ("WPN tab Main pot", "Main pot\t$820.00 | Rake $3.00"),
        ("WPN multi-space Main pot", "Main  pot $820.00 | Rake $3.00"),
        ("WPN lowercase main pot", "main pot $820.00 | Rake $3.00"),
        ("WPN pipe-prefixed Main pot", "| Main pot $820.00 | Rake $3.00"),
        ("WPN pipe-prefixed Side pot-1", "| Side pot-1 $4.00"),
    ] {
        let mut h = wpn_hu.replace("Main pot $57.00 | Rake $3.00", body_decl);
        if body_decl.contains("Side pot") {
            h = h.replace(
                "| Side pot-1 $4.00",
                "Main pot $57.00 | Rake $3.00\n| Side pot-1 $4.00",
            );
        }
        assert!(
            matches!(run_hand(&h, next_uid()), Err(QuarantineReason::ChipImbalance { .. })),
            "{label} must fail with ChipImbalance"
        );
    }
    assert!(
        matches!(
            run_hand(
                &wpn_hu.replace("*** SHOW DOWN ***", "Rake\t$xyz\n*** SHOW DOWN ***"),
                next_uid()
            ),
            Err(QuarantineReason::ParseError(_))
        ),
        "R11-P1-01: WPN tabbed Rake $xyz in body must fail with ParseError"
    );
    for (label, sum_decl) in [
        ("WPN Summary tabbed Rake", "Total pot $57.00 | Rake\t$820.00"),
        ("WPN Summary unpiped Rake", "Total pot $57.00 Rake $820.00"),
        ("WPN Summary multiline tabbed Rake", "Total pot $57.00\nRake\t$820.00"),
    ] {
        assert!(
            matches!(
                run_hand(&wpn_hu.replace("Total pot $57.00 | Rake $3.00", sum_decl), next_uid()),
                Err(QuarantineReason::ChipImbalance { .. })
            ),
            "{label} must fail with ChipImbalance"
        );
    }

    // R11-P1-02: 3-way all-in WPN gross ($30/$30/$10, rake $3.50, net $28.50/$38.00) with mixed tagged+untagged collects
    let wpn_3way_tpl = "\
Hand #100202 - Holdem (No Limit) - $1/$2 - 2026/05/01 12:00:00 UTC
Table 'WpnMix3' 6-max Seat #1 is the button
Seat 1: Wp1 ($10.00)
Seat 2: Wp2 ($30.00)
Seat 3: Wp3 ($30.00)
Wp2 posts the small blind $1.00
Wp3 posts the big blind $2.00
*** HOLE CARDS ***
Wp1 raises $8.00 to $10.00 and is all-in
Wp2 raises $29.00 to $30.00 and is all-in
Wp3 calls $28.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Js]
*** RIVER *** [2c 7d 9h Js] [4s]
Main pot $28.50 | Side pot-1 $38.00 | Rake $3.50
*** SHOW DOWN ***
Wp1 shows [Qh Qd] (a pair of Queens)
Wp2 shows [Kh Kc] (a pair of Kings)
Wp3 shows [As Ac] (a pair of Aces)
__COLS__
*** SUMMARY ***
Total pot $70.00 | Main pot $28.50 | Rake $3.50
Board [2c 7d 9h Js 4s]
";
    for (label, cols, sum_line) in [
        (
            "R11-P1-02 mixed main+untagged (main-only decl)",
            "Wp3 collected $30.00 from main pot\nWp3 collected $40.00 from pot",
            "Total pot $70.00 | Main pot $28.50 | Rake $3.50",
        ),
        (
            "R11-P1-02 mixed untagged+side1 (main-only decl)",
            "Wp3 collected $30.00 from pot\nWp3 collected $40.00 from side pot-1",
            "Total pot $70.00 | Main pot $28.50 | Rake $3.50",
        ),
        (
            "R11-P1-02 mixed main+untagged (full net decl)",
            "Wp3 collected $30.00 from main pot\nWp3 collected $40.00 from pot",
            "Total pot $70.00 | Main pot $28.50 | Side pot-1 $38.00 | Rake $3.50",
        ),
        (
            "R11-P1-02 mixed untagged+side1 (full net decl)",
            "Wp3 collected $30.00 from pot\nWp3 collected $40.00 from side pot-1",
            "Total pot $70.00 | Main pot $28.50 | Side pot-1 $38.00 | Rake $3.50",
        ),
    ] {
        let h = wpn_3way_tpl
            .replace("__COLS__", cols)
            .replace("Total pot $70.00 | Main pot $28.50 | Rake $3.50", sum_line);
        let c = run_hand(&h, next_uid()).unwrap_or_else(|e| panic!("{label} failed: {e:?}"));
        assert_eq!(c.accounting.rake_units, 35_000, "{label} rake");
        assert_eq!(c.players[2].total_collected, 665_000, "{label} net collected");
    }

    // R11-P1-04: Native iPoker XML nested element, rakeamount, duplicate attrs, negative win
    let ip_xml_ok = r#"<game gamecode="11174811552">
  <general>
   <startdate>2024-12-30 22:46:52</startdate>
   <rake>€0.02</rake>
   <players>
    <player win="€0.38" seat="3" name="P1" rakeamount="€0.02" chips="€10" bet="€0.20" dealer="0"/>
    <player win="€0" seat="8" name="P2" chips="€10" bet="€0.20" dealer="1"/>
   </players>
  </general>
  <round no="0"><action no="1" player="P2" sum="€0.05" type="1"/><action no="2" player="P1" sum="€0.10" type="2"/></round>
  <round no="1"><action no="3" player="P2" sum="€0.20" type="23"/><action no="4" player="P1" sum="€0.10" type="3"/></round>
  <round no="2"><cards type="Flop">C2 D7 H9</cards><action no="5" player="P1" sum="0" type="4"/><action no="6" player="P2" sum="0" type="4"/></round>
  <round no="3"><cards type="Turn">CJ</cards><action no="7" player="P1" sum="0" type="4"/><action no="8" player="P2" sum="0" type="4"/></round>
  <round no="4"><cards type="River">S4</cards><action no="9" player="P1" sum="0" type="4"/><action no="10" player="P2" sum="0" type="4"/></round>
</game>"#;
    for (label, mut_xml) in [
        (
            "nested <rake><amount>xyz</amount></rake>",
            ip_xml_ok.replace("<rake>€0.02</rake>", "<rake><amount>xyz</amount></rake>"),
        ),
        (
            "malformed rakeamount=\"xyz\"",
            ip_xml_ok.replace("rakeamount=\"€0.02\"", "rakeamount=\"xyz\""),
        ),
        (
            "overflow rakeamount",
            ip_xml_ok.replace("rakeamount=\"€0.02\"", "rakeamount=\"€922337203685477.5808\""),
        ),
        (
            "duplicate win attribute",
            ip_xml_ok.replace("win=\"€0\"", "win=\"€0\" win=\"€900\""),
        ),
        (
            "negative win=\"€-100\"",
            ip_xml_ok.replace("win=\"€0\"", "win=\"€-100\""),
        ),
    ] {
        assert!(
            matches!(run_hand(&mut_xml, next_uid()), Err(QuarantineReason::ParseError(_))),
            "R11-P1-04 XML {label} must fail with ParseError"
        );
    }

    // R11-P1-05: Tab-delimited collected & fallible summary-only winnings (WPN & CoinPoker)
    let ps_clean = "\
PokerStars Hand #100203: Hold'em No Limit ($1.00/$2.00 USD) - 2026/05/01 12:00:00 UTC
Table 'R11Col' 2-max Seat #1 is the button
Seat 1: A ($100.00 in chips)
Seat 2: B ($100.00 in chips)
A: posts small blind $1.00
B: posts big blind $2.00
*** HOLE CARDS ***
A: raises $4.00 to $6.00
B: calls $4.00
*** FLOP *** [2c 7d 9h]
B: checks
A: checks
*** TURN *** [2c 7d 9h] [Js]
B: checks
A: checks
*** RIVER *** [2c 7d 9h Js] [4s]
B: checks
A: checks
*** SHOW DOWN ***
A: shows [As Ac]
B: shows [Kh Kd]
A collected $11.50 from pot
*** SUMMARY ***
Total pot $12.00 | Rake $0.50
Board [2c 7d 9h Js 4s]
";
    assert!(matches!(
        run_hand(
            &ps_clean.replace(
                "A collected $11.50 from pot",
                "A collected\t$922337203685477.5808 from main pot\nA collected $11.50 from pot"
            ),
            next_uid()
        ),
        Err(QuarantineReason::ParseError(_))
    ));
    assert!(matches!(
        run_hand(
            &ps_clean
                .replace("PokerStars Hand #100203:", "Poker Hand #HD100203:")
                .replace(
                    "A collected $11.50 from pot",
                    "A collected\t$922337203685477.5808 from main pot\nA collected $11.50 from pot"
                ),
            next_uid()
        ),
        Err(QuarantineReason::ParseError(_))
    ));
    assert!(matches!(
        run_hand(
            &wpn_hu.replace(
                "CashHero collected $57.00 from pot",
                "CashHero collected\t$922337203685477.5808 from main pot\nCashHero collected $57.00 from pot"
            ),
            next_uid()
        ),
        Err(QuarantineReason::ParseError(_))
    ));
    let wpn_summary_only = wpn_hu.replace("CashHero collected $57.00 from pot\n", "");
    run_hand(&wpn_summary_only, next_uid()).expect("WPN summary-only baseline must pass");
    assert!(matches!(
        run_hand(
            &wpn_summary_only.replace(
                "Seat 2: CashVil (big blind) showed [Kh Kd] and lost",
                "Seat 2: CashVil (big blind) showed [Kh Kd] and won $922337203685477.5808"
            ),
            next_uid()
        ),
        Err(QuarantineReason::ParseError(_))
    ));
    assert!(matches!(
        run_hand(
            &wpn_summary_only.replace(
                "Seat 2: CashVil (big blind) showed [Kh Kd] and lost",
                "Seat 2: CashVil (big blind) showed [Kh Kd] and won $xyz"
            ),
            next_uid()
        ),
        Err(QuarantineReason::ParseError(_))
    ));

    let cp_summary_only = "\
CoinPoker Hand #100204: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT
Table 'R11CpSum' 2-max Seat #1 is the button
Seat 1: CpA (₮100.00 in chips)
Seat 2: CpB (₮100.00 in chips)
CpA: posts small blind ₮1.00
CpB: posts big blind ₮2.00
*** HOLE CARDS ***
CpA: raises ₮4.00 to ₮6.00
CpB: calls ₮4.00
*** FLOP *** [2c 7d 9h]
CpB: checks
CpA: checks
*** TURN *** [2c 7d 9h] [Js]
CpB: checks
CpA: checks
*** RIVER *** [2c 7d 9h Js] [4s]
CpB: checks
CpA: checks
*** SHOW DOWN ***
CpA: shows [As Ac]
CpB: shows [Kh Kd]
*** SUMMARY ***
Total pot ₮12.00 | Rake ₮0.50
Board [2c 7d 9h Js 4s]
Seat 1: CpA showed [As Ac] and won (₮11.50)
Seat 2: CpB showed [Kh Kd] and lost
";
    run_hand(cp_summary_only, next_uid()).expect("CoinPoker summary-only baseline must pass");
    assert!(matches!(
        run_hand(
            &cp_summary_only.replace(
                "Seat 2: CpB showed [Kh Kd] and lost",
                "Seat 2: CpB showed [Kh Kd] and won (₮922337203685477.5808)"
            ),
            next_uid()
        ),
        Err(QuarantineReason::ParseError(_))
    ));
    assert!(matches!(
        run_hand(
            &cp_summary_only.replace(
                "Seat 2: CpB showed [Kh Kd] and lost",
                "Seat 2: CpB showed [Kh Kd] and won (₮xyz)"
            ),
            next_uid()
        ),
        Err(QuarantineReason::ParseError(_))
    ));

    // R11-P1-06 & R11-P1-07: Non-executed insurance, Receives Cashout / colon fees, generic bounds across CP/GG/PS + converted WPN
    let cp_def = "\
CoinPoker Hand #100205: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT
Table 'R11Cash' 2-max Seat #1 is the button
Seat 1: CpOutA (₮100.00 in chips)
Seat 2: CpOutB (₮100.00 in chips)
CpOutA: posts small blind ₮1.00
CpOutB: posts big blind ₮2.00
*** HOLE CARDS ***
CpOutA: raises ₮99.00 to ₮100.00 and is all-in
CpOutB: calls ₮98.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Js]
*** RIVER *** [2c 7d 9h Js] [4s]
*** SHOW DOWN ***
CpOutA: shows [As Ac]
CpOutB: shows [Kh Kd]
__CO__
CpOutA collected ₮100.00 from pot
*** SUMMARY ***
Total pot ₮200.00 | Rake ₮5.00
Board [2c 7d 9h Js 4s]
";
    let gg_def = cp_def
        .replace(
            "CoinPoker Hand #100205: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT",
            "Poker Hand #HD100205: Hold'em No Limit ($1.00/$2.00) - 2026/05/01 12:00:00",
        )
        .replace("₮", "$");
    let ps_def = cp_def
        .replace(
            "CoinPoker Hand #100205: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT",
            "PokerStars Hand #100205: Hold'em No Limit ($1.00/$2.00 USD) - 2026/05/01 12:00:00 UTC",
        )
        .replace("₮", "$");
    for (room, tpl, cur) in [
        ("CoinPoker", cp_def, "₮"),
        ("GGPoker", gg_def.as_str(), "$"),
        ("PokerStars", ps_def.as_str(), "$"),
    ] {
        for bad_line in [
            format!("Insurance pending {cur}1.00"),
            format!("Insurance expired {cur}1.00"),
            format!("Insurance not purchased {cur}1.00"),
            format!("CpOutB: insurance not accepted {cur}1.00"),
            format!("CpOutB: Receives Cashout ({cur}1.00) fee xyz"),
            format!("CpOutB: cashed out the hand for {cur}1.00 fee: xyz"),
            format!("CpOutB: insurance {cur}9500.00 fee {cur}0.10"),
            format!("CpOutB: insurance {cur}1.00 fee {cur}9999.00"),
            format!("EV Cashout {cur}9500.00"),
            format!("cashout {cur}9500.00"),
            format!("CpOutB: Receives Cashout ({cur}1.00) fee {cur}9999.00"),
            format!("CpOutB: cashed out the hand for {cur}1.00 | Cash Out Fee: {cur}9999.00"),
        ] {
            assert!(
                run_hand(&tpl.replace("__CO__", &bad_line), next_uid()).is_err(),
                "{room}: `{bad_line}` must reject"
            );
        }
    }
    let wpn_conv_def = ps_def.replace("Table 'R11Cash'", "Table 'WPN_R11Cash'");
    assert!(run_hand(
        &wpn_conv_def.replace("__CO__", "CpOutB cashed out the hand for $95.00 | Cash Out Fee: $9999.00"),
        next_uid()
    )
    .is_err());
    assert!(matches!(
        run_hand(
            &wpn_conv_def.replace("__CO__", "CpOutB cashed out the hand for $95.00 | fee: xyz"),
            next_uid()
        ),
        Err(QuarantineReason::ParseError(_))
    ));
    // Valid GG `Pays Cashout Risk` control (full pot collected by winner must not double-count Risk as CashOut!)
    let gg_risk_ok = gg_def
        .replace("__CO__", "CpOutA: Pays Cashout Risk ($95.00)")
        .replace("CpOutA collected $100.00 from pot", "CpOutA collected $195.00 from pot");
    run_hand(&gg_risk_ok, next_uid()).expect("GG valid Pays Cashout Risk must canonicalize");

    // R11-P1-08 (end-to-end parser): 5-player 4-layer Main $4.90 only -> PASS!
    let ps_4layer = "\
PokerStars Hand #100206: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 UTC
Table 'R11Main4' 6-max Seat #1 is the button
Seat 1: P1 ($1.00 in chips)
Seat 2: P2 ($2.00 in chips)
Seat 3: P3 ($3.00 in chips)
Seat 4: P4 ($4.00 in chips)
Seat 5: P5 ($4.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P3: raises $2.00 to $3.00 and is all-in
P4: raises $1.00 to $4.00 and is all-in
P5: calls $4.00 and is all-in
P1: calls $0.50 and is all-in
P2: calls $1.00 and is all-in
*** FLOP *** [As Ks Qh]
*** TURN *** [As Ks Qh] [8d]
*** RIVER *** [As Ks Qh 8d] [6c]
*** SHOW DOWN ***
P1: shows [2s 3s]
P2: shows [Ah Ad]
P3: shows [7d 4c]
P4: shows [Kc Qc]
P5: shows [4d 5d]
P2 collected $8.80 from pot
P4 collected $4.70 from pot
*** SUMMARY ***
Total pot $14.00 Main pot $4.90 | Rake $0.50
Board [As Ks Qh 8d 6c]
";
    let c8 = run_hand(ps_4layer, next_uid()).expect("R11-P1-08 5-player 4-layer Main $4.90 only");
    assert_eq!(c8.accounting.declared_net_layers.len(), 4);
    assert_eq!(c8.accounting.declared_net_layers[0], 49_000);
    assert_eq!(c8.accounting.declared_net_layers[1], 39_000);
    assert_eq!(
        c8.accounting.declared_net_layers[2] + c8.accounting.declared_net_layers[3],
        47_000
    );
    assert!(
        c8.accounting.declared_net_layers[2] >= 0
            && c8.accounting.declared_net_layers[2] <= 30_000
            && c8.accounting.declared_net_layers[2] % 100 == 0
    );
    assert!(
        c8.accounting.declared_net_layers[3] >= 0
            && c8.accounting.declared_net_layers[3] <= 20_000
            && c8.accounting.declared_net_layers[3] % 100 == 0
    );

    // R11-P1-09 & R11-P1-10 (end-to-end parser)
    let ps_1card_tie = "\
PokerStars Hand #100207: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 UTC
Table 'R11Tie1c' 2-max Seat #1 is the button
Seat 1: P1 ($2.00 in chips)
Seat 2: P2 ($2.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P1: raises $1.50 to $2.00 and is all-in
P2: calls $1.00 and is all-in
*** FLOP *** [Ah 2h 4h]
*** TURN *** [Ah 2h 4h] [6h]
*** RIVER *** [Ah 2h 4h 6h] [8s]
*** SHOW DOWN ***
P1: shows [3h]
P2: shows [5h]
P1 collected $1.95 from pot
P2 collected $1.95 from pot
*** SUMMARY ***
Total pot $4.00 | Rake $0.10
Board [Ah 2h 4h 6h 8s]
";
    assert!(matches!(
        run_hand(ps_1card_tie, next_uid()),
        Err(QuarantineReason::ChipImbalance { .. })
    ), "R11-P1-09 impossible 1-card tie [3h] vs [5h] must reject");

    let ps_forced_1card = "\
PokerStars Hand #100208: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 UTC
Table 'R11Sf1c' 2-max Seat #1 is the button
Seat 1: P1 ($2.00 in chips)
Seat 2: P2 ($2.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P1: raises $1.50 to $2.00 and is all-in
P2: calls $1.00 and is all-in
*** FLOP *** [8s 9s Ts]
*** TURN *** [8s 9s Ts] [Js]
*** RIVER *** [8s 9s Ts Js] [Qs]
*** SHOW DOWN ***
P1: shows [2c 3c]
P2: shows [Ks]
P2 collected $3.90 from pot
*** SUMMARY ***
Total pot $4.00 | Rake $0.10
Board [8s 9s Ts Js Qs]
";
    run_hand(ps_forced_1card, next_uid()).expect("R11-P1-10 P2 [Ks] forced-board winner must pass");
}

#[test]
fn r12_domain1_parser_and_canonicalize_regressions() {
    let mut seq = 92_000u64;
    let mut next_uid = || {
        seq += 1;
        seq
    };
    let run_hand = |txt: &str, u: u64| {
        parse_hand_auto(txt).and_then(|p| canonicalize_and_verify(p, u, 1))
    };

    // R12-P1-01: players named after pot/fee keywords (`Total`, `Main`, `Rake`) in WPN & 888.
    let wpn_kw_players = "\
Game Hand #7000101 - Holdem(No Limit) - ($0.50/$1.00) - 2026/11/10 10:00:00 UTC
Table 'WpnR12' 6-max Seat #1 is the button
Seat 1: Total ($100.00)
Seat 2: Rake ($100.00)
Seat 3: Main ($100.00)
Total posts the small blind $0.50
Rake posts the big blind $1.00
*** HOLE CARDS ***
Main raises $2.00 to $3.00
Total calls $2.50
Rake folds
*** FLOP *** [2c 7d Jh]
Main pot $7.00 | Rake $0.35
Total checks
Main bets $4.00
Total folds
Uncalled bet ($4.00) returned to Main
Main did not show his hand
Main collected $6.65 from main pot
*** SUMMARY ***
Total pot $7.00 | Rake $0.35
Board [2c 7d Jh]
";
    let c_wpn_kw = run_hand(wpn_kw_players, next_uid()).expect("R12-P1-01 WPN keyword-named players must pass");
    assert_eq!(c_wpn_kw.accounting.rake_units, 3500);

    let h888_kw_players = "\
***** Hand History for Game 8800101 *****
$0.50/$1.00 Blinds No Limit Holdem - *** 10 11 2026 10:00:00
Table Test 6 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Total ($100)
Seat 2: Main ($100)
Total posts small blind [$0.50]
Main posts big blind [$1]
** Dealing down cards **
Total raises [$2.50]
Main calls [$2]
** Dealing Flop ** [2c, 7d, Jh]
Total checks
Main bets [$4]
Total folds
** Summary **
Total did not collect [$0]
Main wins [$5.70]
Total pot $6.00 | Rake $0.30
Main collected [$5.70]
";
    let c_888_kw = run_hand(h888_kw_players, next_uid()).expect("R12-P1-01 888 keyword-named players must pass");
    assert_eq!(c_888_kw.accounting.rake_units, 3000);

    // R12-P1-02: WPN multiple `|` side pots + continuation lines (`Side pot-2 ... | Side pot-3 ...`).
    let wpn_multi_side = "\
Game Hand #7000102 - Holdem(No Limit) - ($0.50/$1.00) - 2026/11/10 10:05:00 UTC
Table 'WpnR12M' 6-max Seat #1 is the button
Seat 1: P1 ($10.00)
Seat 2: P2 ($20.00)
Seat 3: P3 ($30.00)
Seat 4: P4 ($40.00)
P1 posts the small blind $0.50
P2 posts the big blind $1.00
*** HOLE CARDS ***
P3 raises $29.00 to $30.00 and is all-in
P4 calls $30.00
P1 calls $9.50 and is all-in
P2 calls $19.00 and is all-in
*** FLOP *** [As Kd Qh]
Main pot $40.00 | Side pot-1 $30.00 | Side pot-2 $20.00 | Rake $0.00
*** TURN *** [As Kd Qh] [6d]
*** RIVER *** [As Kd Qh 6d] [8d]
*** SHOW DOWN ***
P1 shows [Ac Ad]
P2 shows [Ks Kh]
P3 shows [Qs Qc]
P4 shows [4c 5c]
P1 collected $40.00 from main pot
P2 collected $30.00 from side pot-1
P3 collected $20.00 from side pot-2
*** SUMMARY ***
Total pot $90.00 | Main pot $40.00 | Side pot-1 $30.00 | Side pot-2 $20.00 | No rake
Board [As Kd Qh 6d 8d]
";
    run_hand(wpn_multi_side, next_uid()).expect("R12-P1-02 single-line multi side-pot WPN must pass");

    let wpn_cont_side = "\
Game Hand #7000103 - Holdem(No Limit) - ($0.50/$1.00) - 2026/11/10 10:06:00 UTC
Table 'WpnR12C' 6-max Seat #1 is the button
Seat 1: P1 ($10.00)
Seat 2: P2 ($20.00)
Seat 3: P3 ($30.00)
Seat 4: P4 ($40.00)
Seat 5: P5 ($40.00)
P1 posts the small blind $0.50
P2 posts the big blind $1.00
*** HOLE CARDS ***
P3 calls $1.00
P4 calls $1.00
P5 raises $39.00 to $40.00 and is all-in
P1 calls $9.50 and is all-in
P2 calls $19.00 and is all-in
P3 calls $29.00 and is all-in
P4 calls $39.00 and is all-in
*** FLOP *** [As Kd Qh]
Main pot $50.00 | Side pot-1 $40.00
Side pot-2 $30.00 | Side pot-3 $20.00 | Rake $0.00
*** TURN *** [As Kd Qh] [6d]
*** RIVER *** [As Kd Qh 6d] [8d]
*** SHOW DOWN ***
P1 shows [Ah Ad]
P2 shows [Ks Kh]
P3 shows [Qs Qc]
P4 shows [9s 9h]
P5 shows [4c 5c]
P1 collected $50.00 from main pot
P2 collected $40.00 from side pot-1
P3 collected $30.00 from side pot-2
P4 collected $20.00 from side pot-3
*** SUMMARY ***
Total pot $140.00 | Main pot $50.00 | Side pot-1 $40.00 | Side pot-2 $30.00 | Side pot-3 $20.00 | No rake
Board [As Kd Qh 6d 8d]
";
    run_hand(wpn_cont_side, next_uid()).expect("R12-P1-02 continuation `Side pot-2 | Side pot-3` WPN must pass");

    assert!(
        matches!(
            run_hand(
                &wpn_cont_side.replace(
                    "Side pot-2 $30.00 | Side pot-3 $20.00 | Rake $0.00",
                    "Side pot-2 $30.00 | Side pot-4 $20.00 | Rake $0.00",
                ),
                next_uid(),
            ),
            Err(QuarantineReason::ParseError(_))
        ),
        "R12-P1-02 non-contiguous continuation `Side pot-2 | Side pot-4` must fail"
    );

    // R12-P1-03: WPN inline `No rake` marks explicit zero rake so body rake substitution is blocked.
    let wpn_no_rake_inline = "\
Game Hand #7000104 - Holdem(No Limit) - ($0.50/$1.00) - 2026/11/10 10:07:00 UTC
Table 'WpnR12N' 2-max Seat #1 is the button
Seat 1: P1 ($100.00)
Seat 2: P2 ($100.00)
P1 posts the small blind $0.50
P2 posts the big blind $1.00
*** HOLE CARDS ***
P1 raises $2.00 to $3.00
P2 calls $2.00
*** FLOP *** [2c 7d Jh]
Main pot $6.00 | Rake $0.00
P2 checks
P1 checks
*** TURN *** [2c 7d Jh] [3s]
P2 checks
P1 checks
*** RIVER *** [2c 7d Jh 3s] [4c]
P2 checks
P1 checks
*** SHOW DOWN ***
P1 shows [As Ks]
P2 shows [9h 9d]
P2 collected $6.00 from main pot
*** SUMMARY ***
Total pot $6.00 No rake
Board [2c 7d Jh 3s 4c]
";
    let c_no_rake = run_hand(wpn_no_rake_inline, next_uid()).expect("R12-P1-03 WPN inline No rake must pass");
    assert_eq!(c_no_rake.accounting.rake_units, 0);
    assert!(
        run_hand(
            &wpn_no_rake_inline
                .replace("Main pot $6.00 | Rake $0.00", "Main pot $6.00 | Rake $0.30")
                .replace("P2 collected $6.00", "P2 collected $5.70"),
            next_uid(),
        )
        .is_err(),
        "R12-P1-03 explicit summary `No rake` must NOT substitute body `Rake $0.30`"
    );

    // R12-P1-04 & R12-P1-05: iPoker XML validation & summary explicit rake.
    let ip_xml_ok = "\
<?xml version=\"1.0\" encoding=\"utf-8\"?>
<session sessioncode=\"111\">
  <general>
    <nickname>Hero</nickname>
    <tablename>Table 1</tablename>
    <tablecurrency>EUR</tablecurrency>
    <gametype>Holdem NL €0.01/€0.02</gametype>
  </general>
  <game gamecode=\"99001\">
    <general>
      <startdate>2026-11-10 10:00:00</startdate>
      <smallblind>€0.01</smallblind>
      <bigblind>€0.02</bigblind>
      <ante>€0.00</ante>
      <rake>€0.02</rake>
      <players>
        <player seat=\"1\" name=\"Hero\" chips=\"€2.00\" dealer=\"1\" win=\"€0.00\" bet=\"€0.20\"/>
        <player seat=\"2\" name=\"Villain\" chips=\"€2.00\" dealer=\"0\" win=\"€0.38\" bet=\"€0.20\"/>
      </players>
    </general>
    <round no=\"0\">
      <cards type=\"Pocket\" player=\"Hero\">SA SK</cards>
      <cards type=\"Pocket\" player=\"Villain\">HQ DQ</cards>
      <action no=\"1\" player=\"Hero\" type=\"1\" sum=\"€0.01\"/>
      <action no=\"2\" player=\"Villain\" type=\"2\" sum=\"€0.02\"/>
    </round>
    <round no=\"1\">
      <action no=\"3\" player=\"Hero\" type=\"23\" sum=\"€0.20\"/>
      <action no=\"4\" player=\"Villain\" type=\"3\" sum=\"€0.18\"/>
    </round>
    <round no=\"2\"><cards type=\"Flop\">C2 D7 HJ</cards><action no=\"5\" player=\"Villain\" type=\"4\" sum=\"€0.00\"/><action no=\"6\" player=\"Hero\" type=\"4\" sum=\"€0.00\"/></round>
    <round no=\"3\"><cards type=\"Turn\">S3</cards><action no=\"7\" player=\"Villain\" type=\"4\" sum=\"€0.00\"/><action no=\"8\" player=\"Hero\" type=\"4\" sum=\"€0.00\"/></round>
    <round no=\"4\"><cards type=\"River\">C4</cards><action no=\"9\" player=\"Villain\" type=\"4\" sum=\"€0.00\"/><action no=\"10\" player=\"Hero\" type=\"4\" sum=\"€0.00\"/></round>
  </game>
</session>
";
    run_hand(ip_xml_ok, next_uid()).expect("R12-P1-04 valid XML iPoker baseline must pass");
    for (needle, repl, label) in [
        ("<smallblind>€0.01</smallblind>", "<smallblind></smallblind>", "empty smallblind"),
        ("<smallblind>€0.01</smallblind>", "<smallblind>€0.01</smallblind><smallblind>€0.02</smallblind>", "dup smallblind"),
        ("<bigblind>€0.02</bigblind>", "<bigblind></bigblind>", "empty bigblind"),
        ("<bigblind>€0.02</bigblind>", "<bigblind>€0.02</bigblind><bigblind>€0.04</bigblind>", "dup bigblind"),
        ("<ante>€0.00</ante>", "<ante></ante>", "empty ante"),
        ("<ante>€0.00</ante>", "<ante>€0.00</ante><ante>€0.01</ante>", "dup ante"),
        ("chips=\"€2.00\"", "chips=\"\"", "empty player chips"),
        ("bet=\"€0.20\"", "bet=\"\"", "empty player bet"),
        ("win=\"€0.38\"", "win=\"\"", "empty player win"),
        ("sum=\"€0.18\"", "sum=\"\"", "empty action sum"),
        ("<startdate>2026-11-10 10:00:00</startdate>", "<startdate>2026&bogus;</startdate>", "bad Text XML escape"),
        ("<round no=\"1\">", "<round no=\"1\" extra=\"&bogus;\">", "bad round XML escape"),
        ("player=\"Hero\">SA SK", "player=\"Hero&bogus;\">SA SK", "bad cards attr escape"),
    ] {
        let mut_xml = ip_xml_ok.replace(needle, repl);
        assert!(
            matches!(run_hand(&mut_xml, next_uid()), Err(QuarantineReason::ParseError(_))),
            "R12-P1-04 `{label}` must return ParseError"
        );
    }

    let ip_hm3_no_rake = "\
iPoker Hand #5500101: Hold'em No Limit ($0.50/$1.00) - 2026/11/10 10:10:00
Table 'iPokerTest' 6-max Seat #1 is the button
Seat 1: P1 ($100.00 in chips)
Seat 2: P2 ($100.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P1: raises $2.00 to $2.50
P2: calls $1.50
*** FLOP *** [2c 7d Jh]
P2: checks
P1: checks
*** TURN *** [2c 7d Jh] [3s]
P2: checks
P1: checks
*** RIVER *** [2c 7d Jh 3s] [4c]
P2: checks
P1: checks
*** SHOW DOWN ***
P1: shows [As Ks]
P2: shows [9h 9d]
P2 collected $4.80 from pot
*** SUMMARY ***
Total pot $5.00 | Rake: $0.00
";
    assert!(
        matches!(
            run_hand(ip_hm3_no_rake, next_uid()),
            Err(QuarantineReason::ChipImbalance { .. })
        ),
        "R12-P1-05 iPoker explicit `Rake: $0.00` must reject $0.20 shortfall instead of inferring rake"
    );

    // R12-P1-06: NBSP / Unicode whitespace inside `collected ... from main/side pot`.
    let ps_nbsp_bucket = "\
PokerStars Hand #9900201: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/10 10:15:00
Table 'Nbsp' 6-max Seat #1 is the button
Seat 1: P1 ($10.00 in chips)
Seat 2: P2 ($20.00 in chips)
Seat 3: P3 ($20.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P3: calls $1.00
P1: raises $9.50 to $10.00 and is all-in
P2: calls $9.00
P3: calls $9.00
*** FLOP *** [As Kd Qh]
P2: bets $5.00
P3: calls $5.00
*** TURN *** [As Kd Qh] [6d]
P2: checks
P3: checks
*** RIVER *** [As Kd Qh 6d] [8d]
P2: checks
P3: checks
*** SHOW DOWN ***
P1: shows [Ah Ad]
P2: shows [Ks Kh]
P3: shows [9c 4s]
P1 collected\u{00A0}$30.00\u{00A0}from\u{00A0}main\u{00A0}pot
P2 collected\u{00A0}$10.00\u{00A0}from\u{00A0}side\u{00A0}pot
*** SUMMARY ***
Total\u{00A0}pot\u{00A0}$40.00 | Main\u{00A0}pot\u{00A0}$30.00 | Side\u{00A0}pot\u{00A0}$10.00 | No\u{00A0}rake
";
    run_hand(ps_nbsp_bucket, next_uid()).expect("R12-P1-06 Unicode NBSP in collected/summary must pass");

    // R12-P1-07 & R12-P1-09: Winamax collected & strict summary monetary checks.
    let win_ok = "\
Winamax Poker - CashGame - HandId: #7700101-1-1 - Holdem no limit (0.50€/1€) - 2026/11/10 10:20:00 UTC
Table: 'Paris' 6-max (real money) Seat #1 is the button
Seat 1: P1 (100€)
Seat 2: P2 (100€)
*** ANTE/BLINDS ***
P1 posts small blind 0.50€
P2 posts big blind 1€
*** PRE-FLOP ***
P1 raises 2.50€ to 3€
P2 calls 2€
*** FLOP *** [2c 7d Jh]
P2 checks
P1 checks
*** TURN *** [2c 7d Jh][3s]
P2 checks
P1 checks
*** RIVER *** [2c 7d Jh 3s][4c]
P2 checks
P1 checks
*** SHOW DOWN ***
P1 shows [As Ks]
P2 shows [9h 9d]
P2 collected 6€ from pot
*** SUMMARY ***
Total pot 6€ | No rake
";
    run_hand(win_ok, next_uid()).expect("R12-P1-07/09 valid Winamax baseline must pass");
    assert!(
        matches!(
            run_hand(&win_ok.replace("P2 collected 6€ from pot", "P2 collected invalid from pot"), next_uid()),
            Err(QuarantineReason::ParseError(_))
        ),
        "R12-P1-07 Winamax malformed `collected` must fail with ParseError"
    );
    for (bad_sum, label) in [
        ("Total pot invalid | Rake 0€", "invalid total pot"),
        ("Total pot 6€ | Rake -1€", "negative rake"),
        ("Total pot 6€ | Side pot 2 2€", "non-contiguous side pot 2"),
    ] {
        assert!(
            matches!(
                run_hand(&win_ok.replace("Total pot 6€ | No rake", bad_sum), next_uid()),
                Err(QuarantineReason::ParseError(_))
            ),
            "R12-P1-09 Winamax `{label}` must fail with ParseError"
        );
    }

    // R12-P1-08: CoinPoker multi-clause summary wins (`collected ($X) and won ($Y)` / `won $X and won $Y`).
    let cp_multi_won = "\
CoinPoker Hand #8800201: Hold'em No Limit (₮0.50/₮1.00) 2026/11/10 10:25:00 GMT
Table 'CPMulti' 6-max Seat #1 is the button
Seat 1: P1 (₮100.00 in chips)
Seat 2: P2 (₮100.00 in chips)
P1: posts small blind ₮0.50
P2: posts big blind ₮1.00
*** HOLE CARDS ***
P1: raises ₮2.00 to ₮3.00
P2: calls ₮2.00
*** FLOP *** [2c 7d Jh]
P2: checks
P1: checks
*** TURN *** [2c 7d Jh] [3s]
P2: checks
P1: checks
*** RIVER *** [2c 7d Jh 3s] [4c]
P2: checks
P1: checks
*** SHOW DOWN ***
P1: shows [As Ks]
P2: shows [9h 9d]
*** SUMMARY ***
Total pot ₮6.00 | Rake ₮0.00
Seat 1: P1 (button) (small blind) showed [As Ks] and lost
Seat 2: P2 (big blind) showed [9h 9d] and collected (₮4.00) and won (₮2.00)
";
    run_hand(cp_multi_won, next_uid()).expect("R12-P1-08 CoinPoker multi-clause summary won must pass");

    // R12-P1-10, 11, 12: Non-executed insurance/cashout prose, combined paren fee, UTF-8 `Insurance 95€`.
    let ps_cashout_tpl = "\
PokerStars Hand #9900301: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/10 10:30:00
Table 'CashoutR12' 6-max Seat #1 is the button
Seat 1: P1 ($100.00 in chips)
Seat 2: CpOutB ($100.00 in chips)
P1: posts small blind $0.50
CpOutB: posts big blind $1.00
*** HOLE CARDS ***
P1: raises $99.50 to $100.00 and is all-in
CpOutB: calls $99.00 and is all-in
*** FLOP *** [2c 7d Jh]
*** TURN *** [2c 7d Jh] [3s]
*** RIVER *** [2c 7d Jh 3s] [4c]
*** SHOW DOWN ***
P1: shows [As Ah]
CpOutB: shows [Ks Kh]
__CO_LINE__
P1 collected $105.00 from pot
*** SUMMARY ***
Total pot $200.00 | Rake $0.00
";
    for non_exec in [
        "CpOutB: Insurance $95.00 was never purchased",
        "CpOutB: Insurance $95.00 denied",
        "CpOutB: insurance $95.00 was never executed",
    ] {
        assert!(
            matches!(
                run_hand(&ps_cashout_tpl.replace("__CO_LINE__", non_exec), next_uid()),
                Err(QuarantineReason::ChipImbalance { .. })
            ),
            "R12-P1-10 `{non_exec}` must NOT emit CashoutEntry and must fail ChipImbalance"
        );
    }
    let ps_eur_co = ps_cashout_tpl
        .replace("USD", "EUR")
        .replace('$', "€")
        .replace("__CO_LINE__", "CpOutB: Insurance 95€");
    run_hand(&ps_eur_co, next_uid()).expect("R12-P1-12 UTF-8 `CpOutB: Insurance 95€` must not panic and pass");
    run_hand(
        &ps_cashout_tpl.replace("__CO_LINE__", "CpOutB: Receives Cashout ($95.00) (fee $0.00)"),
        next_uid(),
    )
    .expect("R12-P1-11 valid combined paren fee must pass");
    assert!(
        matches!(
            run_hand(
                &ps_cashout_tpl.replace("__CO_LINE__", "CpOutB: Receives Cashout ($95.00 fee $0.00) fee $0.00"),
                next_uid(),
            ),
            Err(QuarantineReason::ParseError(_))
        ),
        "R12-P1-11 duplicate fee in combined paren cashout must fail ParseError"
    );

    // R12-P1-13, 14, 15 end-to-end parser+canonicalize checks:
    let ps_4layer_tied = "\
PokerStars Hand #9900401: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/10 10:35:00
Table '4LayerTie' 6-max Seat #1 is the button
Seat 1: P1 ($1.00 in chips)
Seat 2: P2 ($2.00 in chips)
Seat 3: P3 ($3.00 in chips)
Seat 4: P4 ($4.00 in chips)
Seat 5: P5 ($4.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P3: calls $1.00
P4: raises $3.00 to $4.00 and is all-in
P5: calls $4.00 and is all-in
P1: calls $0.50 and is all-in
P2: calls $1.00 and is all-in
P3: calls $2.00 and is all-in
*** FLOP *** [Ah Kd Qc]
*** TURN *** [Ah Kd Qc] [Js]
*** RIVER *** [Ah Kd Qc Js] [2h]
*** SHOW DOWN ***
P1: shows [Th 9d]
P2: shows [3c 4c]
P3: shows [5c 6c]
P4: shows [Ks Qd]
P5: shows [Kh Qh]
P1 collected $4.90 from pot
P4 collected $4.30 from pot
P5 collected $4.27 from pot
*** SUMMARY ***
Total pot $14.00 Main pot $4.90. | Rake $0.53
";
    run_hand(ps_4layer_tied, next_uid()).expect("R12-P1-13 e2e 4-layer Main-only with 3 odd cents must pass");

    let ps_hidden_tie = "\
PokerStars Hand #9900402: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/10 10:40:00
Table 'HiddenSF' 6-max Seat #1 is the button
Seat 1: P1 ($1.00 in chips)
Seat 2: P2 ($1.00 in chips)
Seat 3: P3 ($1.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P3: raises $0.00 to $1.00 and is all-in
P1: calls $0.50 and is all-in
*** FLOP *** [8s 9s Ts]
*** TURN *** [8s 9s Ts] [Js]
*** RIVER *** [8s 9s Ts Js] [Qs]
*** SHOW DOWN ***
P1: shows [2c 3d]
P2 collected $1.50 from pot
P3 collected $1.50 from pot
*** SUMMARY ***
Total pot $3.00 | Rake $0.00
";
    assert!(
        run_hand(ps_hidden_tie, next_uid()).is_err(),
        "R12-P1-14 e2e two hidden winners above [2c 3d] on [8s..Qs] must be rejected"
    );

    let ps_single_nut = "\
PokerStars Hand #9900403: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/10 10:45:00
Table 'OneAc' 6-max Seat #1 is the button
Seat 1: P1 ($1.00 in chips)
Seat 2: P2 ($1.00 in chips)
Seat 3: P3 ($1.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P3: raises $0.00 to $1.00 and is all-in
P1: calls $0.50 and is all-in
*** FLOP *** [2c 5c 7c]
*** TURN *** [2c 5c 7c] [9c]
*** RIVER *** [2c 5c 7c 9c] [Jd]
*** SHOW DOWN ***
P1: shows [2d]
P2: shows [3d]
P3: shows [Kc 4h]
P1 collected $1.50 from pot
P2 collected $1.50 from pot
*** SUMMARY ***
Total pot $3.00 | Rake $0.00
";
    assert!(
        run_hand(ps_single_nut, next_uid()).is_err(),
        "R12-P1-15 e2e two 1-card partial hands both beating [Kc 4h] with single Ac in deck must be rejected"
    );

    // Additional exact Astra R12 adversarial controls & counterexamples:
    // R12-P1-01 negative controls (keyword-named players must NOT mask bogus Main/Rake declarations).
    assert!(
        run_hand(
            &wpn_kw_players.replace("Main pot $7.00 | Rake $0.35", "Main pot $820.00 | Rake $0.35"),
            next_uid(),
        )
        .is_err(),
        "R12-P1-01 WPN player `Main` must not mask bogus Main pot $820"
    );
    assert!(
        run_hand(
            &wpn_kw_players.replace("Main pot $7.00 | Rake $0.35", "Main pot: $820.00 | Rake $0.35"),
            next_uid(),
        )
        .is_err(),
        "R12-P1-01 WPN player `Main pot` / colon syntax must not mask bogus Main pot: $820"
    );
    assert!(
        run_hand(
            &wpn_kw_players.replace("Total pot $7.00 | Rake $0.35", "Rake $xyz"),
            next_uid(),
        )
        .is_err(),
        "R12-P1-01 WPN player `Rake` must not mask invalid `Rake $xyz`"
    );
    assert!(
        run_hand(
            &h888_kw_players.replace("Total pot $6.00 | Rake $0.30", "Total pot $6.00 | Rake $9.00"),
            next_uid(),
        )
        .is_err(),
        "R12-P1-01 888 player `Total` must not suppress conflicting `$9.00` rake"
    );

    // R12-P1-02 negative control: bogus Side pot-2 on multi-` | ` line must reject.
    assert!(
        run_hand(
            &wpn_multi_side.replace(
                "Main pot $40.00 | Side pot-1 $30.00 | Side pot-2 $20.00 | Rake $0.00",
                "Main pot $40.00\nSide pot-1 $30.00 | Side pot-2 $820.00 | Rake $0.00",
            ),
            next_uid(),
        )
        .is_err(),
        "R12-P1-02 bogus Side pot-2 $820 on multi-pipe line must be rejected"
    );

    // R12-P1-03 extra syntax checks (colon rake, NBSP invalid body decl, 888 colon rake).
    assert!(
        run_hand(
            &wpn_kw_players.replace("Total pot $7.00 | Rake $0.35", "Total pot $7.00 | Rake: $820.00"),
            next_uid(),
        )
        .is_err(),
        "R12-P1-03 WPN `Rake: $820.00` must fail"
    );
    assert!(
        run_hand(
            &h888_kw_players.replace("Total pot $6.00 | Rake $0.30", "Total pot $6.00 | Rake: $9.00"),
            next_uid(),
        )
        .is_err(),
        "R12-P1-03 888 `Rake: $9.00` must fail"
    );
    assert!(
        run_hand(
            &wpn_kw_players.replace(
                "Main pot $7.00 | Rake $0.35",
                "Main\u{00A0}pot\u{00A0}$820.00 | Rake $0.35",
            ),
            next_uid(),
        )
        .is_err(),
        "R12-P1-03 WPN NBSP bogus body pot must fail"
    );

    // R12-P1-04 HM3 iPoker tab/space before explicit zero rake must NOT infer rake.
    for decl in ["Total pot $5.00 | Rake\t$0.00", "Total pot $5.00 Rake $0.00"] {
        assert!(
            run_hand(
                &ip_hm3_no_rake.replace("Total pot $5.00 | Rake: $0.00", decl),
                next_uid(),
            )
            .is_err(),
            "R12-P1-04 HM3 `{decl}` must still reject $0.20 shortfall"
        );
    }

    // R12-P1-05 native iPoker XML comment + malformed escape inside `<rake>`.
    assert!(
        matches!(
            run_hand(
                &ip_xml_ok.replace("<rake>€0.02</rake>", "<rake>€0.02<!--x-->&bogus;</rake>"),
                next_uid(),
            ),
            Err(QuarantineReason::ParseError(_))
        ),
        "R12-P1-05 XML comment+escape inside `<rake>` must fail ParseError"
    );

    // R12-P1-06 extra whitespace inside layer constraint must NOT bypass layer validation.
    for bad_ws in ["from main  pot", "from main\tpot"] {
        let mut h = wpn_multi_side.replace(
            "P1 collected $40.00 from main pot\nP2 collected $30.00 from side pot-1\nP3 collected $20.00 from side pot-2",
            &format!("P1 collected $70.00 {bad_ws}\nP3 collected $20.00 from side pot-2"),
        );
        h = h.replace("Side pot-1 $30.00 | ", "");
        assert!(
            run_hand(&h, next_uid()).is_err(),
            "R12-P1-06 `{bad_ws}` must preserve Main-pot ceiling and fail"
        );
    }
    assert!(
        run_hand(
            &ps_nbsp_bucket.replace("from\u{00A0}side\u{00A0}pot", "from\u{00A0}side\tpot-9"),
            next_uid(),
        )
        .is_err(),
        "R12-P1-06 `from side\\tpot-9` must reject missing side pot 9"
    );

    // R12-P1-07 Winamax malformed / tab / overflow `collected` lines.
    for bad_col in [
        "P1 collected\t1€ from pot",
        "P1 collected xyz from pot",
        "P1 collected 922337203685477.5808€ from pot",
    ] {
        let mut_w = win_ok.replace(
            "P2 collected 6€ from pot",
            &format!("{bad_col}\nP2 collected 6€ from pot"),
        );
        assert!(
            run_hand(&mut_w, next_uid()).is_err(),
            "R12-P1-07 `{bad_col}` must reject"
        );
    }

    // R12-P1-08 summary-only multi-collect & unparenthesized overflow across WPN / CoinPoker / Winamax.
    let wpn_sum_tpl = "\
Game Hand #7000109 - Holdem(No Limit) - ($0.50/$1.00) - 2026/11/10 10:50:00 UTC
Table 'WpnR12S' 2-max Seat #1 is the button
Seat 1: CashHero ($100.00)
Seat 2: CashVil ($100.00)
CashHero posts the small blind $0.50
CashVil posts the big blind $1.00
*** HOLE CARDS ***
CashHero raises $2.00 to $3.00
CashVil calls $2.00
*** FLOP *** [2c 7d Jh]
CashVil checks
CashHero checks
*** TURN *** [2c 7d Jh] [3s]
CashVil checks
CashHero checks
*** RIVER *** [2c 7d Jh 3s] [4c]
CashVil checks
CashHero checks
*** SHOW DOWN ***
CashHero shows [As Ks]
CashVil shows [9h 9d]
*** SUMMARY ***
Total pot $6.00 | No rake
Board [2c 7d Jh 3s 4c]
Seat 1: CashHero (button) (small blind) won ($6.00)
Seat 2: CashVil (big blind) collected $0.50
";
    assert!(
        run_hand(wpn_sum_tpl, next_uid()).is_err(),
        "R12-P1-08 WPN secondary unparenthesized `collected $0.50` must fail ChipImbalance"
    );
    assert!(
        matches!(
            run_hand(
                &wpn_sum_tpl.replace("collected $0.50", "collected $922337203685477.5808"),
                next_uid(),
            ),
            Err(QuarantineReason::ParseError(_))
        ),
        "R12-P1-08 WPN unparenthesized `collected` overflow must fail ParseError"
    );
    assert!(
        matches!(
            run_hand(
                &cp_multi_won.replace(
                    "and collected (₮4.00) and won (₮2.00)",
                    "and collected ₮922337203685477.5808",
                ),
                next_uid(),
            ),
            Err(QuarantineReason::ParseError(_))
        ),
        "R12-P1-08 CoinPoker unparenthesized `collected` overflow must fail ParseError"
    );
    let win_sum_only = win_ok.replace("P2 collected 6€ from pot\n", "");
    assert!(
        run_hand(
            &format!("{win_sum_only}Seat 1: P1 won 3€\nSeat 2: P2 collected 922337203685477.5808€\n"),
            next_uid(),
        )
        .is_err(),
        "R12-P1-08 Winamax unparenthesized `collected` overflow must reject"
    );

    // R12-P1-09 Winamax contradictory reported total pot vs valid tab/multiline rake.
    let win_dec = "\
Winamax Poker - CashGame - HandId: #7700102-1-1 - Holdem no limit (0,25€/0,50€) - 2026/11/10 10:55:00 UTC
Table: 'Lyon' 6-max (real money) Seat #1 is the button
Seat 1: P1 (0,75€)
Seat 2: P2 (2,50€)
*** ANTE/BLINDS ***
P1 posts small blind 0,25€
P2 posts big blind 0,50€
*** PRE-FLOP ***
P1 raises 0,25€ to 0,75€ and is all-in
P2 calls 0,25€
*** FLOP *** [Ad 3s 4h]
*** TURN *** [Ad 3s 4h][Jd]
*** RIVER *** [Ad 3s 4h Jd][8d]
*** SHOW DOWN ***
P1 shows [Ah Kh]
P2 shows [Qs Qc]
P1 collected 1,45€ from pot
*** SUMMARY ***
Total pot 1,50€ | Rake 0,05€
Seat 1: P1 showed [Ah Kh] and won 1,45€
";
    run_hand(win_dec, next_uid()).expect("R12-P1-09 valid Winamax decimal baseline");
    assert!(
        run_hand(&win_dec.replace("Total pot 1,50€ | Rake 0,05€", "Total pot 9999€ | Rake 0,05€"), next_uid())
            .is_err(),
        "R12-P1-09 Winamax Total pot 9999€ must reject"
    );
    run_hand(&win_dec.replace("Total pot 1,50€ | Rake 0,05€", "Total pot 1,50€ | Rake\t0,05€"), next_uid())
        .expect("R12-P1-09 Winamax `Rake\\t0,05€` must pass");
    run_hand(&win_dec.replace("Total pot 1,50€ | Rake 0,05€", "Total pot 1,50€\nRake 0,05€"), next_uid())
        .expect("R12-P1-09 Winamax multiline Total pot + Rake must pass");
    assert!(
        run_hand(&win_ok.replace("Total pot 6€ | No rake", "Total pot 6€\nRake\t9999€"), next_uid()).is_err(),
        "R12-P1-09 Winamax extra `Rake\\t9999€` must reject"
    );

    // R12-P1-10 non-executed insurance across GG & CoinPoker too.
    let gg_co_tpl = ps_cashout_tpl
        .replace("PokerStars Hand #9900301:", "Poker Hand #HD9900301:");
    let cp_co_tpl = ps_cashout_tpl
        .replace("PokerStars Hand #9900301:", "CoinPoker Hand #9900301:")
        .replace("USD", "USDT");
    for non_exec in [
        "Insurance $1.00 was never purchased",
        "Insurance $1.00 denied",
        "CpOutB: insurance $1.00 was never executed",
    ] {
        assert!(
            matches!(
                run_hand(&gg_co_tpl.replace("__CO_LINE__", non_exec), next_uid()),
                Err(QuarantineReason::ChipImbalance { .. })
            ),
            "R12-P1-10 GG `{non_exec}` must reject ChipImbalance"
        );
        assert!(
            matches!(
                run_hand(&cp_co_tpl.replace("__CO_LINE__", non_exec), next_uid()),
                Err(QuarantineReason::ChipImbalance { .. })
            ),
            "R12-P1-10 CoinPoker `{non_exec}` must reject ChipImbalance"
        );
    }

    // R12-P1-11 & R12-P1-12 fee bounds & euro insurance formats.
    for bad_fee_co in [
        "CpOutB: Receives Cashout ($1.00 fee $9999.00)",
        "CpOutB: Receives Cashout ($1.00) fee=$9999.00",
        "CpOutB: Receives Cashout ($1.00) fee=xyz",
        "CpOutB cashed out $1.00 | Cash Out Fee=$9999.00",
        "CpOutB cashed out $1.00 | Cash Out Fee = $9999.00",
    ] {
        assert!(
            run_hand(&ps_cashout_tpl.replace("__CO_LINE__", bad_fee_co), next_uid()).is_err(),
            "R12-P1-11 PS `{bad_fee_co}` must reject"
        );
    }
    let wpn_conv_tpl = ps_cashout_tpl.replace("Table 'CashoutR12'", "Table 'WPN_CashoutR12'");
    assert!(
        run_hand(
            &wpn_conv_tpl.replace("__CO_LINE__", "CpOutB cashed out $1.00 | Cash Out Fee=$9999.00"),
            next_uid(),
        )
        .is_err(),
        "R12-P1-11 converted WPN `Cash Out Fee=$9999.00` must reject"
    );
    for eur_co in ["Insurance 95€", "Insurance €95", "Insurance 95.00€"] {
        let mut_eur = ps_cashout_tpl
            .replace("USD", "EUR")
            .replace('$', "€")
            .replace("__CO_LINE__", eur_co);
        run_hand(&mut_eur, next_uid())
            .unwrap_or_else(|e| panic!("R12-P1-12 `{eur_co}` must pass: {e:?}"));
    }

    // R12-P1-13 exact all-tied `$6.75 / $6.72` with `Main pot $4.90` only.
    let ps_4layer_alltie = "\
PokerStars Hand #9900404: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/10 11:00:00
Table '4LayerAllTie' 6-max Seat #1 is the button
Seat 1: P1 ($1.00 in chips)
Seat 2: P2 ($2.00 in chips)
Seat 3: P3 ($3.00 in chips)
Seat 4: P4 ($4.00 in chips)
Seat 5: P5 ($4.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P3: calls $1.00
P4: raises $3.00 to $4.00 and is all-in
P5: calls $4.00 and is all-in
P1: calls $0.50 and is all-in
P2: calls $1.00 and is all-in
P3: calls $2.00 and is all-in
*** FLOP *** [As Kh Qh]
*** TURN *** [As Kh Qh] [7d]
*** RIVER *** [As Kh Qh 7d] [2s]
*** SHOW DOWN ***
P1: shows [4s 6c]
P2: shows [Th 2d]
P3: shows [5c 6h]
P4: shows [Kc Qc]
P5: shows [Kd Qd]
P4 collected $6.75 from pot
P5 collected $6.72 from pot
*** SUMMARY ***
Total pot $14.00 Main pot $4.90. | Rake $0.53
";
    run_hand(ps_4layer_alltie, next_uid()).expect("R12-P1-13 exact all-tied $6.75/$6.72 Main-only must pass");

    // R12-P1-14 exact Astra `P3 [4h 5h]` vs two hidden winners + 3-way chop control.
    let ps_hidden_p3 = "\
PokerStars Hand #9900405: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/10 11:05:00
Table 'HiddenSFP3' 6-max Seat #1 is the button
Seat 1: P1 ($2.00 in chips)
Seat 2: P2 ($2.00 in chips)
Seat 3: P3 ($2.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P3: raises $1.00 to $2.00 and is all-in
P1: calls $1.50 and is all-in
P2: calls $1.00 and is all-in
*** FLOP *** [8s 9s Ts]
*** TURN *** [8s 9s Ts] [Js]
*** RIVER *** [8s 9s Ts Js] [Qs]
*** SHOW DOWN ***
P3: shows [4h 5h]
P1 collected $3.00 from pot
P2 collected $3.00 from pot
*** SUMMARY ***
Total pot $6.00 | Rake $0.00
";
    assert!(
        run_hand(ps_hidden_p3, next_uid()).is_err(),
        "R12-P1-14 exact hidden pair above P3 [4h 5h] on [8s..Qs] must reject"
    );
    let ps_3way_chop = ps_hidden_p3.replace(
        "P1 collected $3.00 from pot\nP2 collected $3.00 from pot",
        "P1 collected $2.00 from pot\nP2 collected $2.00 from pot\nP3 collected $2.00 from pot",
    );
    run_hand(&ps_3way_chop, next_uid()).expect("R12-P1-14 3-way SF chop control must pass");

    // R12-P1-15 exact Astra `[2c] / [3d] / [4h 5h]` on `[8s..Qs]` (tagged & untagged) + `[Ks 2c]` control.
    let ps_incompat_tagged = "\
PokerStars Hand #9900406: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/10 11:10:00
Table 'IncompatSF' 6-max Seat #1 is the button
Seat 1: P1 ($2.00 in chips)
Seat 2: P2 ($4.00 in chips)
Seat 3: P3 ($4.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P3: raises $3.00 to $4.00 and is all-in
P1: calls $1.50 and is all-in
P2: calls $3.00 and is all-in
*** FLOP *** [8s 9s Ts]
*** TURN *** [8s 9s Ts] [Js]
*** RIVER *** [8s 9s Ts Js] [Qs]
*** SHOW DOWN ***
P1: shows [2c]
P2: shows [3d]
P3: shows [4h 5h]
P1 collected $6.00 from main pot
P2 collected $4.00 from side pot
*** SUMMARY ***
Total pot $10.00 Main pot $6.00. Side pot $4.00. | Rake $0.00
";
    assert!(
        run_hand(ps_incompat_tagged, next_uid()).is_err(),
        "R12-P1-15 tagged incompatible `[2c]/[3d]/[4h 5h]` must reject"
    );
    let ps_incompat_untagged = ps_incompat_tagged
        .replace("from main pot", "from pot")
        .replace("from side pot", "from pot")
        .replace("Total pot $10.00 Main pot $6.00. Side pot $4.00. | Rake $0.00", "Total pot $10.00 | Rake $0.00");
    assert!(
        run_hand(&ps_incompat_untagged, next_uid()).is_err(),
        "R12-P1-15 untagged incompatible `[2c]/[3d]/[4h 5h]` must reject"
    );
    let ps_incompat_ok = ps_incompat_tagged
        .replace("P1: shows [2c]", "P1: shows [Ks 2c]")
        .replace(
            "P2 collected $4.00 from side pot",
            "P2 collected $2.00 from side pot\nP3 collected $2.00 from side pot",
        );
    run_hand(&ps_incompat_ok, next_uid()).expect("R12-P1-15 `[Ks 2c]` main + split side control must pass");
}

#[test]
fn r14_domain1_parser_and_showdown_regressions() {
    let mut seq = 95_000u64;
    let mut next_uid = || {
        seq += 1;
        seq
    };
    let run_hand = |txt: &str, u: u64| {
        parse_hand_auto(txt).and_then(|p| canonicalize_and_verify(p, u, 1))
    };

    // R13-P1-01: 5 and 6 hidden ace winners vs P6 [4h Kh] on [2s 2c 2h 2d 3d] MUST reject;
    // 4 hidden ace winners control MUST pass.
    let ps_5ace = "\
PokerStars Hand #9950101: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/12 10:00:00 UTC
Table 'FiveAceR13' 6-max Seat #1 is the button
Seat 1: P1 ($5.00 in chips)
Seat 2: P2 ($5.00 in chips)
Seat 3: P3 ($5.00 in chips)
Seat 4: P4 ($5.00 in chips)
Seat 5: P5 ($5.00 in chips)
Seat 6: P6 ($5.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P3: calls $1.00
P4: calls $1.00
P5: calls $1.00
P6: raises $4.00 to $5.00 and is all-in
P1: calls $4.50 and is all-in
P2: calls $4.00 and is all-in
P3: calls $4.00 and is all-in
P4: calls $4.00 and is all-in
P5: calls $4.00 and is all-in
*** FLOP *** [2s 2c 2h]
*** TURN *** [2s 2c 2h] [2d]
*** RIVER *** [2s 2c 2h 2d] [3d]
*** SHOW DOWN ***
P6: shows [4h Kh]
P1 collected $6.00 from pot
P2 collected $6.00 from pot
P3 collected $6.00 from pot
P4 collected $6.00 from pot
P5 collected $6.00 from pot
*** SUMMARY ***
Total pot $30.00 | Rake $0.00
";
    assert!(
        run_hand(ps_5ace, next_uid()).is_err(),
        "R13-P1-01: 5 hidden ace winners must reject"
    );
    let ps_5ace_main = ps_5ace
        .replace("from pot", "from main pot")
        .replace("Total pot $30.00 | Rake $0.00", "Total pot $30.00 Main pot $30.00. | Rake $0.00");
    assert!(
        run_hand(&ps_5ace_main, next_uid()).is_err(),
        "R13-P1-01: 5 hidden ace winners explicit Main pot must reject"
    );
    let ps_6ace = ps_5ace.replace(
        "P1 collected $6.00 from pot\nP2 collected $6.00 from pot\nP3 collected $6.00 from pot\nP4 collected $6.00 from pot\nP5 collected $6.00 from pot",
        "P1 collected $5.00 from pot\nP2 collected $5.00 from pot\nP3 collected $5.00 from pot\nP4 collected $5.00 from pot\nP5 collected $5.00 from pot\nP6 collected $5.00 from pot",
    );
    assert!(
        run_hand(&ps_6ace, next_uid()).is_err(),
        "R13-P1-01: 6-way tie impossible when only 4 aces beat/tie K-high must reject"
    );
    let ps_4ace_ok = "\
PokerStars Hand #9950102: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/12 10:01:00 UTC
Table 'FourAceR13' 6-max Seat #1 is the button
Seat 1: P1 ($5.00 in chips)
Seat 2: P2 ($5.00 in chips)
Seat 3: P3 ($5.00 in chips)
Seat 4: P4 ($5.00 in chips)
Seat 5: P5 ($5.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P3: calls $1.00
P4: calls $1.00
P5: raises $4.00 to $5.00 and is all-in
P1: calls $4.50 and is all-in
P2: calls $4.00 and is all-in
P3: calls $4.00 and is all-in
P4: calls $4.00 and is all-in
*** FLOP *** [2s 2c 2h]
*** TURN *** [2s 2c 2h] [2d]
*** RIVER *** [2s 2c 2h 2d] [3d]
*** SHOW DOWN ***
P5: shows [4h Kh]
P1 collected $6.25 from pot
P2 collected $6.25 from pot
P3 collected $6.25 from pot
P4 collected $6.25 from pot
*** SUMMARY ***
Total pot $25.00 | Rake $0.00
";
    run_hand(ps_4ace_ok, next_uid()).expect("R13-P1-01 control: 4 hidden ace winners must pass");

    // R13-P1-02: 888 players named JP / Tax / Bingo / Fortune still reject contradictory fee lines.
    let h888_tpl = "\
#Game No : 8850101
***** 888poker Hand History for Game 8850101 *****
$0.50/$1.00 Blinds No Limit Holdem - *** 10 11 2026 12:00:00
Table Clean888 6 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: __FEE_NICK__ ( $100 )
Seat 2: Villain ( $100 )
__FEE_NICK__ posts small blind [$0.50]
Villain posts big blind [$1.00]
** Dealing down cards **
Dealt to Villain [ As Ah ]
__FEE_NICK__ calls [$0.50]
Villain checks
** Dealing flop ** [ 2c, 7d, Jh ]
Villain bets [$1.00]
__FEE_NICK__ folds
** Summary **
Villain collected [$2.00]
Total pot $2.00 | Rake $0.00
";
    for kw in ["JP", "Tax", "Bingo", "Fortune"] {
        let ok_nick = h888_tpl.replace("__FEE_NICK__", kw);
        run_hand(&ok_nick, next_uid())
            .unwrap_or_else(|e| panic!("R13-P1-02 888 player `{kw}` baseline must pass: {e:?}"));
        let bad_fee = format!("{ok_nick}{kw} $999\n");
        assert!(
            matches!(run_hand(&bad_fee, next_uid()), Err(QuarantineReason::ParseError(_))),
            "R13-P1-02 888 appended `{kw} $999` must reject even when player is named `{kw}`"
        );
    }

    // R13-P1-03 & R13-P1-04: WPN tab/NBSP `Rake collected\t$57.00` + overlapping `V` / `V collected`.
    let wpn_rake_player = "\
Game Hand #9950201 - Holdem(No Limit) - ($0.50/$1.00) - 2026/11/12 10:05:00 UTC
Table 'WpnTab' 6-max Seat #1 is the button
Seat 1: Rake ($100.00)
Seat 2: Opp ($100.00)
Rake posts the small blind $0.50
Opp posts the big blind $1.00
*** HOLE CARDS ***
Rake raises $2.00 to $3.00
Opp calls $2.00
*** FLOP *** [2c 7d Jh]
Opp checks
Rake bets $4.00
Opp calls $4.00
*** TURN *** [2c 7d Jh] [3s]
Opp checks
Rake checks
*** RIVER *** [2c 7d Jh 3s] [4c]
Opp checks
Rake checks
*** SHOW DOWN ***
Rake shows [As Ad]
Opp shows [Ks Kh]
Rake collected\t$14.00 from main pot
*** SUMMARY ***
Total pot $14.00 | Rake $0.00
Seat 1: Rake (small blind) (button) showed [As Ad] and won ($14.00)
Seat 2: Opp (big blind) showed [Ks Kh] and lost
";
    run_hand(wpn_rake_player, next_uid())
        .expect("R13-P1-03 WPN `Rake collected\\t$14.00` must pass");
    run_hand(&wpn_rake_player.replace('\t', "\u{00A0}"), next_uid())
        .expect("R13-P1-03 WPN `Rake collected<NBSP>$14.00` must pass");

    let wpn_overlap = "\
Game Hand #9950202 - Holdem(No Limit) - ($0.50/$1.00) - 2026/11/12 10:06:00 UTC
Table 'WpnOv' 6-max Seat #1 is the button
Seat 1: V ($100.00)
Seat 2: V collected ($100.00)
V posts the small blind $0.50
V collected posts the big blind $1.00
*** HOLE CARDS ***
V calls $0.50
V collected checks
*** FLOP *** [2c 7d Jh]
V collected checks
V checks
*** TURN *** [2c 7d Jh] [3s]
V collected checks
V checks
*** RIVER *** [2c 7d Jh 3s] [4c]
V collected checks
V checks
*** SHOW DOWN ***
V shows [As Ad]
V collected shows [Ks Kh]
V collected $999.00 from pot
V collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0.00
Seat 1: V (small blind) (button) showed [As Ad] and won ($2.00)
Seat 2: V collected (big blind) showed [Ks Kh] and lost
";
    assert!(
        run_hand(wpn_overlap, next_uid()).is_err(),
        "R13-P1-04 WPN overlapping `V` + `V collected` contradictory `V collected $999.00` must reject"
    );

    let wmx_overlap_tpl = "\
Winamax Poker - CashGame - HandId: #7750101-1-1 - Holdem no limit (0.50€/1€) - 2026/11/12 10:07:00 UTC
Table: 'WmxOv' 6-max (real money) Seat #1 is the button
Seat 1: P1 (100€)
Seat 2: P1 collected (100€)
*** ANTE/BLINDS ***
P1 posts small blind 0.50€
P1 collected posts big blind 1€
*** PRE-FLOP ***
P1 raises 2.50€ to 3€
P1 collected calls 2€
*** FLOP *** [2c 7d Jh]
P1 collected checks
P1 checks
*** TURN *** [2c 7d Jh][3s]
P1 collected checks
P1 checks
*** RIVER *** [2c 7d Jh 3s][4c]
P1 collected checks
P1 checks
*** SHOW DOWN ***
P1 shows [As Ks]
P1 collected shows [9h 9d]
__CO_LINES__
*** SUMMARY ***
Total pot 6€ | No rake
";
    assert!(
        run_hand(
            &wmx_overlap_tpl.replace("__CO_LINES__", "P1 collected 999€ from pot\nP1 collected collected 6€ from pot"),
            next_uid(),
        )
        .is_err(),
        "R13-P1-04 Winamax overlapping contradictory `P1 collected 999€ from pot` must reject"
    );
    let wmx_overlap_ok = wmx_overlap_tpl
        .replace("__CO_LINES__", "P1 collected collected 6€ from pot")
        .replace("P1 collected shows [9h 9d]", "P1 collected shows [9h 9d]")
        .replace("Seat 1: P1 (100€)\nSeat 2: P1 collected (100€)", "Seat 1: P1 (100€)\nSeat 2: P1 collected (100€)");
    run_hand(&wmx_overlap_ok, next_uid())
        .expect("R13-P1-04 Winamax overlapping loser-named `P1 collected` winning genuinely must pass");

    // R13-P1-05: Secondary inline summary declarations without `|` separator.
    for bad_sum in [
        "Total pot 6€ | No rake. Rake: 999€",
        "No rake Jackpot 999€",
        "Total pot 6€ | Rake 0.30€ No rake",
        "Total pot 6€ | Rake 0.30€ Total pot: 999€",
    ] {
        let mut_wmx = wmx_overlap_ok.replace("Total pot 6€ | No rake", bad_sum);
        assert!(
            matches!(run_hand(&mut_wmx, next_uid()), Err(QuarantineReason::ParseError(_))),
            "R13-P1-05 unpiped secondary summary `{bad_sum}` must reject ParseError"
        );
    }

    // R13-P1-06, 07, 08: iPoker XML metadata, rakeamount, bet, and action clamping checks.
    let ip_xml_ctrl = r#"<?xml version="1.0" encoding="utf-8"?>
<session sessioncode="112">
  <general>
    <nickname>Hero</nickname>
    <tablename>Table R13</tablename>
    <tablecurrency>EUR</tablecurrency>
    <gametype>Holdem NL €0.01/€0.02</gametype>
  </general>
  <game gamecode="99501">
    <general>
      <startdate>2026-11-12 10:00:00</startdate>
      <smallblind>€0.01</smallblind>
      <bigblind>€0.02</bigblind>
      <ante>€0.00</ante>
      <rake>€0.02</rake>
      <players>
        <player seat="1" name="Hero" chips="€2.00" dealer="1" win="€0.00" bet="€0.20"/>
        <player seat="2" name="Villain" chips="€2.00" dealer="0" win="€0.38" bet="€0.20" rakeamount="€0.02"/>
      </players>
    </general>
    <round no="0">
      <cards type="Pocket" player="Hero">SA SK</cards>
      <cards type="Pocket" player="Villain">HQ DQ</cards>
      <action no="1" player="Hero" type="1" sum="€0.01"/>
      <action no="2" player="Villain" type="2" sum="€0.02"/>
    </round>
    <round no="1">
      <action no="3" player="Hero" type="23" sum="€0.20"/>
      <action no="4" player="Villain" type="3" sum="€0.18"/>
    </round>
    <round no="2"><cards type="Flop">C2 D7 HJ</cards><action no="5" player="Villain" type="4" sum="€0.00"/><action no="6" player="Hero" type="4" sum="€0.00"/></round>
    <round no="3"><cards type="Turn">S3</cards><action no="7" player="Villain" type="4" sum="€0.00"/><action no="8" player="Hero" type="4" sum="€0.00"/></round>
    <round no="4"><cards type="River">C4</cards><action no="9" player="Villain" type="4" sum="€0.00"/><action no="10" player="Hero" type="4" sum="€0.00"/></round>
  </game>
</session>"#;
    run_hand(ip_xml_ctrl, next_uid()).expect("R13-P1-06/07/08 iPoker XML control must pass");
    run_hand(&ip_xml_ctrl.replace("<rake>€0.02</rake>", ""), next_uid())
        .expect("R13-P1-07 control: missing <rake> with valid rakeamount=\"€0.02\" must pass");
    for (needle, repl, label) in [
        ("<bigblind>€0.02</bigblind>", "<bigblind>€9999.00</bigblind>", "R13-P1-06 bigblind 9999"),
        ("<ante>€0.00</ante>", "<ante>€9999.00</ante>", "R13-P1-06 ante 9999 without posts"),
        ("rakeamount=\"€0.02\"", "rakeamount=\"€9999.00\"", "R13-P1-07 rakeamount 9999 vs <rake> 0.02"),
        ("bet=\"€0.20\" rakeamount=\"€0.02\"", "bet=\"€9999.00\" rakeamount=\"€0.02\"", "R13-P1-07 bet 9999"),
        ("type=\"3\" sum=\"€0.18\"", "type=\"3\" sum=\"€9999.00\"", "R13-P1-08 call 9999 > stack"),
        ("action no=\"5\" player=\"Villain\" type=\"4\" sum=\"€0.00\"", "action no=\"5\" player=\"Villain\" type=\"4\" sum=\"€9999.00\"", "R13-P1-08 check sum 9999"),
    ] {
        let mut_xml = ip_xml_ctrl.replace(needle, repl);
        assert!(
            matches!(run_hand(&mut_xml, next_uid()), Err(QuarantineReason::ParseError(_))),
            "{label} must reject ParseError"
        );
    }
    assert!(
        run_hand(
            &ip_xml_ctrl
                .replace("<rake>€0.02</rake>", "")
                .replace("rakeamount=\"€0.02\"", "rakeamount=\"€9999.00\""),
            next_uid(),
        )
        .is_err(),
        "R13-P1-07 excessive player rakeamount without <rake> tag must reject"
    );

    // R13-P1-09 & R13-P1-10: Malformed side-pot index & nonexistent board number.
    let ps_side_ok = "\
PokerStars Hand #9950301: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/12 10:15:00 UTC
Table 'LayerIdxR13' 6-max Seat #1 is the button
Seat 1: P1 ($10.00 in chips)
Seat 2: P2 ($20.00 in chips)
Seat 3: P3 ($20.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P3: calls $1.00
P1: raises $9.50 to $10.00 and is all-in
P2: calls $9.00
P3: calls $9.00
*** FLOP *** [2c 7d Jh]
P2: bets $10.00 and is all-in
P3: calls $10.00 and is all-in
*** TURN *** [2c 7d Jh] [3s]
*** RIVER *** [2c 7d Jh 3s] [4c]
*** SHOW DOWN ***
P1: shows [As Ah]
P2: shows [Ks Kh]
P3: shows [Qs Qh]
P1 collected $30.00 from main pot
P2 collected $20.00 from side pot-1
*** SUMMARY ***
Total pot $50.00 Main pot $30.00. Side pot-1 $20.00. | Rake $0.00
";
    run_hand(ps_side_ok, next_uid()).expect("R13-P1-09 valid side pot-1 must pass");
    for bad_side in ["side pot-0", "side pot-xyz", "side pot-18446744073709551616"] {
        assert!(
            matches!(
                run_hand(&ps_side_ok.replace("side pot-1", bad_side), next_uid()),
                Err(QuarantineReason::ParseError(_))
            ),
            "R13-P1-09 malformed `{bad_side}` must reject ParseError"
        );
    }
    for bad_board_col in [
        "P2 collected $20.00 from side pot-9 on board 2",
        "P2 collected $20.00 from main pot on board 3",
    ] {
        assert!(
            run_hand(
                &ps_side_ok.replace("P2 collected $20.00 from side pot-1", bad_board_col),
                next_uid(),
            )
            .is_err(),
            "R13-P1-10 `{bad_board_col}` on single-board hand must reject"
        );
    }

    // R13-P1-11: Secondary summary winnings across WPN, CoinPoker, Winamax (`collected:` & `won the side pot (999€)`).
    let wpn_sum_ok = "\
Game Hand #9950401 - Tournament #9951 - Holdem(No Limit) - Level 1 (50.00/100.00) - 2026/11/12 10:20:00 UTC
Table 'WpnSumR13' 6-max Seat #1 is the button
Seat 1: P1 (1000.00)
Seat 2: P2 (1000.00)
P1 posts the small blind 50.00
P2 posts the big blind 100.00
*** HOLE CARDS ***
P1 raises 150.00 to 200.00
P2 calls 100.00
*** FLOP *** [2c 7d Jh]
P2 checks
P1 checks
*** TURN *** [2c 7d Jh] [3s]
P2 checks
P1 checks
*** RIVER *** [2c 7d Jh 3s] [4c]
P2 checks
P1 checks
*** SHOW DOWN ***
P1 shows [As Ks]
P2 shows [9h 9d]
*** SUMMARY ***
Total pot 400.00 | Rake 0.00
Seat 1: P1 (small blind) (button) showed [As Ks] and lost
Seat 2: P2 (big blind) showed [9h 9d] and won 400.00
";
    run_hand(wpn_sum_ok, next_uid()).expect("R13-P1-11 WPN summary baseline must pass");
    assert!(
        matches!(
            run_hand(
                &wpn_sum_ok.replace("won 400.00", "won 400.00 and collected: 0.01"),
                next_uid(),
            ),
            Err(QuarantineReason::ChipImbalance { .. })
        ),
        "R13-P1-11 WPN `and collected: 0.01` must be extracted and fail ChipImbalance"
    );
    let cp_multi_base = "\
CoinPoker Hand #8850201: Hold'em No Limit (₮0.50/₮1.00) 2026/11/12 10:25:00 GMT
Table 'CPMultiR13' 6-max Seat #1 is the button
Seat 1: P1 (₮100.00 in chips)
Seat 2: P2 (₮100.00 in chips)
P1: posts small blind ₮0.50
P2: posts big blind ₮1.00
*** HOLE CARDS ***
P1: raises ₮2.00 to ₮3.00
P2: calls ₮2.00
*** FLOP *** [2c 7d Jh]
P2: checks
P1: checks
*** TURN *** [2c 7d Jh] [3s]
P2: checks
P1: checks
*** RIVER *** [2c 7d Jh 3s] [4c]
P2: checks
P1: checks
*** SHOW DOWN ***
P1: shows [As Ks]
P2: shows [9h 9d]
*** SUMMARY ***
Total pot ₮6.00 | Rake ₮0.00
Seat 1: P1 (button) (small blind) showed [As Ks] and lost
Seat 2: P2 (big blind) showed [9h 9d] and won ₮6.00
";
    assert!(
        matches!(
            run_hand(
                &cp_multi_base.replace("won ₮6.00", "won ₮6.00 and collected: ₮999.00"),
                next_uid(),
            ),
            Err(QuarantineReason::ChipImbalance { .. })
        ),
        "R13-P1-11 CoinPoker `and collected: ₮999.00` must fail ChipImbalance"
    );
    let wmx_sum_base = "\
Winamax Poker - CashGame - HandId: #7750201-1-1 - Holdem no limit (0.50€/1€) - 2026/11/12 10:26:00 UTC
Table: 'ParisR13' 6-max (real money) Seat #1 is the button
Seat 1: P1 (100€)
Seat 2: P2 (100€)
*** ANTE/BLINDS ***
P1 posts small blind 0.50€
P2 posts big blind 1€
*** PRE-FLOP ***
P1 raises 2.50€ to 3€
P2 calls 2€
*** FLOP *** [2c 7d Jh]
P2 checks
P1 checks
*** TURN *** [2c 7d Jh][3s]
P2 checks
P1 checks
*** RIVER *** [2c 7d Jh 3s][4c]
P2 checks
P1 checks
*** SHOW DOWN ***
P1 shows [As Ks]
P2 shows [9h 9d]
*** SUMMARY ***
Total pot 6€ | No rake
Seat 1: P1 (small blind) (button) showed [As Ks] and lost
Seat 2: P2 (big blind) showed [9h 9d] and won 6€
";
    assert!(
        matches!(
            run_hand(
                &wmx_sum_base.replace("won 6€", "won 6€ and collected: 999€"),
                next_uid(),
            ),
            Err(QuarantineReason::ChipImbalance { .. })
        ),
        "R13-P1-11 Winamax `and collected: 999€` must fail ChipImbalance"
    );
    assert!(
        matches!(
            run_hand(
                &wmx_sum_base.replace("won 6€", "won 6€ and won the side pot (999€)"),
                next_uid(),
            ),
            Err(QuarantineReason::ChipImbalance { .. })
        ),
        "R13-P1-11 Winamax `and won the side pot (999€)` must fail ChipImbalance"
    );

    // R13-P1-12 & R13-P1-13: Strict actor cashout reversed prose / attached `fee(...)` & outbound insurance risk.
    let ps_co_base = "\
PokerStars Hand #9950501: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/12 10:30:00 UTC
Table 'CashoutR13' 6-max Seat #1 is the button
Seat 1: P1 ($100.00 in chips)
Seat 2: CpOutB ($100.00 in chips)
P1: posts small blind $0.50
CpOutB: posts big blind $1.00
*** HOLE CARDS ***
P1: raises $99.50 to $100.00 and is all-in
CpOutB: calls $99.00 and is all-in
*** FLOP *** [2c 7d Jh]
*** TURN *** [2c 7d Jh] [3s]
*** RIVER *** [2c 7d Jh 3s] [4c]
*** SHOW DOWN ***
P1: shows [As Ah]
CpOutB: shows [Ks Kh]
__CO_LINE__
P1 collected $105.00 from pot
*** SUMMARY ***
Total pot $200.00 | Rake $0.00
";
    run_hand(
        &ps_co_base.replace("__CO_LINE__", "CpOutB: receives insurance $95.00"),
        next_uid(),
    )
    .expect("R13-P1-13 inbound `receives insurance $95.00` must pass");
    for bad_co in [
        "CpOutB: Receives Cashout ($1.00) payment reversed",
        "CpOutB: Receives Cashout ($1.00) fee($9999.00)",
        "CpOutB: pays insurance $1.00",
        "CpOutB: buys insurance $1.00",
    ] {
        assert!(
            run_hand(&ps_co_base.replace("__CO_LINE__", bad_co), next_uid()).is_err(),
            "R13-P1-12/13 PS `{bad_co}` must reject"
        );
    }
    let wpn_co_base = ps_co_base.replace("Table 'CashoutR13'", "Table 'WPN_CashoutR13'");
    assert!(
        run_hand(
            &wpn_co_base.replace("__CO_LINE__", "CpOutB cashed out $1.00 | Cash Out Fee($9999.00)"),
            next_uid(),
        )
        .is_err(),
        "R13-P1-12 converted WPN `Cash Out Fee($9999.00)` must reject"
    );
}

#[test]
fn r15_domain1_r14_p1_01_to_13_regressions() {
    let mut seq = 996_000_u64;
    let mut next_uid = || {
        seq += 1;
        seq
    };
    let run_hand = |text: &str, uid: u64| {
        parse_hand_auto(text).and_then(|raw| canonicalize_and_verify(raw, uid, 1))
    };

    // R14-P1-01: All-hidden multi-winner physical showdown feasibility.
    let ps_5_hidden = "\
PokerStars Hand #9960101: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/12 10:00:00 UTC
Table 'FiveHiddenR15' 6-max Seat #1 is the button
Seat 1: P1 ($5.00 in chips)
Seat 2: P2 ($5.00 in chips)
Seat 3: P3 ($5.00 in chips)
Seat 4: P4 ($5.00 in chips)
Seat 5: P5 ($5.00 in chips)
Seat 6: P6 ($5.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P3: calls $1.00
P4: calls $1.00
P5: calls $1.00
P6: raises $4.00 to $5.00 and is all-in
P1: calls $4.50 and is all-in
P2: calls $4.00 and is all-in
P3: calls $4.00 and is all-in
P4: calls $4.00 and is all-in
P5: calls $4.00 and is all-in
*** FLOP *** [2s 2c 2h]
*** TURN *** [2s 2c 2h] [2d]
*** RIVER *** [2s 2c 2h 2d] [3d]
*** SHOW DOWN ***
P1 collected $6.00 from pot
P2 collected $6.00 from pot
P3 collected $6.00 from pot
P4 collected $6.00 from pot
P5 collected $6.00 from pot
*** SUMMARY ***
Total pot $30.00 | Rake $0.00
";
    assert!(
        run_hand(ps_5_hidden, next_uid()).is_err(),
        "R14-P1-01: 5 hidden winners on 22223 must reject"
    );
    let ps_6_hidden = ps_5_hidden.replace(
        "P1 collected $6.00 from pot\nP2 collected $6.00 from pot\nP3 collected $6.00 from pot\nP4 collected $6.00 from pot\nP5 collected $6.00 from pot",
        "P1 collected $5.00 from pot\nP2 collected $5.00 from pot\nP3 collected $5.00 from pot\nP4 collected $5.00 from pot\nP5 collected $5.00 from pot\nP6 collected $5.00 from pot",
    );
    assert!(
        run_hand(&ps_6_hidden, next_uid()).is_err(),
        "R14-P1-01: 6 hidden winners on 22223 must reject"
    );
    let ps_6_forced_tie_ok = ps_6_hidden.replace(
        "*** RIVER *** [2s 2c 2h 2d] [3d]",
        "*** RIVER *** [2s 2c 2h 2d] [Ad]",
    );
    run_hand(&ps_6_forced_tie_ok, next_uid())
        .expect("R14-P1-01 control: 6 hidden winners on 2222A forced board tie must pass");

    // R14-P1-02: 888 keyword nicks (`Rake`, `Jackpot`, `Tax`) never suppress `is $999`,
    // while genuine status prose (`Rake is sitting out`) passes.
    let h888_tpl = "\
#Game No : 8860101
***** 888poker Hand History for Game 8860101 *****
$0.50/$1.00 Blinds No Limit Holdem - *** 10 11 2026 12:00:00
Table Clean888R15 6 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: __FEE_NICK__ ( $100 )
Seat 2: Villain ( $100 )
__FEE_NICK__ posts small blind [$0.50]
Villain posts big blind [$1.00]
** Dealing down cards **
Dealt to Villain [ As Ah ]
__FEE_NICK__ calls [$0.50]
Villain checks
** Dealing flop ** [ 2c, 7d, Jh ]
Villain bets [$1.00]
__FEE_NICK__ folds
** Summary **
Villain collected [$2.00]
Total pot $2.00 | Rake $0.00
";
    for kw in ["Rake", "Jackpot", "Tax"] {
        let base_kw = h888_tpl.replace("__FEE_NICK__", kw);
        run_hand(&format!("{base_kw}{kw} is sitting out\n"), next_uid())
            .expect("R14-P1-02 genuine 888 status prose must pass");
        assert!(
            matches!(
                run_hand(&format!("{base_kw}{kw} is $999\n"), next_uid()),
                Err(QuarantineReason::ParseError(_))
            ),
            "R14-P1-02 `{kw} is $999` must reject"
        );
    }

    // R14-P1-03: Overlapping nicknames in 888 and Group A (`Villain` / `Villain collected`, `P1` / `P1 collected`).
    let h888_ov_ok = "\
#Game No : 8860102
***** 888poker Hand History for Game 8860102 *****
$0.50/$1.00 Blinds No Limit Holdem - *** 10 11 2026 12:00:00
Table Ov888 6 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Villain collected ( $100 )
Seat 2: Villain ( $100 )
Villain collected posts small blind [$0.50]
Villain posts big blind [$1.00]
** Dealing down cards **
Dealt to Villain [ As Ah ]
Villain collected calls [$0.50]
Villain checks
** Dealing flop ** [ 2c, 7d, Jh ]
Villain bets [$1.00]
Villain collected folds
** Summary **
Villain collected [$2.00]
Total pot $2.00 | Rake $0.00
";
    run_hand(h888_ov_ok, next_uid())
        .expect("R14-P1-03 888 overlapping `Villain` winning over `Villain collected` must pass");
    let h888_ov_bad = h888_ov_ok
        .replace(
            "Villain collected [$2.00]",
            "Villain collected [$999.00]\nVillain collected collected [$2.00]",
        );
    assert!(
        run_hand(&h888_ov_bad, next_uid()).is_err(),
        "R14-P1-03 888 overlapping extra `Villain collected [$999.00]` must reject"
    );
    let ps_ov_ok = "\
PokerStars Hand #9960103: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/12 10:00:00 UTC
Table 'OvPSR15' 6-max Seat #1 is the button
Seat 1: P1 ($100.00 in chips)
Seat 2: P1 collected ($100.00 in chips)
P1: posts small blind $0.50
P1 collected: posts big blind $1.00
*** HOLE CARDS ***
P1: raises $2.00 to $3.00
P1 collected: calls $2.00
*** FLOP *** [2c 7d Jh]
P1 collected: checks
P1: checks
*** TURN *** [2c 7d Jh] [3s]
P1 collected: checks
P1: checks
*** RIVER *** [2c 7d Jh 3s] [4c]
P1 collected: checks
P1: checks
*** SHOW DOWN ***
P1: shows [As Ks]
P1 collected: shows [9h 9d]
P1 collected collected $6.00 from pot
*** SUMMARY ***
Total pot $6.00 | Rake $0.00
";
    run_hand(ps_ov_ok, next_uid())
        .expect("R14-P1-03 PS overlapping `P1 collected collected $6.00` must pass");
    assert!(
        run_hand(
            &ps_ov_ok.replace(
                "P1 collected collected $6.00 from pot",
                "P1 collected $999.00 from pot\nP1 collected collected $6.00 from pot",
            ),
            next_uid(),
        )
        .is_err(),
        "R14-P1-03 PS overlapping extra `P1 collected $999.00` must reject"
    );
    let gg_ov_ok = ps_ov_ok
        .replace("PokerStars Hand #9960103:", "Poker Hand #HD9960104:")
        .replace(" ($0.50/$1.00 USD) -", " ($0.50/$1.00) -");
    run_hand(&gg_ov_ok, next_uid()).expect("R14-P1-03 GG overlapping control must pass");
    assert!(
        run_hand(
            &gg_ov_ok.replace(
                "P1 collected collected $6.00 from pot",
                "P1 collected $999.00 from pot\nP1 collected collected $6.00 from pot",
            ),
            next_uid(),
        )
        .is_err(),
        "R14-P1-03 GG overlapping extra collect must reject"
    );
    let cp_ov_ok = ps_ov_ok
        .replace("PokerStars Hand #9960103:", "CoinPoker Hand #8860105:")
        .replace("$", "₮")
        .replace(" USD", "");
    run_hand(&cp_ov_ok, next_uid()).expect("R14-P1-03 CoinPoker overlapping control must pass");
    assert!(
        run_hand(
            &cp_ov_ok.replace(
                "P1 collected collected ₮6.00 from pot",
                "P1 collected ₮999.00 from pot\nP1 collected collected ₮6.00 from pot",
            ),
            next_uid(),
        )
        .is_err(),
        "R14-P1-03 CoinPoker overlapping extra collect must reject"
    );

    // R14-P1-04, 08, 09: Secondary collect clauses, fractional/duplicate side-pot indices, board qualifiers.
    let ps_side_ok = "\
PokerStars Hand #9960201: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/12 10:15:00 UTC
Table 'SideR15' 6-max Seat #1 is the button
Seat 1: P1 ($10.00 in chips)
Seat 2: P2 ($20.00 in chips)
Seat 3: P3 ($20.00 in chips)
P1: posts small blind $0.50
P2: posts big blind $1.00
*** HOLE CARDS ***
P3: calls $1.00
P1: raises $9.50 to $10.00 and is all-in
P2: calls $9.00
P3: calls $9.00
*** FLOP *** [2c 7d Jh]
P2: bets $10.00 and is all-in
P3: calls $10.00 and is all-in
*** TURN *** [2c 7d Jh] [3s]
*** RIVER *** [2c 7d Jh 3s] [4c]
*** SHOW DOWN ***
P1: shows [As Ah]
P2: shows [Ks Kh]
P3: shows [Qs Qh]
P1 collected $30.00 from main pot
P2 collected $20.00 from side pot-1
*** SUMMARY ***
Total pot $50.00 Main pot $30.00. Side pot-1 $20.00. | Rake $0.00
";
    run_hand(ps_side_ok, next_uid()).expect("R14-P1-04/08/09 PS baseline must pass");
    for bad_tail in [
        "P2 collected $20.00 from side pot-1 and collected $999.00 from pot",
        "P2 collected $20.00 from side pot-1 | Rake $999.00",
        "P2 collected $20.00 from side pot-1.5",
        "P2 collected $20.00 from side pot-1,5",
        "P2 collected $20.00 from side pot-1 from side pot-9",
        "P2 collected $20.00 from side pot-1 on board 1 and board 2",
        "P2 collected $20.00 from side pot-1 on board: 2",
        "P2 collected $20.00 from side pot-1 on board 1.5",
    ] {
        assert!(
            matches!(
                run_hand(&ps_side_ok.replace("P2 collected $20.00 from side pot-1", bad_tail), next_uid()),
                Err(QuarantineReason::ParseError(_))
            ),
            "R14-P1-04/08/09 `{bad_tail}` must reject ParseError"
        );
    }
    assert!(
        matches!(
            run_hand(&h888_tpl.replace("__FEE_NICK__", "Hero").replace("Villain collected [$2.00]", "Villain collected [$2.00] | Rake $999"), next_uid()),
            Err(QuarantineReason::ParseError(_))
        ),
        "R14-P1-04 888 `| Rake $999` on collect line must reject"
    );
    let wmx_ctrl = "\
Winamax Poker - CashGame - HandId: #7760101-1-1 - Holdem no limit (0.50€/1€) - 2026/11/12 10:07:00 UTC
Table: 'WmxBoardR15' 6-max (real money) Seat #1 is the button
Seat 1: P1 (100€)
Seat 2: P1 collected (100€)
*** ANTE/BLINDS ***
P1 posts small blind 0.50€
P1 collected posts big blind 1€
*** PRE-FLOP ***
P1 raises 2.50€ to 3€
P1 collected calls 2€
*** FLOP *** [2c 7d Jh]
P1 collected checks
P1 checks
*** TURN *** [2c 7d Jh][3s]
P1 collected checks
P1 checks
*** RIVER *** [2c 7d Jh 3s][4c]
P1 collected checks
P1 checks
*** SHOW DOWN ***
P1 shows [As Ks]
P1 collected shows [9h 9d]
P1 collected collected 6€ from pot
*** SUMMARY ***
Total pot 6€ | No rake
";
    run_hand(wmx_ctrl, next_uid()).expect("R14-P1-09 Winamax baseline must pass");
    for bad_wmx in [
        "P1 collected collected 6€ from pot on board 2",
        "P1 collected collected 6€ from pot on board 3",
        "P1 collected collected 6€ from pot on board 0",
        "P1 collected collected 6€ from pot on board xyz",
        "P1 collected collected 6€ from pot | Rake 999€",
    ] {
        assert!(
            run_hand(&wmx_ctrl.replace("P1 collected collected 6€ from pot", bad_wmx), next_uid()).is_err(),
            "R14-P1-04/09 Winamax `{bad_wmx}` must reject"
        );
    }

    // R14-P1-05, 06, 07: iPoker XML explicit blinds, exact rakeamount, and legal Check/Call validation.
    let ip_xml_ctrl = r#"<?xml version="1.0" encoding="utf-8"?>
<session sessioncode="112">
  <general>
    <nickname>Hero</nickname>
    <tablename>Table R15</tablename>
    <tablecurrency>EUR</tablecurrency>
    <gametype>Holdem NL €0.01/€0.02</gametype>
  </general>
  <game gamecode="99601">
    <general>
      <startdate>2026-11-12 10:00:00</startdate>
      <smallblind>€0.01</smallblind>
      <bigblind>€0.02</bigblind>
      <ante>€0.00</ante>
      <rake>€0.02</rake>
      <players>
        <player seat="1" name="Hero" chips="€2.00" dealer="1" win="€0.00" bet="€0.20"/>
        <player seat="2" name="Villain" chips="€2.00" dealer="0" win="€0.38" bet="€0.20" rakeamount="€0.02"/>
      </players>
    </general>
    <round no="0">
      <cards type="Pocket" player="Hero">SA SK</cards>
      <cards type="Pocket" player="Villain">HQ DQ</cards>
      <action no="1" player="Hero" type="1" sum="€0.01"/>
      <action no="2" player="Villain" type="2" sum="€0.02"/>
    </round>
    <round no="1">
      <action no="3" player="Hero" type="23" sum="€0.20"/>
      <action no="4" player="Villain" type="3" sum="€0.18"/>
    </round>
    <round no="2"><cards type="Flop">C2 D7 HJ</cards><action no="5" player="Villain" type="4" sum="€0.00"/><action no="6" player="Hero" type="4" sum="€0.00"/></round>
    <round no="3"><cards type="Turn">S3</cards><action no="7" player="Villain" type="4" sum="€0.00"/><action no="8" player="Hero" type="4" sum="€0.00"/></round>
    <round no="4"><cards type="River">C4</cards><action no="9" player="Villain" type="4" sum="€0.00"/><action no="10" player="Hero" type="4" sum="€0.00"/></round>
  </game>
</session>"#;
    run_hand(ip_xml_ctrl, next_uid()).expect("R14-P1-05/06/07 iPoker baseline must pass");
    for (bad_ip, label) in [
        (
            ip_xml_ctrl.replace("<bigblind>€0.02</bigblind>", "<bigblind>€0.00</bigblind>"),
            "R14-P1-05 explicit zero bigblind",
        ),
        (
            ip_xml_ctrl
                .replace("<bigblind>€0.02</bigblind>", "")
                .replace("<smallblind>€0.01</smallblind>", "<smallblind>€0.00</smallblind>"),
            "R14-P1-05 explicit zero smallblind",
        ),
        (
            ip_xml_ctrl
                .replace("<bigblind>€0.02</bigblind>", "")
                .replace("type=\"1\" sum=\"€0.01\"", "type=\"1\" sum=\"€0.02\""),
            "R14-P1-05 SB post > smallblind",
        ),
        (
            ip_xml_ctrl
                .replace("<smallblind>€0.01</smallblind>", "")
                .replace("type=\"1\" sum=\"€0.01\"", "type=\"1\" sum=\"€0.03\""),
            "R14-P1-05 SB post > declared bigblind",
        ),
        (
            ip_xml_ctrl
                .replace("<rake>€0.02</rake>", "<rake>€0.00</rake>")
                .replace("win=\"€0.38\"", "win=\"€0.40\"")
                .replace("bet=\"€0.20\"/>", "bet=\"€0.20\" rakeamount=\"€0.01\"/>")
                .replace("rakeamount=\"€0.02\"", "rakeamount=\"€0.01\""),
            "R14-P1-06 zero rake with 2x positive player rakeamount",
        ),
        (
            ip_xml_ctrl.replace("bet=\"€0.20\"/>", "bet=\"€0.20\" rakeamount=\"€0.02\"/>"),
            "R14-P1-06 declared 0.02 rake vs 0.04 player rakeamount sum",
        ),
        (
            ip_xml_ctrl
                .replace("type=\"3\" sum=\"€0.18\"", "type=\"3\" sum=\"€0.17\"")
                .replace("win=\"€0.38\" bet=\"€0.20\"", "win=\"€0.36\" bet=\"€0.19\""),
            "R14-P1-07 incomplete non-allin call 0.17 vs 0.18",
        ),
        (
            ip_xml_ctrl
                .replace("type=\"3\" sum=\"€0.18\"", "type=\"3\" sum=\"€0.19\"")
                .replace("win=\"€0.38\" bet=\"€0.20\"", "win=\"€0.38\" bet=\"€0.21\""),
            "R14-P1-07 over-call 0.19 vs 0.18",
        ),
        (
            ip_xml_ctrl.replace(
                "<action no=\"5\" player=\"Villain\" type=\"4\" sum=\"€0.00\"/>",
                "<action no=\"5\" player=\"Villain\" type=\"3\" sum=\"€0.00\"/>",
            ),
            "R14-P1-07 zero-cost call",
        ),
        (
            ip_xml_ctrl.replace(
                "<action no=\"4\" player=\"Villain\" type=\"3\" sum=\"€0.18\"/>",
                "<action no=\"4\" player=\"Villain\" type=\"4\" sum=\"€0.00\"/>\n      <action no=\"4b\" player=\"Villain\" type=\"3\" sum=\"€0.18\"/>",
            ),
            "R14-P1-07 check while facing raise",
        ),
        (
            ip_xml_ctrl.replace(
                "<action no=\"4\" player=\"Villain\" type=\"3\" sum=\"€0.18\"/>",
                "<action no=\"4\" player=\"Villain\" type=\"3\" sum=\"€0.10\"/>\n      <action no=\"4b\" player=\"Villain\" type=\"3\" sum=\"€0.08\"/>",
            ),
            "R14-P1-07 consecutive split calls",
        ),
    ] {
        assert!(run_hand(&bad_ip, next_uid()).is_err(), "{label} must reject");
    }

    // R14-P1-10 & 11: Body vs Summary collect reconciliation + descriptive secondary summary clauses across WPN, CP, WMX.
    let wpn_sum_ok = "\
Game Hand #9960401 - Tournament #9961 - Holdem(No Limit) - Level 1 (50.00/100.00) - 2026/11/12 10:20:00 UTC
Table 'WpnSumR15' 6-max Seat #1 is the button
Seat 1: P1 (1000.00)
Seat 2: P2 (1000.00)
P1 posts the small blind 50.00
P2 posts the big blind 100.00
*** HOLE CARDS ***
P1 raises 150.00 to 200.00
P2 calls 100.00
*** FLOP *** [2c 7d Jh]
P2 checks
P1 checks
*** TURN *** [2c 7d Jh] [3s]
P2 checks
P1 checks
*** RIVER *** [2c 7d Jh 3s] [4c]
P2 checks
P1 checks
*** SHOW DOWN ***
P1 shows [As Ks]
P2 shows [9h 9d]
*** SUMMARY ***
Total pot 400.00 | Rake 0.00
Seat 1: P1 (small blind) (button) showed [As Ks] and lost
Seat 2: P2 (big blind) showed [9h 9d] and won 400.00
";
    let wpn_both_ok = wpn_sum_ok.replace("*** SUMMARY ***", "P2 collected 400.00 from pot\n*** SUMMARY ***");
    run_hand(&wpn_both_ok, next_uid()).expect("R14-P1-10 WPN matching body+summary must pass");
    assert!(
        run_hand(&wpn_both_ok.replace("won 400.00", "won 999.00"), next_uid()).is_err(),
        "R14-P1-10 WPN body vs mismatched summary 999.00 must reject"
    );
    assert!(
        run_hand(&wpn_both_ok.replace("won 400.00", "won 400.00 and collected: 999.00"), next_uid()).is_err(),
        "R14-P1-10 WPN body + extra summary collect must reject"
    );

    let cp_multi_base = "\
CoinPoker Hand #8860201: Hold'em No Limit (₮0.50/₮1.00) 2026/11/12 10:25:00 GMT
Table 'CPMultiR15' 6-max Seat #1 is the button
Seat 1: P1 (₮100.00 in chips)
Seat 2: P2 (₮100.00 in chips)
P1: posts small blind ₮0.50
P2: posts big blind ₮1.00
*** HOLE CARDS ***
P1: raises ₮2.00 to ₮3.00
P2: calls ₮2.00
*** FLOP *** [2c 7d Jh]
P2: checks
P1: checks
*** TURN *** [2c 7d Jh] [3s]
P2: checks
P1: checks
*** RIVER *** [2c 7d Jh 3s] [4c]
P2: checks
P1: checks
*** SHOW DOWN ***
P1: shows [As Ks]
P2: shows [9h 9d]
*** SUMMARY ***
Total pot ₮6.00 | Rake ₮0.00
Seat 1: P1 (button) (small blind) showed [As Ks] and lost
Seat 2: P2 (big blind) showed [9h 9d] and won ₮6.00
";
    let cp_both_ok = cp_multi_base.replace("*** SUMMARY ***", "P2 collected ₮6.00 from pot\n*** SUMMARY ***");
    run_hand(&cp_both_ok, next_uid()).expect("R14-P1-10 CP matching body+summary must pass");
    assert!(
        run_hand(&cp_both_ok.replace("won ₮6.00", "won ₮999.00"), next_uid()).is_err(),
        "R14-P1-10 CP body vs mismatched summary must reject"
    );

    let wmx_sum_base = "\
Winamax Poker - CashGame - HandId: #7760201-1-1 - Holdem no limit (0.50€/1€) - 2026/11/12 10:26:00 UTC
Table: 'ParisR15' 6-max (real money) Seat #1 is the button
Seat 1: P1 (100€)
Seat 2: P2 (100€)
*** ANTE/BLINDS ***
P1 posts small blind 0.50€
P2 posts big blind 1€
*** PRE-FLOP ***
P1 raises 2.50€ to 3€
P2 calls 2€
*** FLOP *** [2c 7d Jh]
P2 checks
P1 checks
*** TURN *** [2c 7d Jh][3s]
P2 checks
P1 checks
*** RIVER *** [2c 7d Jh 3s][4c]
P2 checks
P1 checks
*** SHOW DOWN ***
P1 shows [As Ks]
P2 shows [9h 9d]
*** SUMMARY ***
Total pot 6€ | No rake
Seat 1: P1 (small blind) (button) showed [As Ks] and lost
Seat 2: P2 (big blind) showed [9h 9d] and won 6€
";
    let wmx_both_ok = wmx_sum_base.replace("*** SUMMARY ***", "P2 collected 6€ from pot\n*** SUMMARY ***");
    run_hand(&wmx_both_ok, next_uid()).expect("R14-P1-10 Winamax matching body+summary must pass");
    assert!(
        run_hand(&wmx_both_ok.replace("won 6€", "won 999€"), next_uid()).is_err(),
        "R14-P1-10 Winamax body vs mismatched summary must reject"
    );
    for extra in [
        "won 6€ and won the second side pot (999€)",
        "won 6€ and collected another 999€",
        "won 6€ and won an additional 999€",
        "won 6€ and collected a further 999€",
    ] {
        assert!(
            run_hand(&wmx_sum_base.replace("won 6€", extra), next_uid()).is_err(),
            "R14-P1-11 Winamax `{extra}` must reject"
        );
    }

    // R14-P1-12 & R14-P1-13: Cashout explicit fees and standalone Insurance paid.
    let ps_co_base = "\
PokerStars Hand #9960501: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/12 10:30:00 UTC
Table 'CashoutR15' 6-max Seat #1 is the button
Seat 1: P1 ($100.00 in chips)
Seat 2: CpOutB ($100.00 in chips)
P1: posts small blind $0.50
CpOutB: posts big blind $1.00
*** HOLE CARDS ***
P1: raises $99.50 to $100.00 and is all-in
CpOutB: calls $99.00 and is all-in
*** FLOP *** [2c 7d Jh]
*** TURN *** [2c 7d Jh] [3s]
*** RIVER *** [2c 7d Jh 3s] [4c]
*** SHOW DOWN ***
P1: shows [As Ah]
CpOutB: shows [Ks Kh]
__CO_LINE__
P1 collected $105.00 from pot
*** SUMMARY ***
Total pot $200.00 | Rake $0.00
";
    run_hand(&ps_co_base.replace("__CO_LINE__", "CpOutB: Receives Cashout ($94.00) fee($1.00)"), next_uid())
        .expect("R14-P1-12 valid cashout+fee matching remaining gap must pass");
    for bad_co in [
        "CpOutB: Receives Cashout ($95.00) fee($100.00)",
        "CpOutB: Receives Cashout ($95.00) fee $100.00",
        "CpOutB: Receives Cashout ($1.00) fee($199.00)",
        "CpOutB: Receives Cashout ($1.00) fee($94.00)",
        "CpOutB: Receives Cashout ($1.00) fee($1.00)",
        "Insurance paid $1.00",
        "Insurance paid $0.01",
        "Insurance paid $95.00",
        "EV Cashout $0.01",
    ] {
        assert!(
            run_hand(&ps_co_base.replace("__CO_LINE__", bad_co), next_uid()).is_err(),
            "R14-P1-12/13 `{bad_co}` must reject"
        );
    }
}

#[test]
fn r16_domain1_r15_p1_01_to_12_regressions() {
    use pd_model::{canonicalize_and_verify, parse_units};

    let mut uid = 7_510_500_001u64;
    let mut next_uid = || {
        uid += 1;
        uid
    };
    let run_hand = |raw: &str, id: u64| -> Result<(), QuarantineReason> {
        let parsed = parse_hand_auto(raw)?;
        canonicalize_and_verify(parsed, id, 1).map(|_| ())
    };

    // R15-P1-01: 888 Summary prose/pipe/won smuggling must reject while genuine player prose passes.
    let p888_sum_base = "\
*****  Hand History for Game 9821390644 *****
$0.50/$1 Blinds Pot Limit Omaha - ***
Table Alpha 6 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Rake ($100)
Seat 2: Villain ($100)
Rake posts small blind [$0.50]
Villain posts big blind [$1]
** Dealing down cards **
Rake raises [$2]
Villain folds
** Summary **
__PROSE__
Rake collected [$2]
";
    run_hand(
        &p888_sum_base.replace("__PROSE__", "Rake finished the tournament in 3rd place"),
        next_uid(),
    )
    .expect("R15-P1-01 clean 888 tournament finish prose must pass");
    for bad_prose in [
        "Rake finished the tournament in 3rd place | Total pot $999",
        "Rake finished the tournament in 3rd place and won $999",
        "Rake is sitting out | Rake $999.00",
        "Rake did not show his hand | Rake $999.00",
        "Rake mucks | Total pot $999.00",
        "Rake shows [As Kh] | Rake $999.00",
        "Villain won $999",
        "Villain wins $999",
        "Villain collected $999",
        "Villain total pot $999 | Rake $5",
        "Total pot $2.50 | Rake $0.50 | Bad: $999",
    ] {
        assert!(
            run_hand(&p888_sum_base.replace("__PROSE__", bad_prose), next_uid()).is_err(),
            "R15-P1-01 `{bad_prose}` in 888 summary must reject"
        );
    }

    // R15-P1-02: Group-A player name containing `: ` alongside shorter prefix seat (`P1` vs `P1: Bob`).
    let ps_colon_nick = "\
PokerStars Hand #2599150201: Hold'em No Limit ($1/$2 USD) - 2026/05/01 12:00:00 ET
Table 'ColonNick' 6-max Seat #1 is the button
Seat 1: P1 ($100 in chips)
Seat 2: P1: Bob ($100 in chips)
P1: posts small blind $1
P1: Bob: posts big blind $2
*** HOLE CARDS ***
Dealt to P1 [2c 7d]
P1: raises $4 to $6
P1: Bob: raises $12 to $18
P1: folds
Uncalled bet ($12) returned to P1: Bob
P1: Bob collected $12 from pot
*** SUMMARY ***
Total pot $12 | Rake $0
Seat 1: P1 (button) (small blind) folded before Flop
Seat 2: P1: Bob (big blind) collected ($12)
";
    run_hand(ps_colon_nick, next_uid())
        .expect("R15-P1-02 PS player `P1: Bob` collect alongside `P1` must pass");
    let gg_colon_nick = ps_colon_nick
        .replace("PokerStars Hand #2599150201:", "Poker Hand #HD2599150202:")
        .replace("USD) - ", ") - ");
    run_hand(&gg_colon_nick, next_uid())
        .expect("R15-P1-02 GG player `P1: Bob` collect alongside `P1` must pass");
    let cp_colon_nick = "\
CoinPoker Hand #2599150203: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT
Table 'ColonNick' 6-max Seat #1 is the button
Seat 1: P1 (₮100.00 in chips)
Seat 2: P1: Bob (₮100.00 in chips)
P1: posts small blind ₮1.00
P1: Bob: posts big blind ₮2.00
*** HOLE CARDS ***
Dealt to P1 [2c 7d]
P1: folds
Uncalled bet (₮1.00) returned to P1: Bob
P1: Bob collected ₮2.00 from pot
*** SUMMARY ***
Total pot ₮2.00 | Rake ₮0.00
Seat 1: P1 (button) (small blind) folded before Flop
Seat 2: P1: Bob (big blind) collected (₮2.00)
";
    run_hand(&cp_colon_nick, next_uid())
        .expect("R15-P1-02 CoinPoker player `P1: Bob` collect alongside `P1` must pass");

    // R15-P1-03: `parse_units` rejects merged currency/whitespace numbers while allowing valid European spacing.
    for bad_u in [
        "$2.0000 $199",
        "$6.0000$199",
        "US$6.0000$199",
        "US$$10",
        "- -5",
        "-+5",
        "10 20",
        "1 2345",
        "1.50 2",
        "1. 50",
        "$$10",
        "$10$",
        "10€€",
        "1.2,3",
        "--5",
    ] {
        assert_eq!(parse_units(bad_u), None, "R15-P1-03 `{bad_u}` must be None");
    }
    assert_eq!(parse_units("$1,234.50"), Some(12_345_000));
    assert_eq!(parse_units("1 000 €"), Some(10_000_000));
    assert_eq!(parse_units("10 €"), Some(100_000));
    assert_eq!(parse_units("9,50€"), Some(95_000));

    // R15-P1-04 & R15-P1-05: iPoker XML invalid/missing `<player seat>` and illegal non-allin/zero actions.
    let ip_ok = "\
<?xml version=\"1.0\" encoding=\"utf-8\"?>
<session sessioncode=\"99150401\">
<general><gametype>Holdem NL €0.50/€1</gametype><tablename>T</tablename><tablecurrency>EUR</tablecurrency><smallblind>0.50</smallblind><bigblind>1.00</bigblind></general>
<game gamecode=\"99150401\">
<general><startdate>2026-05-01 12:00:00</startdate><players>
<player seat=\"1\" name=\"P1\" chips=\"€10.00\" dealer=\"1\" win=\"€0.00\" bet=\"€1.00\" />
<player seat=\"2\" name=\"P2\" chips=\"€10.00\" dealer=\"0\" win=\"€2.00\" bet=\"€1.00\" />
</players></general>
<round no=\"0\"><cards type=\"Pocket\" player=\"P1\">Ah Kd</cards>
<action no=\"1\" player=\"P1\" type=\"1\" sum=\"€0.50\" />
<action no=\"2\" player=\"P2\" type=\"2\" sum=\"€1.00\" />
</round>
<round no=\"1\">
<action no=\"3\" player=\"P1\" type=\"3\" sum=\"€0.50\" />
<action no=\"4\" player=\"P2\" type=\"4\" sum=\"€0.00\" />
</round>
<round no=\"2\"><cards type=\"Flop\">2c 7d 9h</cards>
<action no=\"5\" player=\"P2\" type=\"5\" sum=\"€2.00\" />
<action no=\"6\" player=\"P1\" type=\"0\" sum=\"€0.00\" />
</round>
</game></session>";
    run_hand(ip_ok, next_uid()).expect("R15-P1-04/05 clean iPoker control must pass");
    for bad_seat in [
        "seat=\"abc\" ",
        "seat=\"0\" ",
        "seat=\"256\" ",
        "",
    ] {
        let mut bad_xml = ip_ok.replace("seat=\"1\" ", bad_seat);
        if bad_seat.is_empty() {
            bad_xml = bad_xml.replace(
                "<action no=\"1\" player=\"P1\" type=\"1\" sum=\"€0.50\" />\n<action no=\"2\" player=\"P2\" type=\"2\" sum=\"€1.00\" />",
                "<action no=\"1\" player=\"P2\" type=\"2\" sum=\"€1.00\" />",
            );
        }
        assert!(
            parse_hand_auto(&bad_xml).is_err(),
            "R15-P1-04 `{bad_seat}` must quarantine"
        );
    }
    let ip_zero_bet = ip_ok.replace(
        "<action no=\"5\" player=\"P2\" type=\"5\" sum=\"€2.00\" />",
        "<action no=\"5\" player=\"P2\" type=\"5\" sum=\"€0.00\" />",
    );
    assert!(parse_hand_auto(&ip_zero_bet).is_err(), "R15-P1-05 zero bet must reject");
    let ip_undercall = ip_ok.replace(
        "<action no=\"6\" player=\"P1\" type=\"0\" sum=\"€0.00\" />",
        "<action no=\"6\" player=\"P1\" type=\"5\" sum=\"€1.00\" />\n<action no=\"7\" player=\"P2\" type=\"4\" sum=\"€0.00\" />",
    );
    assert!(parse_hand_auto(&ip_undercall).is_err(), "R15-P1-05 non-allin undercall must reject");
    for bad_split in [
        "<action no=\"6\" player=\"P1\" type=\"5\" sum=\"€1.00\" />\n<action no=\"7\" player=\"P1\" type=\"3\" sum=\"€1.00\" />",
        "<action no=\"6\" player=\"P1\" type=\"23\" sum=\"€1.00\" />\n<action no=\"7\" player=\"P1\" type=\"3\" sum=\"€1.00\" />",
        "<action no=\"6\" player=\"P1\" type=\"7\" sum=\"€1.00\" />\n<action no=\"7\" player=\"P1\" type=\"3\" sum=\"€1.00\" />",
    ] {
        assert!(
            parse_hand_auto(&ip_ok.replace("<action no=\"6\" player=\"P1\" type=\"0\" sum=\"€0.00\" />", bad_split)).is_err(),
            "R15-P1-05 split non-allin `{bad_split}` must reject"
        );
    }

    // R15-P1-06 & R15-P1-07: `side-pot`/`main-pot` sync, `pot-9`, trailing `board`, conflicting board vs pot-2.
    let ps_side_ok = "\
PokerStars Hand #2599150601: Hold'em No Limit ($1/$2 USD) - 2026/05/01 12:00:00 ET
Table 'PotQuals' 6-max Seat #1 is the button
Seat 1: P1 ($10 in chips)
Seat 2: P2 ($20 in chips)
Seat 3: P3 ($20 in chips)
P1: posts small blind $1
P2: posts big blind $2
*** HOLE CARDS ***
P3: raises $18 to $20 and is all-in
P1: calls $9 and is all-in
P2: calls $18 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
*** SHOW DOWN ***
P1: shows [As Ah]
P2: shows [Ks Kh]
P3: shows [Qs Qd]
P1 collected $30.00 from main pot
P2 collected $20.00 from side pot-1
*** SUMMARY ***
Total pot $50.00 Main pot $30.00. Side pot-1 $20.00. | Rake $0.00
";
    run_hand(
        &ps_side_ok
            .replace("from main pot", "from main-pot")
            .replace("from side pot-1", "from side-pot-1"),
        next_uid(),
    )
    .expect("R15-P1-06 `main-pot` + `side-pot-1` synced with layers must pass");
    assert!(
        run_hand(
            &ps_side_ok
                .replace("P1 collected $30.00 from main pot", "P1 collected $30.00 from side-pot-1")
                .replace("P2 collected $20.00 from side pot-1", "P2 collected $20.00 from main-pot"),
            next_uid()
        )
        .is_err(),
        "R15-P1-06 ineligible shortstack `P1` winning `from side-pot-1` must reject"
    );
    for bad_tail in [
        "from pot-9",
        "from pot-02",
        "from pot 9",
        "from main pot-1",
        "from side pot on board",
        "from side-pot-0",
        "from pot-1 on board 2",
    ] {
        assert!(
            run_hand(&ps_side_ok.replace("from side pot-1", bad_tail), next_uid()).is_err(),
            "R15-P1-06/07 `{bad_tail}` must reject"
        );
    }

    // R15-P1-08: 888 collect board/pot-bucket validation.
    let p888_multi = "\
*****  Hand History for Game 9821390699 *****
$0.50/$1 Blinds No Limit Holdem - ***
Table Alpha 6 Max (Real Money)
Seat 1 is the button
Total number of players : 3
Seat 1: Short ($10)
Seat 2: DeepA ($20)
Seat 3: DeepB ($20)
DeepA posts small blind [$0.50]
DeepB posts big blind [$1]
** Dealing down cards **
Short raises [$10]
DeepA raises [$20]
DeepB calls [$19]
** Dealing Flop ** [2c, 7d, 9h]
** Dealing Turn ** [Jh]
** Dealing River ** [4s]
** Summary **
Short shows [As Ah]
DeepA shows [Ks Kh]
DeepB shows [Qs Qd]
Short collected [$30] from main pot
DeepA collected [$20] from side pot
";
    run_hand(p888_multi, next_uid()).expect("R15-P1-08 valid 888 main+side pot must pass");
    for bad_888_col in [
        "Short collected [$30] from side pot-0",
        "Short collected [$30] on board 2",
        "Short collected [$30] from side pot",
        "Short collected [$30] from side pot-9",
    ] {
        assert!(
            run_hand(
                &p888_multi.replace("Short collected [$30] from main pot", bad_888_col),
                next_uid()
            )
            .is_err(),
            "R15-P1-08 `{bad_888_col}` must reject"
        );
    }
    assert!(
        run_hand(
            &format!("{p888_multi}DeepB collected [$0] from side pot-9\n"),
            next_uid()
        )
        .is_err(),
        "R15-P1-08 zero-amount tagged side pot-9 must reject"
    );

    // R15-P1-09, 10, 11: Winamax/WPN/CoinPoker chained conjunctions, explicit won 0 & tol=0, unknown/mismatched Seat.
    let wmx_base = "\
Winamax Poker - CashGame - HandId: #1999150901 - Holdem no limit (0.05€/0.10€) - 2026/05/01 12:00:00 UTC
Table: 'Test' 6-max Seat #1 is the button
Seat 1: Hero (10€)
Seat 2: Villain (10€)
*** ANTE/BLINDS ***
Hero posts small blind 0.05€
Villain posts big blind 0.10€
*** PRE-FLOP ***
Hero raises 2.95€ to 3€
Villain calls 2.90€
*** FLOP *** [2c 7d 9h]
Hero bets 3€
Villain folds
*** SHOW DOWN ***
Hero collected 6€ from pot
*** SUMMARY ***
Total pot 6€ | No rake
Seat 1: Hero (small blind) showed [Ah Kd] and won 6€
";
    run_hand(wmx_base, next_uid()).expect("R15-P1-09..11 clean Winamax control must pass");
    for bad_wmx_sum in [
        "Seat 1: Hero (small blind) showed [Ah Kd] and won 6€ AND the side pot (999€)",
        "Seat 1: Hero (small blind) showed [Ah Kd] and won 6€ plus side pot (999€)",
        "Seat 1: Hero (small blind) showed [Ah Kd] and won 6€ + side pot (999€)",
        "Seat 1: Hero (small blind) showed [Ah Kd] and won 6€ & side pot (999€)",
        "Seat 1: Hero (small blind) showed [Ah Kd] and won 0€",
        "Seat 1: Hero (small blind) showed [Ah Kd] and won 6.01€",
        "Seat 9: Ghost won 999€",
        "Seat 1: Impostor won 999€",
    ] {
        assert!(
            run_hand(
                &wmx_base.replace(
                    "Seat 1: Hero (small blind) showed [Ah Kd] and won 6€",
                    bad_wmx_sum
                ),
                next_uid()
            )
            .is_err(),
            "R15-P1-09..11 Winamax `{bad_wmx_sum}` must reject"
        );
    }

    let cp_sum_base = "\
CoinPoker Hand #2599151001: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT
Table 'SumReconcile' 6-max Seat #1 is the button
Seat 1: Hero (₮100.00 in chips)
Seat 2: Villain (₮100.00 in chips)
Hero: posts small blind ₮1.00
Villain: posts big blind ₮2.00
*** HOLE CARDS ***
Hero: raises ₮4.00 to ₮6.00
Villain: folds
Uncalled bet (₮4.00) returned to Hero
Hero collected ₮4.00 from pot
*** SUMMARY ***
Total pot ₮4.00 | Rake ₮0.00
Seat 1: Hero won ₮4.00
";
    run_hand(cp_sum_base, next_uid()).expect("CoinPoker summary control must pass");
    for bad_cp in [
        "Seat 1: Hero won ₮0.00",
        "Seat 1: Hero won ₮4.01",
        "Seat 9: Ghost won ₮99.00",
        "Seat 1: WrongName won ₮99.00",
    ] {
        assert!(
            run_hand(&cp_sum_base.replace("Seat 1: Hero won ₮4.00", bad_cp), next_uid()).is_err(),
            "R15-P1-10/11 CoinPoker `{bad_cp}` must reject"
        );
    }

    // R15-P1-12: Explicit `fee($0.00)` enforces exact gap match with 0 fuzz tolerance.
    let ps_co_exact_base = "\
PokerStars Hand #2599151201: Hold'em No Limit ($1/$2 USD) - 2026/05/01 12:00:00 ET
Table 'CashoutFee0' 6-max Seat #1 is the button
Seat 1: P1 ($100 in chips)
Seat 2: CpOutB ($100 in chips)
P1: posts small blind $1
CpOutB: posts big blind $2
*** HOLE CARDS ***
P1: raises $98 to $100 and is all-in
CpOutB: calls $98 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
*** SHOW DOWN ***
P1: shows [As Ah]
CpOutB: shows [Ks Kh]
__CO_LINE__
P1 collected $105.00 from pot
*** SUMMARY ***
Total pot $200.00 | Rake $0.00
";
    run_hand(
        &ps_co_exact_base.replace("__CO_LINE__", "CpOutB: Receives Cashout ($95.00) fee($0.00)"),
        next_uid(),
    )
    .expect("R15-P1-12 explicit fee($0.00) matching exact gap must pass");
    for bad_co0 in [
        "CpOutB: Receives Cashout ($94.00) fee($0.00)",
        "CpOutB: Receives Cashout ($94.99) fee($0.00)",
        "CpOutB: Receives Cashout ($94.00) fee($1.01)",
    ] {
        assert!(
            run_hand(&ps_co_exact_base.replace("__CO_LINE__", bad_co0), next_uid()).is_err(),
            "R15-P1-12 `{bad_co0}` must reject"
        );
    }
}

#[test]
fn r17_domain1_r16_p1_01_to_15_and_p2_01_to_03_regressions() {
    use pd_model::{canonicalize_and_verify, parse_units};

    let mut uid = 7_510_600_001u64;
    let mut next_uid = || {
        uid += 1;
        uid
    };
    let run_hand = |raw: &str, id: u64| -> Result<(), QuarantineReason> {
        let parsed = parse_hand_auto(raw)?;
        canonicalize_and_verify(parsed, id, 1).map(|_| ())
    };

    // R16-P2-01: Malformed comma thousands grouping & mixed comma+space thousands must fail closed.
    assert_eq!(parse_units("$12"), Some(120_000));
    assert_eq!(parse_units("$1,234.00"), Some(12_340_000));
    assert_eq!(parse_units("1 234.00"), Some(12_340_000));
    for bad_u in [
        "$1,,2.00",
        "$1,2.00",
        "$12,,.00",
        "$0,0,2.00",
        "$1,234 567.00",
        "1 234,567.00",
    ] {
        assert_eq!(parse_units(bad_u), None, "R16-P2-01 `{bad_u}` must be None");
    }

    // R16-P1-01, R16-P1-02, R16-P1-03, R16-P2-02, R16-P2-03 (888 summary & uncalled wins).
    let p888_base = "\
*****  Hand History for Game 9821391701 *****
$0.50/$1 Blinds No Limit Holdem - *** 01 05 2026 12:00:00
Table Alpha 2 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Rake ( $100 )
Seat 2: Villain ( $100 )
Rake posts small blind [$0.50]
Villain posts big blind [$1]
** Dealing down cards **
Rake calls [$0.50]
Villain checks
** Dealing flop ** [ 2c, 7d, 9h ]
Villain checks
Rake checks
** Dealing turn ** [ Js ]
Villain checks
Rake checks
** Dealing river ** [ 4s ]
Villain checks
Rake checks
** Summary **
Total pot $2.00 | Rake $0.00
Villain shows [ As, Ah ]
Villain collected [$2.00]
__EXTRA_LINE__
";
    run_hand(&p888_base.replace("__EXTRA_LINE__", "Rake is sitting out"), next_uid())
        .expect("R16-P1-01 valid 888 status prose must pass");
    run_hand(&p888_base.replace("__EXTRA_LINE__", "Rake did not show"), next_uid())
        .expect("R16-P1-01 valid 888 did not show must pass");
    run_hand(&p888_base.replace("__EXTRA_LINE__", "Rake did not collect anything"), next_uid())
        .expect("R16-P1-03 losing player did not collect must pass");
    run_hand(&p888_base.replace("__EXTRA_LINE__", "Rake did not collect [$0]"), next_uid())
        .expect("R16-P1-03 losing player did not collect [$0] must pass");

    for bad_888 in [
        "Rake is sitting out and won: 999",
        "Rake is sitting out and won[999]",
        "Rake did not show and won[999]",
        "Villain shows [As Ah | Rake $999.00]",
        "Villain shows [As Ah] | Rake $999.00",
        "Villain shows [Total pot $10]",
        "Ghost wins $999",
        "Ghost wins [$999.00]",
        "Ghost collected [$999.00]",
        "Ghost won $999",
        "Ghost did not collect | Rake $999",
        "Villain did not collect [$0]",
        "Villain did not collect anything",
    ] {
        assert!(
            run_hand(&p888_base.replace("__EXTRA_LINE__", bad_888), next_uid()).is_err(),
            "R16-P1-01/02/03 `{bad_888}` must reject"
        );
    }

    // R16-P2-02: Legitimate 888 monetary-keyword nicknames + `is sitting out` must pass.
    for kw_nick in ["Total pot", "Rake 1", "Main pot"] {
        let mut h_nick = p888_base.replace("Rake (", &format!("{kw_nick} ("));
        h_nick = h_nick.replace("Rake posts", &format!("{kw_nick} posts"));
        h_nick = h_nick.replace("Rake calls", &format!("{kw_nick} calls"));
        h_nick = h_nick.replace("Rake checks", &format!("{kw_nick} checks"));
        h_nick = h_nick.replace("__EXTRA_LINE__", &format!("{kw_nick} is sitting out"));
        run_hand(&h_nick, next_uid()).unwrap_or_else(|e| {
            panic!("R16-P2-02 keyword nick `{kw_nick}` with sitting out must pass: {e:?}")
        });
    }

    // R16-P2-03: 888 uncalled return ($1) gross collected [$3.00] accepts wins [$2.00] and [$3.00], rejects [$4.00].
    let p888_uncalled = "\
*****  Hand History for Game 9821391702 *****
$0.50/$1 Blinds No Limit Holdem - *** 01 05 2026 12:00:00
Table Unc2 2 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Hero ( $100 )
Seat 2: Villain ( $100 )
Hero posts small blind [$0.50]
Villain posts big blind [$1]
** Dealing down cards **
Hero calls [$0.50]
Villain raises [$1]
Hero folds
** Summary **
Total pot $2.00 | Rake $0.00
Villain collected [$3.00]
__WINS_LINE__
";
    run_hand(&p888_uncalled.replace("__WINS_LINE__", ""), next_uid())
        .expect("R16-P2-03 absent wins control must pass");
    run_hand(&p888_uncalled.replace("__WINS_LINE__", "Villain wins [$2.00]"), next_uid())
        .expect("R16-P2-03 net wins [$2.00] must pass");
    run_hand(&p888_uncalled.replace("__WINS_LINE__", "Villain wins [$3.00]"), next_uid())
        .expect("R16-P2-03 gross wins [$3.00] must pass");
    assert!(
        run_hand(&p888_uncalled.replace("__WINS_LINE__", "Villain wins [$4.00]"), next_uid())
            .is_err(),
        "R16-P2-03 mismatched wins [$4.00] must reject"
    );

    // R16-P1-04: iPoker XML unknown player / malformed / missing type must reject.
    let ip_xml_tpl = r#"<?xml version="1.0" encoding="utf-8"?>
<session sessioncode="99160401">
<general><gametype>Holdem NL €0.50/€1</gametype><tablename>T</tablename><tablecurrency>EUR</tablecurrency><smallblind>0.50</smallblind><bigblind>1.00</bigblind></general>
<game gamecode="99160401">
<general><startdate>2026-05-01 12:00:00</startdate><players>
<player seat="1" name="Hero" chips="€10.00" dealer="1" win="€0.00" bet="€1.00" />
<player seat="2" name="Villain" chips="€10.00" dealer="0" win="€2.00" bet="€1.00" />
</players></general>
<round no="0"><cards type="Pocket" player="Hero">SA HK</cards>
<action no="1" player="Hero" type="1" sum="€0.50" />
<action no="2" player="Villain" type="2" sum="€1.00" />
</round>
<round no="1"><action no="3" player="Hero" type="3" sum="€0.50" />__BAD_ACT__<action no="5" player="Villain" type="4" sum="€0.00" /></round>
<round no="2"><cards type="Flop">C2 D7 H9</cards><action no="6" player="Villain" type="4" sum="€0.00" /><action no="7" player="Hero" type="4" sum="€0.00" /></round>
<round no="3"><cards type="Turn">CJ</cards><action no="8" player="Villain" type="4" sum="€0.00" /><action no="9" player="Hero" type="4" sum="€0.00" /></round>
<round no="4"><cards type="River">S4</cards><action no="10" player="Villain" type="4" sum="€0.00" /><action no="11" player="Hero" type="4" sum="€0.00" /></round>
</game></session>"#;
    run_hand(&ip_xml_tpl.replace("__BAD_ACT__", ""), next_uid())
        .expect("R16-P1-04 valid iPoker XML control must pass");
    for bad_act in [
        r#"<action no="4" player="Ghost" type="23" sum="€999.00"/>"#,
        r#"<action no="4" player="Villain" type="bad" sum="€999.00"/>"#,
        r#"<action no="4" player="Villain" sum="€999.00"/>"#,
    ] {
        assert!(
            run_hand(&ip_xml_tpl.replace("__BAD_ACT__", bad_act), next_uid()).is_err(),
            "R16-P1-04 `{bad_act}` must reject"
        );
    }

    // R16-P1-05 & R16-P1-06: Side-pot punctuation erasing index and spaced pot-board qualifiers.
    let ps_side_tpl = "\
PokerStars Hand #2599160501: Hold'em No Limit ($1/$2 USD) - 2026/05/01 12:00:00 ET
Table 'SideQual' 6-max Seat #1 is the button
Seat 1: P1 ($100 in chips)
Seat 2: P2 ($50 in chips)
Seat 3: P3 ($100 in chips)
P1: posts small blind $1
P2: posts big blind $2
*** HOLE CARDS ***
P3: raises $98 to $100 and is all-in
P1: calls $99 and is all-in
P2: calls $48 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
*** SHOW DOWN ***
P1: shows [Qc Qd]
P2: shows [As Ah]
P3: shows [Kh Kd]
P2 collected $150 from main pot
P3 collected $100 __SIDE_TAIL__
*** SUMMARY ***
Total pot $250.00 Main pot $150.00. Side pot $100.00. | Rake $0.00
";
    run_hand(&ps_side_tpl.replace("__SIDE_TAIL__", "from side pot"), next_uid())
        .expect("R16-P1-05 valid `from side pot` must pass");
    run_hand(&ps_side_tpl.replace("__SIDE_TAIL__", "from side pot-1"), next_uid())
        .expect("R16-P1-05 valid `from side pot-1` must pass");
    for bad_side in [
        "from side pot, 9",
        "from side-pot, 9",
        "from (side pot) #9",
        "from main (pot)",
        "from side (pot)",
    ] {
        assert!(
            run_hand(&ps_side_tpl.replace("__SIDE_TAIL__", bad_side), next_uid()).is_err(),
            "R16-P1-05 `{bad_side}` must reject"
        );
    }

    let ps_hu_pot = "\
PokerStars Hand #2599160601: Hold'em No Limit ($1/$2 USD) - 2026/05/01 12:00:00 ET
Table 'PotQual' 2-max Seat #1 is the button
Seat 1: Hero ($100 in chips)
Seat 2: Villain ($100 in chips)
Hero: posts small blind $1
Villain: posts big blind $2
*** HOLE CARDS ***
Hero: calls $1
Villain: checks
*** FLOP *** [2c 7d 9h]
Villain: bets $4
Hero: calls $4
*** TURN *** [2c 7d 9h] [Jh]
Villain: checks
Hero: checks
*** RIVER *** [2c 7d 9h Jh] [4s]
Villain: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [As Ah]
Villain: shows [Ks Kh]
Hero collected $12 __POT_TAIL__
*** SUMMARY ***
Total pot $12.00 | Rake $0.00
";
    run_hand(&ps_hu_pot.replace("__POT_TAIL__", "from pot"), next_uid())
        .expect("R16-P1-06 `from pot` control must pass");
    for bad_pot_tail in [
        "from pot-2",
        "from pot 2",
        "from pot #2",
        "from pot -2",
        "from pot (2)",
        "from pot #2 on board 1",
        "from main pot #2",
        "from main pot (2)",
    ] {
        assert!(
            run_hand(&ps_hu_pot.replace("__POT_TAIL__", bad_pot_tail), next_uid()).is_err(),
            "R16-P1-06 `{bad_pot_tail}` must reject"
        );
    }

    // R16-P1-07, R16-P1-08, R16-P1-09, R16-P1-10, R16-P1-11 across Winamax, WPN, CoinPoker.
    let wmx_tpl = "\
Winamax Poker - CashGame - HandId: #20881991607-100-1790000100 - Holdem no limit (0.50€/1€) - 2026/05/01 12:00:00 UTC
Table: 'WmxR17' 2-max (real money) Seat #1 is the button
Seat 1: Hero (100€)
Seat 2: Villain (100€)
*** ANTE/BLINDS ***
Hero posts small blind 0.50€
Villain posts big blind 1€
*** PRE-FLOP ***
Hero raises 2.50€ to 3€
Villain calls 2€
*** FLOP *** [2c 7d Jh]
Villain checks
Hero checks
*** TURN *** [2c 7d Jh][3s]
Villain checks
Hero checks
*** RIVER *** [2c 7d Jh 3s][4c]
Villain checks
Hero checks
*** SHOW DOWN ***
Hero shows [As Ks]
Villain shows [9h 9d]
*** SUMMARY ***
Total pot 6€ | No rake
__WIN_LINES__
";
    run_hand(
        &wmx_tpl.replace("__WIN_LINES__", "Seat 1: Hero (button) showed [As Ks] and lost\nSeat 2: Villain (big blind) showed [9h 9d] and won 6€"),
        next_uid(),
    )
    .expect("Winamax valid R17 control must pass");
    for bad_wmx in [
        "Seat 256: Ghost won 999€\nSeat 2: Villain (big blind) showed [9h 9d] and won 6€",
        "Seat x: Ghost won 999€\nSeat 2: Villain (big blind) showed [9h 9d] and won 6€",
        "Seat 1 Hero won 999€\nSeat 2: Villain (big blind) showed [9h 9d] and won 6€",
        "Seat 2: Villain (big blind) won 6€, the side pot (999€)",
        "Seat 2: Villain (big blind) won 6 € AND the side pot (999€)",
        "Seat 2: Villain (big blind) won 6 000 €",
        "Seat 2: Villain (big blind) won 6 000€",
        "Seat 2: Villain (big blind) won (6 000 €)",
        "Seat 2: Villain (big blind) won (6€ + 999€)",
        "Seat 2: Villain (big blind) won (6€ | Rake 999)",
        "Seat 2: Villain (big blind) won (6€ bogus)",
        "Seat 2: Villain (big blind) won -999",
        "Seat 2: Villain (big blind) won - 999",
        "Seat 2: Villain (big blind) won -999€",
        "Seat 2: Villain (big blind) won 6€\nSeat 1: Hero won -1.00",
    ] {
        assert!(
            run_hand(&wmx_tpl.replace("__WIN_LINES__", bad_wmx), next_uid()).is_err(),
            "R16-P1-07/09/10/11 Winamax `{bad_wmx}` must reject"
        );
    }

    // R16-P1-08 overlapping seated nicknames (`Hero` vs `Hero Bob`) across Winamax, WPN, CoinPoker.
    let wmx_overlap = wmx_tpl.replace("Villain", "Hero Bob");
    run_hand(
        &wmx_overlap.replace("__WIN_LINES__", "Seat 2: Hero Bob (big blind) won 6€"),
        next_uid(),
    )
    .expect("R16-P1-08 Winamax genuine Seat 2 Hero Bob must pass");
    assert!(
        run_hand(
            &wmx_overlap.replace("__WIN_LINES__", "Seat 1: Hero Bob won 6€"),
            next_uid(),
        )
        .is_err(),
        "R16-P1-08 Winamax Seat 1 claiming Hero Bob must reject"
    );

    let cp_overlap = "\
CoinPoker Hand #2599160801: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT
Table 'CpOverlap' 2-max Seat #1 is the button
Seat 1: Hero (₮100.00 in chips)
Seat 2: Hero Bob (₮100.00 in chips)
Hero: posts small blind ₮1.00
Hero Bob: posts big blind ₮2.00
*** HOLE CARDS ***
Hero: calls ₮1.00
Hero Bob: checks
*** FLOP *** [2c 7d 9h]
Hero Bob: checks
Hero: checks
*** TURN *** [2c 7d 9h] [Jh]
Hero Bob: checks
Hero: checks
*** RIVER *** [2c 7d 9h Jh] [4s]
Hero Bob: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [Ks Kh]
Hero Bob: shows [As Ah]
__BODY_COL__
*** SUMMARY ***
Total pot ₮4.00 | Rake ₮0.00
__SUM_LINES__
";
    run_hand(
        &cp_overlap
            .replace("__BODY_COL__", "Hero Bob collected ₮4.00 from pot")
            .replace("__SUM_LINES__", "Seat 2: Hero Bob won ₮4.00"),
        next_uid(),
    )
    .expect("R16-P1-08 CoinPoker valid Hero Bob must pass");
    for bad_cp_sum in [
        "Seat 1: Hero Bob won ₮4.00",
        "Seat 256: Ghost won ₮4.00",
        "Seat x: Ghost won ₮4.00",
        "Seat 2: Hero Bob won ₮4 000.00",
        "Seat 2: Hero Bob won -4.00",
        "Seat 2: Hero Bob won ₮4.00, the side pot (₮999.00)",
    ] {
        assert!(
            run_hand(
                &cp_overlap
                    .replace("__BODY_COL__", "Hero Bob collected ₮4.00 from pot")
                    .replace("__SUM_LINES__", bad_cp_sum),
                next_uid(),
            )
            .is_err(),
            "CoinPoker `{bad_cp_sum}` must reject"
        );
    }

    let wpn_overlap = "\
Game Hand #2599160802 - Holdem(No Limit) - ($1.00/$2.00) - 2026/05/01 12:00:00 UTC
Table 'WpnOverlap' 2-max Seat #1 is the button
Seat 1: Hero ($100.00)
Seat 2: Hero Bob ($100.00)
Hero posts the small blind $1.00
Hero Bob posts the big blind $2.00
*** HOLE CARDS ***
Hero calls $1.00
Hero Bob checks
*** FLOP *** [2c 7d 9h]
Hero Bob checks
Hero checks
*** TURN *** [2c 7d 9h] [Jh]
Hero Bob checks
Hero checks
*** RIVER *** [2c 7d 9h Jh] [4s]
Hero Bob checks
Hero checks
*** SHOW DOWN ***
Hero shows [Ks Kh]
Hero Bob shows [As Ah]
*** SUMMARY ***
Total pot $4.00 | No rake
Board [2c 7d 9h Jh 4s]
Seat 1: Hero (small blind) (button) showed [Ks Kh] and lost
__WPN_SEAT__
";
    run_hand(&wpn_overlap.replace("__WPN_SEAT__", "Seat 2: Hero Bob (big blind) showed [As Ah] and won $4.00"), next_uid())
        .expect("R16-P1-08 WPN genuine Seat 2 Hero Bob must pass");
    for bad_wpn in [
        "Seat 1: Hero Bob won $4.00",
        "Seat 256: Ghost won $4.00",
        "Seat x: Ghost won $4.00",
        "Seat 2: Hero Bob won $400 000.00",
        "Seat 2: Hero Bob won -$4.00",
    ] {
        assert!(
            run_hand(&wpn_overlap.replace("__WPN_SEAT__", bad_wpn), next_uid()).is_err(),
            "WPN `{bad_wpn}` must reject"
        );
    }

    // Option A positive control: CPR converted tournament hand with bare `collected 0` and matching Summary.
    let cpr_tourney_ok = "\
PokerStars Hand #2599161250: Tournament #43889, 100+10 Chips Hold'em No Limit - Level I (50/100) - 2026/05/01 12:00:00 ET
Table 'CPR_43889 194803' 2-max Seat #1 is the button
Seat 1: Rowan1 (3000 in chips)
Seat 2: Villain (3000 in chips)
Rowan1: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Rowan1: raises 2950 to 3000 and is all-in
Villain: folds
Uncalled bet (2900) returned to Rowan1
Rowan1 collected 0
*** SUMMARY ***
Total pot 200 | Rake 0
Seat 1: Rowan1 (small blind) (button) collected (200)
";
    run_hand(cpr_tourney_ok, next_uid())
        .expect("Option A CPR tournament bare `collected 0` with valid Summary must pass");
    assert!(
        run_hand(&cpr_tourney_ok.replace("Rowan1 collected 0", "Rowan1 collected 0 from pot"), next_uid())
            .is_err(),
        "Option A CPR tournament explicit `0 from pot` must reject"
    );

    // R16-P1-12 + Option A (CoinPoker explicit zero body collection rejected vs CPR tourney bare `0`).
    assert!(
        run_hand(
            &cp_overlap
                .replace("__BODY_COL__", "Hero collected ₮0.00 from pot")
                .replace("__SUM_LINES__", "Seat 2: Hero Bob won ₮4.00"),
            next_uid(),
        )
        .is_err(),
        "R16-P1-12 CoinPoker `collected ₮0.00 from pot` must reject"
    );
    for zero_body in [
        "Hero collected 0 from pot",
        "Hero collected 0.00",
        "Hero collected 0",
    ] {
        assert!(
            run_hand(
                &cp_overlap
                    .replace("__BODY_COL__", zero_body)
                    .replace("__SUM_LINES__", "Seat 1: Hero won ₮4.00"),
                next_uid(),
            )
            .is_err(),
            "R16-P1-12 CoinPoker Cash `{zero_body}` must reject"
        );
    }
    let cp_native_fake_cpr = "\
CoinPoker Hand #2599161299: Tournament #43889, 100+10 Hold'em No Limit (10/20) 2026/05/01 12:00:00 GMT
Table 'CPR_43889 1' 2-max Seat #1 is the button
Seat 1: Hero (1000 in chips)
Seat 2: Villain (1000 in chips)
Hero: posts small blind 10
Villain: posts big blind 20
*** HOLE CARDS ***
Hero: calls 10
Villain: checks
*** FLOP *** [2c 7d 9h]
Villain: checks
Hero: checks
*** TURN *** [2c 7d 9h] [Jh]
Villain: checks
Hero: checks
*** RIVER *** [2c 7d 9h Jh] [4s]
Villain: checks
Hero: checks
*** SHOW DOWN ***
__CP_NATIVE_COL__
*** SUMMARY ***
Total pot 40 | Rake 0
Seat 1: Hero won (40)
";
    run_hand(&cp_native_fake_cpr.replace("__CP_NATIVE_COL__", "Hero collected 40"), next_uid())
        .expect("Option A native CoinPoker Hand # with valid Hero collected 40 must pass");
    for bad_col in ["Hero collected 0", "Hero: collected 0", "Hero: collected 999"] {
        assert!(
            run_hand(&cp_native_fake_cpr.replace("__CP_NATIVE_COL__", bad_col), next_uid()).is_err(),
            "Option A native CoinPoker Hand # with `{bad_col}` must reject"
        );
    }

    // R16-P1-13: CoinPoker single-use splash budget and non-folded gate.
    let cp_splash = "\
CoinPoker Hand #2599161301: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT
Table 'SplashR17' 2-max Seat #1 is the button
Seat 1: Hero (₮100.00 in chips)
Seat 2: Villain (₮100.00 in chips)
Hero: posts small blind ₮1.00
Villain: posts big blind ₮2.00
*** HOLE CARDS ***
SPLASH dropped ₮1.00
Hero: raises ₮2.00 to ₮3.00
Villain: folds
Uncalled bet (₮1.00) returned to Hero
Hero collected ₮4.00 from pot
*** SUMMARY ***
Total pot ₮4.00 | Rake ₮0.00
__SPLASH_SUM__
";
    run_hand(
        &cp_splash.replace("__SPLASH_SUM__", "Seat 1: Hero won ₮5.00"),
        next_uid(),
    )
    .expect("R16-P1-13 single splash winner must pass");
    assert!(
        run_hand(
            &cp_splash.replace("__SPLASH_SUM__", "Seat 1: Hero won ₮5.00\nSeat 2: Villain won ₮1.00"),
            next_uid(),
        )
        .is_err(),
        "R16-P1-13 multi-seat double splash claim must reject"
    );
    let cp_splash_inside = cp_splash
        .replace("Hero collected ₮4.00 from pot", "Hero collected ₮5.00 from pot")
        .replace("Total pot ₮4.00", "Total pot ₮5.00");
    run_hand(
        &cp_splash_inside.replace("__SPLASH_SUM__", "Seat 1: Hero won ₮5.00"),
        next_uid(),
    )
    .expect("R16-P1-13 splash inside collected control must pass");
    assert!(
        run_hand(
            &cp_splash_inside.replace("__SPLASH_SUM__", "Seat 1: Hero won ₮6.00"),
            next_uid(),
        )
        .is_err(),
        "R16-P1-13 splash double-dipped across body+summary must reject"
    );

    // R16-P1-14: CoinPoker cashouts must still reconcile summary claims.
    let cp_co_sum = "\
CoinPoker Hand #2599161401: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT
Table 'CpCoSum' 2-max Seat #1 is the button
Seat 1: P1 (₮100.00 in chips)
Seat 2: CpOutB (₮100.00 in chips)
P1: posts small blind ₮1.00
CpOutB: posts big blind ₮2.00
*** HOLE CARDS ***
P1: raises ₮99.00 to ₮100.00 and is all-in
CpOutB: calls ₮98.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
*** SHOW DOWN ***
P1: shows [As Ah]
CpOutB: shows [Ks Kh]
CpOutB: Receives Cashout (₮95.00) fee(₮0.00)
P1 collected ₮105.00 from pot
*** SUMMARY ***
Total pot ₮200.00 | Rake ₮0.00
__CO_SUM__
";
    run_hand(&cp_co_sum.replace("__CO_SUM__", "Seat 1: P1 won ₮105.00"), next_uid())
        .expect("R16-P1-14 consistent P1 won ₮105.00 must pass");
    run_hand(&cp_co_sum.replace("__CO_SUM__", "Seat 2: CpOutB won ₮95.00"), next_uid())
        .expect("R16-P1-14 consistent CpOutB cashout summary won ₮95.00 must pass");
    for bad_co_sum in ["Seat 1: P1 won ₮0.00", "Seat 1: P1 won ₮999.00"] {
        assert!(
            run_hand(&cp_co_sum.replace("__CO_SUM__", bad_co_sum), next_uid()).is_err(),
            "R16-P1-14 contradictory `{bad_co_sum}` with cashout must reject"
        );
    }

    // R16-P1-15: Explicit fee($0.00) must reject unexplained $199 settlement deficit even when body collect is $0 or absent.
    let ps_co_deficit = "\
PokerStars Hand #2599161501: Hold'em No Limit ($1/$2 USD) - 2026/05/01 12:00:00 ET
Table 'FeeZeroDeficit' 2-max Seat #1 is the button
Seat 1: P1 ($100 in chips)
Seat 2: CpOutB ($100 in chips)
P1: posts small blind $1
CpOutB: posts big blind $2
*** HOLE CARDS ***
P1: raises $99 to $100 and is all-in
CpOutB: calls $98 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
*** SHOW DOWN ***
P1: shows [As Ah]
CpOutB: shows [Ks Kh]
CpOutB: Receives Cashout ($1.00) fee($0.00)
__BODY_COLLECT__
*** SUMMARY ***
Total pot $200.00 | Rake $0.00
";
    assert!(
        run_hand(&ps_co_deficit.replace("__BODY_COLLECT__", "P1 collected $0.00 from pot"), next_uid())
            .is_err(),
        "R16-P1-15 cashout $1 fee($0) with P1 collected $0.00 must reject"
    );
    assert!(
        run_hand(&ps_co_deficit.replace("__BODY_COLLECT__", ""), next_uid()).is_err(),
        "R16-P1-15 cashout $1 fee($0) with absent P1 collected must reject"
    );
    assert!(
        run_hand(
            &ps_co_deficit
                .replace("PokerStars Hand #2599161501: Hold'em No Limit ($1/$2 USD) - 2026/05/01 12:00:00 ET", "Poker Hand #HD2599161502: Hold'em No Limit ($1/$2) - 2026/05/01 12:00:00")
                .replace("__BODY_COLLECT__", ""),
            next_uid(),
        )
        .is_err(),
        "R16-P1-15 GG cashout $1 fee($0) with missing winner collect must reject"
    );
    // Remaining gap <= 0 cashout with inflated fee (> payout/5 + 100) must reject.
    assert!(
        run_hand(
            &ps_co_deficit
                .replace("CpOutB: Receives Cashout ($1.00) fee($0.00)", "CpOutB: Receives Cashout ($1.50) fee($1.00)")
                .replace("__BODY_COLLECT__", "P1 collected $200.00 from pot"),
            next_uid(),
        )
        .is_err(),
        "R16-P1-15 remaining_gap<=0 inflated cashout fee must reject"
    );
}

#[test]
fn r18_domain1_r17_p1_01_to_18_and_p2_01_to_02_regressions() {
    let mut uid = 99_180_000u64;
    let mut next_uid = || {
        uid += 1;
        uid
    };
    let run_hand = |text: &str, id: u64| {
        pd_parsers::parse_hand_auto(text).and_then(|r| pd_model::canonicalize_and_verify(r, id, 1))
    };

    // R17-P1-01, P1-02, P1-03 & P2-02: 888 summary guards, conflicting hole cards, negated win.
    let e_tpl = "\
#Game No : 2599180001
***** 888poker Hand History for Game 2599180001 *****
$0.50/$1.00 Blinds No Limit Holdem - *** 10 11 2026 12:00:00
Table Clean888R18 6 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Rake ( $100 )
Seat 2: Villain ( $100 )
Rake posts small blind [$0.50]
Villain posts big blind [$1.00]
** Dealing down cards **
Dealt to Villain [ As Ah ]
Rake calls [$0.50]
Villain checks
** Dealing flop ** [ 2c, 7d, Jh ]
Villain bets [$1.00]
Rake folds
** Summary **
Villain collected [$2.00]
Total pot $2.00 | Rake $0.00
__TAIL__
";
    let e_sd_tpl = e_tpl;
    for bad_tail in [
        "Villain shows [As Ah] JP 999",
        "Rake is sitting out and JP 999",
        "Rake is sitting out and won999",
        "Ghost collected999",
    ] {
        assert!(
            run_hand(&e_tpl.replace("__TAIL__", bad_tail), next_uid()).is_err(),
            "R17-P1-01 `{bad_tail}` must reject"
        );
    }
    for bad_dnc in [
        "Villain did not collect.",
        "Villain did not collect: 0",
        "Villain did not collect: anything",
    ] {
        assert!(
            run_hand(&e_sd_tpl.replace("__TAIL__", bad_dnc), next_uid()).is_err(),
            "R17-P1-02 `{bad_dnc}` when Villain won must reject"
        );
    }
    for bad_shows in [
        "Villain shows [2d 3d]",
        "Villain shows [2c 7d]",
        "Villain shows [As Ah Kc]",
    ] {
        assert!(
            run_hand(&e_sd_tpl.replace("__TAIL__", bad_shows), next_uid()).is_err(),
            "R17-P1-03 conflicting/3-card `{bad_shows}` must reject"
        );
    }
    for ok_neg in [
        "Rake did not collect anything",
        "Rake did not win",
        "Rake did not win anything",
        "Rake did not show his hand and did not win",
    ] {
        run_hand(&e_sd_tpl.replace("__TAIL__", ok_neg), next_uid())
            .unwrap_or_else(|e| panic!("R17-P2-02 legitimate `{ok_neg}` must pass: {e:?}"));
    }
    assert!(
        run_hand(&e_sd_tpl.replace("__TAIL__", "Villain did not win"), next_uid()).is_err(),
        "R17-P2-02 Villain (winner) saying did not win must reject"
    );

    // R17-P1-04 & R17-P1-05 & R17-P1-19: iPoker XML nonzero status action, out-of-round action, missing SB.
    let xml_tpl = "\
<?xml version=\"1.0\" encoding=\"utf-8\"?>
<root><general><gametype>Holdem NL</gametype><tablename>IpR18</tablename><currency>EUR</currency><nickname>Hero</nickname><tablesize>2</tablesize></general>
<game gamecode=\"99180001\"><general><startdate>2026-12-15 18:00:00</startdate><smallblind>1</smallblind><bigblind>2</bigblind><players>
<player seat=\"1\" name=\"Hero\" chips=\"100\" dealer=\"1\" win=\"4\" bet=\"2\"/>
<player seat=\"2\" name=\"Villain\" chips=\"100\" dealer=\"0\" win=\"0\" bet=\"2\"/>
</players></general>
<round no=\"0\"><action no=\"1\" player=\"Hero\" type=\"1\" sum=\"1\"/><action no=\"2\" player=\"Villain\" type=\"2\" sum=\"2\"/></round>
<round no=\"1\"><cards type=\"Pocket\" player=\"Hero\">SA HK</cards><cards type=\"Pocket\" player=\"Villain\">CQ DK</cards><action no=\"3\" player=\"Hero\" type=\"3\" sum=\"1\"/><action no=\"4\" player=\"Villain\" type=\"4\" sum=\"0\"/><__EXTRA__/></round>
<round no=\"2\"><cards type=\"Flop\">C2 D7 H9</cards><action no=\"5\" player=\"Villain\" type=\"4\" sum=\"0\"/><action no=\"6\" player=\"Hero\" type=\"4\" sum=\"0\"/></round>
<round no=\"3\"><cards type=\"Turn\">CJ</cards><action no=\"7\" player=\"Villain\" type=\"4\" sum=\"0\"/><action no=\"8\" player=\"Hero\" type=\"4\" sum=\"0\"/></round>
<round no=\"4\"><cards type=\"River\">S4</cards><action no=\"9\" player=\"Villain\" type=\"4\" sum=\"0\"/><action no=\"10\" player=\"Hero\" type=\"4\" sum=\"0\"/></round>__OUTSIDE__
</game></root>";
    let ok_xml = xml_tpl
        .replace("<__EXTRA__/>", "")
        .replace("__OUTSIDE__", "");
    run_hand(&ok_xml, next_uid()).expect("clean XML control must pass");
    assert!(
        run_hand(
            &xml_tpl
                .replace("<__EXTRA__/>", "<action no=\"4\" player=\"Villain\" type=\"8\" sum=\"999\"/>")
                .replace("__OUTSIDE__", ""),
            next_uid(),
        )
        .is_err(),
        "R17-P1-04 seated type=8 sum=999 must reject"
    );
    assert!(
        run_hand(
            &xml_tpl
                .replace("<__EXTRA__/>", "")
                .replace("__OUTSIDE__", "<action no=\"11\" player=\"Ghost\" type=\"23\" sum=\"999\"/>"),
            next_uid(),
        )
        .is_err(),
        "R17-P1-05 action outside round must reject"
    );
    let no_sb_xml = ok_xml.replace("<smallblind>1</smallblind>", "");
    let parsed_no_sb = run_hand(&no_sb_xml, next_uid()).expect("R17-P1-19 missing <smallblind> must reconstruct SB");
    assert_eq!(parsed_no_sb.hand_rec.sb_units, 10_000, "R17-P1-19 must reconstruct sb=1 (10000 units)");

    // R17-P1-06: periods/colons before `pot` (`side: pot`, `side. pot`, `main. pot`, `main: pot`).
    let ps_s3 = "\
PokerStars Hand #2599180601: Hold'em No Limit ($1/$2 USD) - 2026/05/01 12:00:00 ET
Table 'PotQualR18' 6-max Seat #1 is the button
Seat 1: P1 ($10 in chips)
Seat 2: P2 ($20 in chips)
Seat 3: P3 ($20 in chips)
P1: posts small blind $1
P2: posts big blind $2
*** HOLE CARDS ***
P3: raises $18 to $20 and is all-in
P1: calls $9 and is all-in
P2: calls $18 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
*** SHOW DOWN ***
P1: shows [As Ah]
P2: shows [Ks Kh]
P3: shows [Qs Qd]
P1 collected $30.00 from main-pot
P2 collected $20.00 from __BUCKET__
*** SUMMARY ***
Total pot $50.00 Main pot $30.00. Side pot-1 $20.00. | Rake $0.00
";
    run_hand(&ps_s3.replace("__BUCKET__", "side-pot-1"), next_uid()).expect("clean S3 passes");
    for bad_b in ["side: pot", "side. pot", "side: pot-1", "main. pot", "main: pot"] {
        assert!(
            run_hand(&ps_s3.replace("__BUCKET__", bad_b), next_uid()).is_err(),
            "R17-P1-06 `{bad_b}` must reject"
        );
    }

    // R17-P1-07..12: Winamax / CoinPoker / WPN summary hardening.
    let wmx_tpl = "\
Winamax Poker - CashGame - HandId: #5313753531683990001-1-1797399001 - Holdem no limit (0.05€/0.10€) - 2026/05/01 12:00:00 UTC
Table 'WmxR18' 6-max Seat #1 is the button
Seat 1: Hero (100€)
Seat 2: Hero Bob (100€)
*** ANTE/BLINDS ***
Hero posts small blind 0.05€
Hero Bob posts big blind 0.10€
*** PRE-FLOP ***
Hero raises 2.95€ to 3€
Hero Bob calls 2.90€
*** FLOP *** [2c 7d 9h]
Hero Bob checks
Hero checks
*** TURN *** [2c 7d 9h] [Jh]
Hero Bob checks
Hero checks
*** RIVER *** [2c 7d 9h Jh] [4s]
Hero Bob checks
Hero checks
*** SHOW DOWN ***
Hero Bob shows [Kd Kc]
Hero shows [As Ah]
Hero collected 6€ from pot
*** SUMMARY ***
Total pot 6€ | No rake
__WSUM__
";
    run_hand(&wmx_tpl.replace("__WSUM__", "Seat 1: Hero won 6€"), next_uid()).expect("Wmx clean overlap control passes");
    for bad_ws in [
        "Seat\t256: Ghost won 999",
        "Seat\u{00a0}256: Ghost won 999",
        "Seat 1: Hero Bob, won 6€",
        "Seat 1: Hero Bob: won 6€",
        "Seat 1: Hero Ghost won 6€",
        "Seat 1: Hero won [999]",
        "Seat 1: Hero collected [999]",
        "Seat 1: Hero wins 999",
        "Seat 1: Hero won \u{2212}999",
        "Seat 1: Hero won (6€) EUR plus the side pot (999€)",
        "Seat 1: Hero won (6) € plus the side pot (999€)",
        "Seat 1: Hero won 6€ from the main pot, plus the side pot (999€)",
        "Seat 1: Hero won 6€ | Rake 999",
        "Seat 1: Hero won 6€ | Total pot 999",
        "Seat 1: Hero won 6 00€",
        "Seat 1: Hero won 6 0000€",
        "Seat 1: Hero won 6 99.00",
        "Seat 1: Hero won 6 00.00€",
        "Seat 1: Hero won 6€ 999€",
        "Seat 2: Ghost showed [2c 7d] and lost",
    ] {
        assert!(
            run_hand(&wmx_tpl.replace("__WSUM__", bad_ws), next_uid()).is_err(),
            "R17-P1-07..12 Winamax `{bad_ws}` must reject"
        );
    }

    // R17-P1-13, P1-14, P1-15: CoinPoker colon collected, unknown body recipient, sitting-out splash.
    let cp_cash = "\
CoinPoker Hand #2599181301: Hold'em No Limit (₮1.00/₮2.00) 2026/05/01 12:00:00 GMT
Table 'CpR18' 3-max Seat #1 is the button
Seat 1: Hero (₮100.00 in chips)
Seat 2: Villain (₮100.00 in chips)
Seat 3: Ghost (₮100.00 in chips) is sitting out
Hero: posts small blind ₮1.00
Villain: posts big blind ₮2.00
*** HOLE CARDS ***
SPLASH dropped ₮1.00
Hero: raises ₮2.00 to ₮3.00
Villain: folds
Uncalled bet (₮1.00) returned to Hero
__CP_BODY__
*** SUMMARY ***
Total pot ₮4.00 | Rake ₮0.00
__CP_SUM__
";
    for bad_colon in [
        "Hero: collected 0",
        "Hero: collected 0.00",
        "Hero: collected ₮0.00 from pot",
        "Hero: collected ₮999.00 from pot",
    ] {
        assert!(
            run_hand(
                &cp_cash
                    .replace("__CP_BODY__", bad_colon)
                    .replace("__CP_SUM__", "Seat 1: Hero won ₮4.00"),
                next_uid(),
            )
            .is_err(),
            "R17-P1-13 CoinPoker `{bad_colon}` must reject"
        );
    }
    assert!(
        run_hand(
            &cp_cash
                .replace("__CP_BODY__", "Hero collected ₮4.00 from pot\nGhost2 collected ₮999.00 from pot")
                .replace("__CP_SUM__", ""),
            next_uid(),
        )
        .is_err(),
        "R17-P1-14 unknown body recipient in CoinPoker must reject"
    );
    assert!(
        run_hand(
            &cp_cash
                .replace("__CP_BODY__", "Hero collected ₮4.00 from pot")
                .replace("__CP_SUM__", "Seat 1: Hero won ₮4.00\nSeat 3: Ghost won ₮1.00"),
            next_uid(),
        )
        .is_err(),
        "R17-P1-15 sitting-out Ghost claiming splash must reject"
    );

    // R17-P1-16, P1-17, P1-18: Cashout without fee, side-pot cashout deficit, PLO all-in cashout deficit.
    let ps_co_nofee = "\
PokerStars Hand #2599181601: Hold'em No Limit ($1/$2 USD) - 2026/05/01 12:00:00 ET
Table 'NoFeeCoR18' 2-max Seat #1 is the button
Seat 1: P1 ($100 in chips)
Seat 2: CpOutB ($100 in chips)
P1: posts small blind $1
CpOutB: posts big blind $2
*** HOLE CARDS ***
P1: raises $99 to $100 and is all-in
CpOutB: calls $98 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
*** SHOW DOWN ***
P1: shows [As Ah]
CpOutB: shows [Ks Kh]
CpOutB: Receives Cashout ($1.00)
__BODY__
*** SUMMARY ***
Total pot $200.00 | Rake $0.00
";
    assert!(
        run_hand(&ps_co_nofee.replace("__BODY__", "P1 collected $0.00 from pot"), next_uid()).is_err(),
        "R17-P1-16 omitted fee + $0 collect deficit must reject"
    );
    assert!(
        run_hand(&ps_co_nofee.replace("__BODY__", ""), next_uid()).is_err(),
        "R17-P1-16 omitted fee + missing collect deficit must reject"
    );

    let s3_co = ps_s3
        .replace(
            "P1 collected $30.00 from main-pot\nP2 collected $20.00 from __BUCKET__",
            "P1: Receives Cashout ($30.00) fee($0.00)\n__SIDE__",
        );
    assert!(
        run_hand(&s3_co.replace("__SIDE__", ""), next_uid()).is_err(),
        "R17-P1-17 main-pot cashout masking unpaid side pot must reject"
    );
    run_hand(&s3_co.replace("__SIDE__", "P2 collected $20.00 from side-pot-1"), next_uid())
        .expect("R17-P1-17 main-pot cashout + side-pot collect control must pass");

    let plo_co = "\
PokerStars Hand #2599181801: Omaha Pot Limit ($1/$2 USD) - 2026/05/01 12:00:00 ET
Table 'PloCashoutR18' 6-max Seat #1 is the button
Seat 1: P1 ($6 in chips)
Seat 2: CpOutB ($6 in chips)
P1: posts small blind $1
CpOutB: posts big blind $2
*** HOLE CARDS ***
P1: raises $4 to $6 and is all-in
CpOutB: calls $4 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [4s]
*** SHOW DOWN ***
P1: shows [As Ah 6c 8c]
CpOutB: shows [Ks Kh 3s 5s]
CpOutB: Receives Cashout ($1.00) fee($0.00)
__PLO_COL__
*** SUMMARY ***
Total pot $12.00 | Rake $0.00
";
    assert!(
        run_hand(&plo_co.replace("__PLO_COL__", ""), next_uid()).is_err(),
        "R17-P1-18 PLO unpaid winner pot deficit must reject"
    );
    run_hand(&plo_co.replace("__PLO_COL__", "P1 collected $11.00 from pot"), next_uid())
        .expect("R17-P1-18 PLO paid winner collect control must pass");

    // R17-P2-01: parse_units leading group 1..=3 digits & no leading zero before separator.
    assert_eq!(pd_model::parse_units("$123,456.00"), Some(1_234_560_000));
    assert_eq!(pd_model::parse_units("$1 000.00"), Some(10_000_000));
    assert_eq!(pd_model::parse_units("$0.00"), Some(0));
    for bad_num in ["$1234,567.00", "$1234 567.00", "$0000,012.00", "$0,012.00"] {
        assert_eq!(pd_model::parse_units(bad_num), None, "R17-P2-01 `{bad_num}` must be None");
    }

    // R18-P1-14..16, R18-P1-19: Side-pot cashout double-count, collect entitlement/bucket, ShortDeck Flush > FH, iPoker <tablecurrency>.
    let sd_co = "\
PokerStars Hand #2599190001: 6+ Hold'em No Limit ($1/$2 USD) - 2026/05/01 12:00:00 ET
Table 'ShortDeckCoR19' 6-max Seat #1 is the button
Seat 1: P1 ($100 in chips)
Seat 2: P2 ($100 in chips)
P1: posts small blind $1
P2: posts big blind $2
*** HOLE CARDS ***
P1: raises $99 to $100 and is all-in
P2: calls $98 and is all-in
*** FLOP *** [9h Jh Qh]
*** TURN *** [9h Jh Qh] [7s]
*** RIVER *** [9h Jh Qh 7s] [7d]
*** SHOW DOWN ***
P1: shows [Ah Kh]
P2: shows [9s 9c]
P1: Receives Cashout ($100.00) fee($0.00)
__SD_BODY__
*** SUMMARY ***
Total pot $200.00 | Rake $0.00
";
    run_hand(&sd_co.replace("__SD_BODY__", ""), next_uid())
        .expect("R18-P1-16 ShortDeck Flush beats Full House winner cashout must pass");
    assert!(
        run_hand(&sd_co.replace("__SD_BODY__", "P2 collected $10.00 from pot"), next_uid()).is_err(),
        "R18-P1-15/16 ShortDeck beaten Full House collecting when Flush cashed out must reject"
    );

    assert!(
        run_hand(
            &s3_co.replace("__SIDE__", "P2 collected $0.01 from side-pot-1"),
            next_uid(),
        )
        .is_err(),
        "R18-P1-14 main-pot winner cashout double-count masking $19.99 side-pot deficit must reject"
    );
    assert!(
        run_hand(
            &s3_co.replace("__SIDE__", "P3 collected $20.00 from side-pot-1"),
            next_uid(),
        )
        .is_err(),
        "R18-P1-15 beaten loser collecting side-pot-1 under cashout must reject"
    );
    assert!(
        run_hand(
            &s3_co.replace("__SIDE__", "P2 collected $20.00 from main-pot"),
            next_uid(),
        )
        .is_err(),
        "R18-P1-15 main-pot bucket collect when main winner cashed out and side unpaid must reject"
    );

    let table_usd_xml = ok_xml
        .replace("<currency>EUR</currency>", "<tablecurrency>USD</tablecurrency>")
        .replace("gamecode=\"99180001\"", "gamecode=\"99190002\"");
    let parsed_tusd = run_hand(&table_usd_xml, next_uid()).expect("R18-P1-19 iPoker <tablecurrency>USD</tablecurrency> control");
    assert_eq!(parsed_tusd.hand_rec.currency, Currency::Usd as u8, "R18-P1-19 must honor <tablecurrency>USD</tablecurrency>");
}
