use pd_model::{parse_units, pf_flags, Currency, QuarantineReason, UNIT_SCALE};
use pd_parsers::archive::{
    stream_hands_and_summaries_from_zip_reader_in_dir, SourceRef,
};
use pd_parsers::parse_hand_auto;
use pd_parsers::tournament_meta::parse_tournament_buyin_with_context;
use std::io::{Cursor, Write as _};
use std::path::Path;

#[test]
fn v5080_tmt103_european_decimal_comma_units_and_buyin() {
    // Single comma with 1..=2 trailing digits and no dot -> European decimal separator
    assert_eq!(parse_units("9,50€"), Some(95_000));
    assert_eq!(parse_units("10,5€"), Some(105_000));
    assert_eq!(parse_units("€9,50"), Some(95_000));
    // Thousands comma (>= 3 trailing digits) MUST remain thousands separator
    assert_eq!(parse_units("1,500"), Some(1_500 * UNIT_SCALE));
    assert_eq!(parse_units("$1,234.50"), Some(123_450 * 100));

    let pb1 = parse_tournament_buyin_with_context("9,50€ NLH", Currency::Eur, true);
    assert!(pb1.known);
    assert_eq!(pb1.currency, Currency::Eur);
    assert_eq!(pb1.buyin_cents, 950);

    let pb2 = parse_tournament_buyin_with_context("€9,50+€0,50 KO", Currency::Eur, true);
    assert!(pb2.known);
    assert_eq!(pb2.currency, Currency::Eur);
    assert_eq!(pb2.buyin_cents, 1000);
}

#[test]
fn v5080_psg101_unsupported_pokerstars_variants_quarantined() {
    let variants = [
        "Hold'em Limit",
        "7 Card Stud Limit",
        "Razz Limit",
        "5 Card Draw Pot Limit",
        "Badugi Fixed Limit",
        "Omaha Hi/Lo Pot Limit",
        "8-Game Mix",
        "HORSE Limit",
    ];
    for variant in variants {
        let hh = format!(
            "PokerStars Hand #100200300:  {variant} ($1/$2 USD) - 2026/05/01 12:00:00 UTC\n\
             Table 'VarTest' 6-max Seat #1 is the button\n\
             Seat 1: Hero ($100 in chips)\n\
             Seat 2: Opp ($100 in chips)\n\
             Hero: posts small blind $1\n\
             Opp: posts big blind $2\n\
             *** HOLE CARDS ***\n\
             Dealt to Hero [As Ah]\n\
             Hero: folds\n\
             Opp collected $2 from pot\n\
             *** SUMMARY ***\n\
             Total pot $2 | Rake $0\n"
        );
        let err = parse_hand_auto(&hh)
            .expect_err(&format!("{variant} must be quarantined, never parsed as NLH"));
        assert!(
            matches!(err, QuarantineReason::ParseError(ref s) if s.contains("unsupported game variant")),
            "expected unsupported game variant ParseError for {variant}, got {err:?}"
        );
    }

    // Standard NLH and Pot Limit Omaha MUST continue to parse cleanly
    let nlh = "\
PokerStars Hand #100200301:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 UTC
Table 'NlhTest' 6-max Seat #1 is the button
Seat 1: Hero ($100 in chips)
Seat 2: Opp ($100 in chips)
Hero: posts small blind $0.50
Opp: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [As Ah]
Hero: folds
Uncalled bet ($0.50) returned to Opp
Opp collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0
";
    assert!(parse_hand_auto(nlh).is_ok());
}

#[test]
fn v5080_psg102_stakes_parens_skips_stack_ratio_and_keeps_cap_cash() {
    let tourney = "\
PokerStars Hand #200300401: Tournament #555666, $10+$1 USD Hold'em No Limit - (1/2 stack) - Level I (25/50) - 2026/05/01 12:00:00 UTC
Table '555666 1' 6-max Seat #1 is the button
Seat 1: Hero (5000 in chips)
Seat 2: Opp (5000 in chips)
Hero: posts small blind 25
Opp: posts big blind 50
*** HOLE CARDS ***
Dealt to Hero [As Ah]
Hero: folds
Uncalled bet (25) returned to Opp
Opp collected 50 from pot
*** SUMMARY ***
Total pot 50 | Rake 0
";
    let parsed_t = parse_hand_auto(tourney).expect("tournament (1/2 stack) must skip stack parens");
    assert_eq!(parsed_t.sb_units, 250_000);
    assert_eq!(parsed_t.bb_units, 500_000);

    let cap_cash = "\
PokerStars Hand #200300402:  Hold'em No Limit ($0.50/$1.00 - $20 Cap - USD) - 2026/05/01 12:00:00 UTC
Table 'CapTest' 6-max Seat #1 is the button
Seat 1: Hero ($20 in chips)
Seat 2: Opp ($20 in chips)
Hero: posts small blind $0.50
Opp: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [As Ah]
Hero: folds
Uncalled bet ($0.50) returned to Opp
Opp collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0
";
    let parsed_c = parse_hand_auto(cap_cash).expect("$20 Cap cash header must parse cleanly");
    assert_eq!(parsed_c.sb_units, 5000);
    assert_eq!(parsed_c.bb_units, 10_000);
}

#[test]
fn v5080_psg104_cashout_insurance_player_nick_no_phantom_fee_forgiveness() {
    for nick in ["InsurancePro", "CashoutKing", "CashedOutHero"] {
        let broken_hand = format!(
            "Poker Hand #HD12345678: Hold'em No Limit ($1/$2) - 2026/05/01 12:00:00\n\
             Table 'Rush & Cash 1' 6-max Seat #1 is the button\n\
             Seat 1: {nick} ($200 in chips)\n\
             Seat 2: Villain ($200 in chips)\n\
             {nick}: posts small blind $1\n\
             Villain: posts big blind $2\n\
             *** HOLE CARDS ***\n\
             Dealt to {nick} [As Ah]\n\
             {nick}: raises $198 to $200 and is all-in\n\
             Villain: calls $198\n\
             *** FLOP *** [2c 7d 9s]\n\
             *** TURN *** [2c 7d 9s] [Jh]\n\
             *** RIVER *** [2c 7d 9s Jh] [4c]\n\
             *** SHOWDOWN ***\n\
             {nick}: shows [As Ah]\n\
             Villain: shows [Kc Qd]\n\
             *** SUMMARY ***\n\
             Total pot $400 | Rake $0\n"
        );
        // Zero `collected` and zero real cashout event -> must keep `cashout_fee_units == 0` and quarantine on canonicalize!
        let parsed = parse_hand_auto(&broken_hand)
            .expect("GG raw parser builds hand before chip conservation verify");
        assert_eq!(parsed.cashout_fee_units, 0, "nickname {nick} must not forge cashout_fee_units");
        let err = pd_model::canonicalize_and_verify(parsed, 1, 1)
            .expect_err("hand missing collect must quarantine despite cashout/insurance in nick");
        assert!(
            matches!(err, QuarantineReason::ChipImbalance { .. }),
            "unexpected reason for {nick}: {err:?}"
        );
    }
}

#[test]
fn v5080_p8c101_888_cash_short_allin_exact_bb_preserves_stakes() {
    let hh = "\
#Game No : 1234567890
***** 888poker Hand History for Game 1234567890 *****
$0.10/$0.25 Blinds No Limit Holdem - *** 01 05 2026 12:00:00
Table Prague 6 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Hero ( $10.00 )
Seat 2: ShortBB ( $0.25 )
Hero posts small blind [$0.10]
ShortBB posts big blind [$0.25]
** Dealing down cards **
Dealt to Hero [ As Kh ]
Hero calls [$0.15]
** Dealing flop ** [ 2c, 7d, 9s ]
** Dealing turn ** [ Qc ]
** Dealing river ** [ 3h ]
** Summary **
Hero did not collect anything
ShortBB collected [ $0.50 ]
";
    let parsed = parse_hand_auto(hh).expect("888 cash hand with BB all-in at exact $0.25");
    assert_eq!(parsed.sb_units, 1000);
    assert_eq!(parsed.bb_units, 2500);
}

#[test]
fn v5080_p8c102_coinpoker_hero_nick_and_multi_dealt_never_double_hero() {
    // 1. Opponent literally named `Hero` while hole cards are hidden
    let nick_only = "\
CoinPoker Hand #77889900: Hold'em No Limit (100/200) 2026/05/01 12:00:00 GMT
Table 'NL200' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: RealPlayer (10000 in chips)
Hero: posts small blind 100
RealPlayer: posts big blind 200
*** HOLE CARDS ***
Hero: folds
Uncalled bet (100) returned to RealPlayer
RealPlayer collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
";
    let p1 = parse_hand_auto(nick_only).expect("CoinPoker parse with literal Hero nick");
    assert!(p1.seats.iter().all(|s| !s.is_hero), "unexposed literal Hero nick must NOT be IS_HERO");
    let c1 = pd_model::canonicalize_and_verify(p1, 1, 1).unwrap();
    assert!(c1.players.iter().all(|p| (p.rec.preflop_flags & pf_flags::IS_HERO) == 0));

    // 2. Multiple `Dealt to X [cards]` exposed lines -> ambiguously multi-dealt, zero IS_HERO
    let multi_dealt = "\
CoinPoker Hand #77889901: Hold'em No Limit (100/200) 2026/05/01 12:00:00 GMT
Table 'NL200' 6-max Seat #1 is the button
Seat 1: Alice (10000 in chips)
Seat 2: Bob (10000 in chips)
Alice: posts small blind 100
Bob: posts big blind 200
*** HOLE CARDS ***
Dealt to Alice [As Kh]
Dealt to Bob [Qd Qc]
Alice: folds
Uncalled bet (100) returned to Bob
Bob collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
";
    let p2 = parse_hand_auto(multi_dealt).expect("CoinPoker multi-dealt hand");
    let hero_count = p2.seats.iter().filter(|s| s.is_hero).count();
    assert_eq!(hero_count, 0, "multi-dealt CoinPoker hand must mark 0 IS_HERO seats");
}

#[test]
fn v5080_pwc103_wpn_invalid_timestamp_quarantined() {
    let hh = "\
Game started at: not-a-valid-date
Game ID: 9988776655 1/2 Hold'em (No Limit)
Seat 1 is the button
Seat 1: Hero (200)
Seat 2: Opp (200)
Player Hero posts small blind (1)
Player Opp posts big blind (2)
*** HOLE CARDS ***
Dealt to Hero [As Ah]
Hero folds
Opp does not show cards
Opp wins $3
";
    let err = parse_hand_auto(hh).expect_err("WPN hand with bad timestamp must quarantine");
    assert!(
        matches!(err, QuarantineReason::ParseError(_)),
        "expected ParseError for invalid WPN date, got {err:?}"
    );
}

#[test]
fn v5080_imp103_encrypted_zip_entry_reports_password_protected() {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zw.start_file("secret.txt", opts).unwrap();
        zw.write_all(b"PokerStars Hand #1").unwrap();
        zw.finish().unwrap();
    }
    let mut raw = buf.into_inner();
    // Flip general purpose bit 0 (encrypted) in local file header (PK\x03\x04) and central directory (PK\x01\x02)
    for i in 0..raw.len().saturating_sub(12) {
        if &raw[i..i + 4] == b"PK\x03\x04" {
            raw[i + 6] |= 0x01;
        } else if &raw[i..i + 4] == b"PK\x01\x02" {
            raw[i + 8] |= 0x01;
        }
    }

    let mut errs = Vec::new();
    let _ = stream_hands_and_summaries_from_zip_reader_in_dir(
        Cursor::new(raw),
        Path::new("encrypted_pack.zip"),
        None,
        0,
        None,
        None,
        &mut |_s: &SourceRef, _h: String| {},
        &mut |_sum| {},
        &mut |label: &str, err: &std::io::Error| {
            errs.push(format!("{label}: {err}"));
        },
    );
    assert!(
        errs.iter().any(|m| m.to_ascii_lowercase().contains("archive is password protected")),
        "expected normalized 'archive is password protected' message, got {errs:?}"
    );
}

#[test]
fn v5092_psp105_extended_currencies_and_suffix_cap() {
    for (idx, (paren, sb_exp, bb_exp, pre)) in [
        ("0.50€/1.00€ - 20€ Cap - EUR", 5_000i64, 10_000i64, ("0.50€", "1.00€", "20€")),
        ("1/2 CHP", 10_000, 20_000, ("1", "2", "100")),
        ("5/10 USDC", 50_000, 100_000, ("5", "10", "500")),
    ]
    .iter()
    .enumerate()
    {
        let hh = format!(
            "PokerStars Hand #99900{idx}:  Hold'em No Limit ({paren}) - 2026/05/01 12:00:00 UTC\n\
             Table 'ExtCur{idx}' 6-max Seat #1 is the button\n\
             Seat 1: Hero ({} in chips)\n\
             Seat 2: Opp ({} in chips)\n\
             Hero: posts small blind {}\n\
             Opp: posts big blind {}\n\
             *** HOLE CARDS ***\n\
             Dealt to Hero [As Ah]\n\
             Hero: folds\n\
             Uncalled bet ({}) returned to Opp\n\
             Opp collected {} from pot\n\
             *** SUMMARY ***\n\
             Total pot {} | Rake 0\n",
            pre.2, pre.2, pre.0, pre.1, pre.0, pre.1, pre.1
        );
        let parsed = parse_hand_auto(&hh)
            .unwrap_or_else(|e| panic!("failed to parse header ({paren}): {e:?}"));
        assert_eq!(parsed.sb_units, *sb_exp, "sb mismatch for {paren}");
        assert_eq!(parsed.bb_units, *bb_exp, "bb mismatch for {paren}");
    }
}
