//! Regression tests for `AutopilotPoker` (Cash, Spins/`BlastSpin`, MTT/PKO) and arbitrary world
//! currencies beyond the 8 dedicated `Currency` variants.

use pd_model::{canonicalize_and_verify, Currency, GameFormat, Room, UNIT_SCALE};
use pd_parsers::archive::split_hands_str;
use pd_parsers::parse_hand_auto;
use pd_parsers::tournament_meta::{
    extract_tournament_buyin_raw_from_raw, reclassify_raw_header,
};

fn autopilot_cash(sym: &str, code: &str, table_suffix: &str) -> String {
    let iso_tail = if code.is_empty() {
        String::new()
    } else {
        format!(" {code}")
    };
    format!(
        "AutopilotPoker Hand #7743903093000001:  Hold'em No Limit ({sym}5.00/{sym}10.00{iso_tail}) - 2026/12/26 19:01:24 ET\n\
Table 'Autopilot-{table_suffix}-1000' 6-max Seat #1 is the button\n\
Seat 1: Hero ({sym}1000.00 in chips)\n\
Seat 2: Villain ({sym}1000.00 in chips)\n\
Hero: posts small blind {sym}5.00\n\
Villain: posts big blind {sym}10.00\n\
*** HOLE CARDS ***\n\
Dealt to Hero [5c As]\n\
Hero: raises {sym}20.00 to {sym}30.00\n\
Villain: calls {sym}20.00\n\
*** FLOP *** [7d 3c 8h]\n\
Hero: bets {sym}39.60\n\
Villain: folds\n\
Uncalled bet ({sym}39.60) returned to Hero\n\
Hero collected {sym}59.10 from pot\n\
*** SUMMARY ***\n\
Total pot {sym}60.00 | Rake {sym}0.90\n\
Board [7d 3c 8h]\n\
Seat 1: Hero (button) collected ({sym}59.10)\n\
Seat 2: Villain (big blind) folded\n"
    )
}

fn autopilot_spin(sym: &str, code: &str) -> String {
    let iso_tail = if code.is_empty() {
        String::new()
    } else {
        format!(" {code}")
    };
    format!(
        "AutopilotPoker Hand #1115843711000001: Tournament #8774359739, {sym}4900.00+{sym}100.00{iso_tail} Hold'em No Limit - Level I (10/20) - 2026/12/26 19:05:29 ET\n\
Table '8774359739 1' 3-max Seat #1 is the button\n\
Seat 1: Hero (300 in chips)\n\
Seat 2: Murilo01 (300 in chips)\n\
Seat 3: lund_se (300 in chips)\n\
Hero: posts the ante 2\n\
Murilo01: posts the ante 2\n\
lund_se: posts the ante 2\n\
Murilo01: posts small blind 10\n\
lund_se: posts big blind 20\n\
*** HOLE CARDS ***\n\
Dealt to Hero [6c 9d]\n\
Hero: folds\n\
Murilo01: calls 10\n\
lund_se: raises 40 to 60\n\
Murilo01: folds\n\
Uncalled bet (40) returned to lund_se\n\
lund_se collected 46 from pot\n\
*** SUMMARY ***\n\
Total pot 46 | Rake 0\n\
Seat 1: Hero (button) folded\n\
Seat 2: Murilo01 (small blind) folded\n\
Seat 3: lund_se (big blind) collected (46)\n"
    )
}

fn autopilot_pko(sym: &str, code: &str) -> String {
    let iso_tail = if code.is_empty() {
        String::new()
    } else {
        format!(" {code}")
    };
    format!(
        "AutopilotPoker Hand #7171739252000025: Tournament #3355930525, {sym}237.50+{sym}237.50+{sym}25.00{iso_tail} Hold'em No Limit - Level IV (150/300) - 2026/12/26 19:00:16 ET\n\
Table '3355930525 1' 6-max Seat #1 is the button\n\
Seat 1: Hero (3607 in chips, {sym}214.93 bounty)\n\
Seat 2: Valeriya (15047 in chips, {sym}214.93 bounty)\n\
Hero: posts the ante 60\n\
Valeriya: posts the ante 60\n\
Hero: posts small blind 150\n\
Valeriya: posts big blind 300\n\
*** HOLE CARDS ***\n\
Dealt to Hero [Ah Qs]\n\
Hero: raises 3397 to 3547 and is all-in\n\
Valeriya: calls 3247\n\
*** FLOP *** [8s 3d 7c]\n\
*** TURN *** [8s 3d 7c] [7s]\n\
*** RIVER *** [8s 3d 7c 7s] [Qc]\n\
*** SHOW DOWN ***\n\
Hero: shows [Ah Qs]\n\
Valeriya: shows [Kh Kd]\n\
Valeriya collected 7214 from pot\n\
Valeriya wins {sym}107.47 for eliminating Hero and their own bounty increases by {sym}107.46\n\
*** SUMMARY ***\n\
Total pot 7214 | Rake 0\n\
Board [8s 3d 7c 7s Qc]\n\
Seat 1: Hero (button) showed [Ah Qs] and lost\n\
Seat 2: Valeriya (big blind) showed [Kh Kd] and won (7214)\n"
    )
}

#[test]
fn autopilot_cash_spin_pko_and_table_prefix_routing() {
    let cash = parse_hand_auto(&autopilot_cash("₽", "RUB", "RUB")).expect("cash parses");
    assert_eq!(cash.room, Room::AutopilotPoker);
    assert_eq!(cash.format, GameFormat::Cash);
    assert_eq!(cash.currency, Currency::Rub);
    assert_eq!((cash.sb_units, cash.bb_units), (5 * UNIT_SCALE, 10 * UNIT_SCALE));
    let ch = canonicalize_and_verify(cash, 1, 1).expect("cash verifies");
    assert_eq!(ch.accounting.imbalance_units, 0);

    let spin_raw = autopilot_spin("₽", "RUB");
    let spin = parse_hand_auto(&spin_raw).expect("spin parses");
    assert_eq!(spin.room, Room::AutopilotPoker);
    assert_eq!(spin.format, GameFormat::BlastSpin);
    assert_eq!(spin.buyin_currency, Currency::Rub);
    assert_eq!(spin.buyin_cents, 500_000);
    let spin_ch = canonicalize_and_verify(spin, 2, 1).expect("spin verifies");
    assert_eq!(spin_ch.accounting.imbalance_units, 0);
    // Reclassification keeps BlastSpin (never reverts to Mtt)
    assert!(reclassify_raw_header(Room::AutopilotPoker, &spin_raw, &spin_ch.hand_rec).is_none());

    let pko = parse_hand_auto(&autopilot_pko("₽", "RUB")).expect("pko parses");
    assert_eq!(pko.room, Room::AutopilotPoker);
    assert_eq!(pko.format, GameFormat::Pko);
    assert_eq!(pko.buyin_currency, Currency::Rub);
    assert_eq!((pko.buyin_cents, pko.bounty_pool_cents), (50_000, 23_750));
    assert_eq!(pko.seats[0].bounty, 2_149_300);
    let pko_ch = canonicalize_and_verify(pko, 3, 1).expect("pko verifies");
    assert_eq!(pko_ch.accounting.imbalance_units, 0);

    // PokerStars-header export with `Table 'Autopilot-...'` routes to AutopilotPoker
    let ps_prefixed = autopilot_cash("₽", "RUB", "RUB")
        .replace("AutopilotPoker Hand #", "PokerStars Hand #");
    let routed = parse_hand_auto(&ps_prefixed).expect("prefixed hand parses");
    assert_eq!(routed.room, Room::AutopilotPoker);

    // Embedded splitting must keep the full `AutopilotPoker Hand #` prefix (never slice to `Poker Hand #`)
    let glued = format!(
        "{}Seat 2: Villain (big blind) folded{}",
        autopilot_cash("₽", "RUB", "RUB").trim_end(),
        autopilot_spin("₽", "RUB")
    );
    let split = split_hands_str(&glued);
    assert_eq!(split.len(), 2, "{split:?}");
    assert!(split[0].starts_with("AutopilotPoker Hand #7743903093000001"));
    assert!(split[1].starts_with("AutopilotPoker Hand #1115843711000001"));
}

#[test]
fn arbitrary_world_currencies_parse_and_never_mislabel_as_usd() {
    let cases = [
        ("₽", "RUB", Currency::Rub, true),
        ("$", "USD", Currency::Usd, true),
        ("€", "EUR", Currency::Eur, true),
        ("₮", "USDT", Currency::Usdt, true),
        ("₴", "UAH", Currency::Other, false),
        ("₸", "KZT", Currency::Other, false),
        ("₺", "TRY", Currency::Other, false),
        ("zł", "PLN", Currency::Other, false),
        ("kr ", "SEK", Currency::Other, false),
        ("CHF ", "CHF", Currency::Other, false),
        ("₹", "INR", Currency::Other, false),
        ("¥", "JPY", Currency::Other, false),
        ("₩", "KRW", Currency::Other, false),
        ("₪", "ILS", Currency::Other, false),
        ("฿", "THB", Currency::Other, false),
        ("₾", "GEL", Currency::Other, false),
        ("A$", "AUD", Currency::Other, false),
        ("MX$", "MXN", Currency::Other, false),
        ("Kč", "CZK", Currency::Other, false),
        ("Ft", "HUF", Currency::Other, false),
    ];

    for (sym, code, expected_cur, expect_buyin_known) in cases {
        let cash_text = autopilot_cash(sym, code, "WORLD");
        let cash = parse_hand_auto(&cash_text)
            .unwrap_or_else(|e| panic!("cash {code} ({sym}) failed to parse: {e}"));
        assert_eq!(cash.room, Room::AutopilotPoker, "cash room {code}");
        assert_eq!(cash.currency, expected_cur, "cash currency {code} ({sym})");
        assert_eq!(cash.bb_units, 10 * UNIT_SCALE, "cash bb {code}");
        let cash_ch = canonicalize_and_verify(cash, 10, 1)
            .unwrap_or_else(|e| panic!("cash {code} ({sym}) failed verify: {e}"));
        assert_eq!(cash_ch.accounting.imbalance_units, 0, "cash balance {code}");

        let spin_text = autopilot_spin(sym, code);
        let spin = parse_hand_auto(&spin_text)
            .unwrap_or_else(|e| panic!("spin {code} ({sym}) failed to parse: {e}"));
        assert_eq!(spin.room, Room::AutopilotPoker, "spin room {code}");
        assert_eq!(spin.format, GameFormat::BlastSpin, "spin format {code}");
        assert_eq!(spin.buyin_known, expect_buyin_known, "spin buyin_known {code}");
        if expect_buyin_known {
            assert_eq!(spin.buyin_currency, expected_cur, "spin buyin_cur {code}");
            assert_eq!(spin.buyin_cents, 500_000, "spin buyin_cents {code}");
        }
        canonicalize_and_verify(spin, 11, 1)
            .unwrap_or_else(|e| panic!("spin {code} ({sym}) failed verify: {e}"));

        let pko_text = autopilot_pko(sym, code);
        let pko = parse_hand_auto(&pko_text)
            .unwrap_or_else(|e| panic!("pko {code} ({sym}) failed to parse: {e}"));
        assert_eq!(pko.room, Room::AutopilotPoker, "pko room {code}");
        assert_eq!(pko.format, GameFormat::Pko, "pko format {code}");
        assert_eq!(pko.buyin_known, expect_buyin_known, "pko buyin_known {code}");
        assert_eq!(pko.seats[0].bounty, 2_149_300, "pko bounty {code} ({sym})");
        let bi_raw = extract_tournament_buyin_raw_from_raw(Room::AutopilotPoker, &pko_text);
        assert!(bi_raw.is_some(), "pko buyin raw missing for {code} ({sym})");
        canonicalize_and_verify(pko, 12, 1)
            .unwrap_or_else(|e| panic!("pko {code} ({sym}) failed verify: {e}"));
    }

    // Even WITHOUT trailing ISO code, unlisted currency symbols must stay `Currency::Other` and
    // must NOT falsely report `buyin_known = true` as USD.
    for sym in ["₴", "₸", "₺", "zł", "₹", "₩", "₪", "฿", "₾", "A$", "MX$", "Kč", "Ft"] {
        let cash = parse_hand_auto(&autopilot_cash(sym, "", "NOSO"))
            .unwrap_or_else(|e| panic!("no-ISO cash {sym} failed: {e}"));
        assert_eq!(cash.currency, Currency::Other, "no-ISO cash {sym} must be Other");
        let pko = parse_hand_auto(&autopilot_pko(sym, ""))
            .unwrap_or_else(|e| panic!("no-ISO pko {sym} failed: {e}"));
        assert!(!pko.buyin_known, "no-ISO pko {sym} must not claim USD buyin");
    }

    // Trailing-suffix cash blinds like `(5.00 zł/10.00 zł PLN)` and `(5/10 kr SEK)`
    let trailing_pln = autopilot_cash("₽", "RUB", "PLN")
        .replace("(₽5.00/₽10.00 RUB)", "(5.00 zł/10.00 zł PLN)")
        .replace('₽', "zł");
    let tp = parse_hand_auto(&trailing_pln).expect("trailing zł parses");
    assert_eq!(tp.currency, Currency::Other);
    assert_eq!((tp.sb_units, tp.bb_units), (5 * UNIT_SCALE, 10 * UNIT_SCALE));
    canonicalize_and_verify(tp, 20, 1).expect("trailing zł verifies");
}
