use pd_model::{Currency, GameFormat};
use pd_parsers::tournament_meta::parse_tournament_buyin;
use pd_parsers::{apply_source_format_hint, parse_hand_auto};

fn gg(title: &str) -> String {
    format!(
        "Poker Hand #TM900001: Tournament #7001, {title} - Level1(50/100) - 2026/12/03 10:00:00
Table '7001 1' 6-max Seat #1 is the button
Seat 1: Ann (10,000 in chips)
Seat 2: Bob (10,000 in chips)
Bob: posts small blind 50
Ann: posts big blind 100
*** HOLE CARDS ***
Dealt to Ann [Ah Ad]
Bob: folds
Uncalled bet (50) returned to Ann
Ann collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
"
    )
}

fn hand(title: &str, file: Option<&str>) -> (GameFormat, i32, bool) {
    let mut h = parse_hand_auto(&gg(title)).expect("parse");
    if let Some(f) = file {
        apply_source_format_hint(f, &mut h);
    }
    (h.format, h.buyin_cents, h.buyin_known)
}

// PSG-103: a [Cash Drops] tag in a header with an explicit buy-in does not zero it.
#[test]
fn cash_drops_tag_with_paid_header_keeps_buyin_and_mtt() {
    let r = hand("Mega Sunday $50 [Cash Drops] Hold'em No Limit", None);
    assert_eq!(r, (GameFormat::Mtt, 5000, true));
}

// PSG-103: the same tag in the file name only does not zero a paid header either.
#[test]
fn cash_drops_file_name_keeps_paid_header_buyin() {
    for f in [
        "GG20261203-1234 - Mega Sunday $50 [Cash Drops].txt",
        "GG20261203 - Mega Sunday $50 [Cash_Drops].txt",
        "GG20261203-1234 - Mega Sunday $50 Flipout.txt",
    ] {
        let r = hand("Mega Sunday $50 Hold'em No Limit", Some(f));
        assert_eq!(r, (GameFormat::Mtt, 5000, true), "{f}");
    }
    let r = hand(
        "Mega Sunday $50 [Cash Drops] Hold'em No Limit",
        Some("GG20261203-1234 - Mega Sunday $50 [Cash Drops].txt"),
    );
    assert_eq!(r, (GameFormat::Mtt, 5000, true));
}

// PSG-103: real free events stay Flipout with a zero buy-in.
#[test]
fn free_flipout_and_cash_drop_events_stay_zero() {
    let r = hand("Daily $100,000 #ThanksGG Flipout Hold'em No Limit", None);
    assert_eq!(r, (GameFormat::Flipout, 0, true));
    let r = hand("Cash Drop Freeroll Hold'em No Limit", None);
    assert_eq!(r, (GameFormat::Flipout, 0, true));
    // No buy-in in the header: the file name may still mark a free cash drop event.
    let r = hand(
        "Mega Cash Drops Hold'em No Limit",
        Some("GG20261203 - Mega Cash Drops.txt"),
    );
    assert_eq!(r, (GameFormat::Flipout, 0, true));
}

// TMT-104: ' to ' in a non-satellite title keeps the buy-in.
#[test]
fn title_with_to_before_amount_keeps_buyin() {
    let p = parse_tournament_buyin("Road to Millions $10+$1");
    assert_eq!((p.buyin_cents, p.known, p.currency), (1100, true, Currency::Usd));
    let r = hand("Road to Millions $10+$1 Hold'em No Limit", None);
    assert_eq!((r.1, r.2), (1100, true));
}

// TMT-104: a game word at the start of the title keeps the buy-in after it.
#[test]
fn title_with_game_word_before_amount_keeps_buyin() {
    let r = hand("Omaha Series $10+$1 Pot Limit Omaha", None);
    assert_eq!((r.1, r.2), (1100, true));
    let p = parse_tournament_buyin("Mega Omaha Series $10+$1");
    assert_eq!((p.buyin_cents, p.known, p.currency), (1100, true, Currency::Usd));
    let p = parse_tournament_buyin("Special Hold'em Series $10+$1");
    assert_eq!((p.buyin_cents, p.known), (1100, true));
}

// TMT-104: satellites still ignore the target price.
#[test]
fn satellite_titles_still_ignore_target_price() {
    let p = parse_tournament_buyin("MEGA to $525 Bounty Hunters HR");
    assert!(!p.known);
    let p = parse_tournament_buyin("$55 MEGA to $525 Bounty Hunters HR");
    assert_eq!((p.buyin_cents, p.known), (5500, true));
}

// TMT-105: a guarantee amount followed by the word Guarantee is not the buy-in.
#[test]
fn guarantee_word_is_a_prize_qualifier() {
    let r = hand("Sunday $100,000 Guarantee $55 Hold'em No Limit", None);
    assert_eq!((r.1, r.2), (5500, true));
    let p = parse_tournament_buyin("Sunday $100,000 Guarantee $55");
    assert_eq!((p.buyin_cents, p.known), (5500, true));
}

// PSG-103 (round 2): a `Cash Drop` that is part of the event name, not a bracketed tag, is
// handled as before: a free flipout, whatever amount the title carries (values of v5.0.73).
#[test]
fn unbracketed_cash_drop_name_stays_free_flipout() {
    for t in [
        "Daily $5,000 Cash Drops",
        "$80,000 Bounty Hunters Series Cash Drop",
        "Cash Drops $5,000",
        "Mega $50 Cash Drops Hold'em",
        "Mega $50 [Cash Drops] Cash Drop",
        "Mega $50 (Cash Drops)",
        "Mega $50 [Cash Drops Special]",
        "Daily $5,000 Cash Drops $20 [Cash Drops]",
        "Road to Cash Drop $10+$1",
    ] {
        for full in [t.to_string(), format!("{t} Hold'em No Limit")] {
            assert_eq!(hand(&full, None), (GameFormat::Flipout, 0, true), "{full}");
            let p = parse_tournament_buyin(&full);
            assert_eq!((p.buyin_cents, p.known), (0, true), "{full}");
        }
    }
}

// PSG-103 (round 2): a game word cuts the title before `Cash Drop`, so the amount stays.
#[test]
fn unbracketed_cash_drop_after_game_word_keeps_v5073_reading() {
    for full in ["$80,000 Omaha Cash Drop", "$80,000 Omaha Cash Drop Hold'em No Limit"] {
        assert_eq!(hand(full, None), (GameFormat::Flipout, 8_000_000, true), "{full}");
    }
}

// PSG-103 (round 2): the bracketed tag in any letter case still yields to a paid buy-in.
#[test]
fn bracketed_cash_drop_tag_spellings_keep_paid_buyin() {
    for t in ["Mega $50 [Cash Drop]", "Mega $50 [CASH DROPS]", "Mega $50 [cash drops]"] {
        assert_eq!(hand(t, None), (GameFormat::Mtt, 5000, true), "{t}");
    }
}

// A game word before a freeroll / flipout / cash drop / step 0 / satellite marker must not make
// the fallback read an amount: these titles keep the buy-in they had before (unknown).
#[test]
fn game_word_before_marker_keeps_buyin_unknown() {
    let mut bad = Vec::new();
    for t in [
        "Omaha Freeroll $500",
        "Omaha Series $100 Freeroll",
        "Omaha Step 0 $5",
        "Omaha Mega Satellite to Sunday Million $11",
        "Omaha Qualifier to Main $100",
    ] {
        for full in [t.to_string(), format!("{t} Pot Limit Omaha")] {
            let r = hand(&full, None);
            if (r.1, r.2) != (0, false) {
                bad.push(format!("{full}: {r:?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

// The same for the Flipout names: format stays Flipout, the buy-in stays unknown.
#[test]
fn game_word_before_flipout_or_cash_drop_keeps_buyin_unknown() {
    let mut bad = Vec::new();
    for t in ["Omaha Flipout $50", "Omaha Cash Drop $50", "Omaha Cash Drops $50"] {
        let r = hand(t, None);
        if r != (GameFormat::Flipout, 0, false) {
            bad.push(format!("{t}: {r:?}"));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

// PartyPoker info lines without a `(Buyin ...)` part go through the same function.
#[test]
fn partypoker_title_without_buyin_part_keeps_unknown() {
    let mut bad = Vec::new();
    for t in [
        "MTT Freeroll $500",
        "Omaha Freeroll MTT $500",
        "MTT Guarantee $100,000 $55",
    ] {
        let hand = format!(
            "***** Hand History For Game 17964170574227ukmkx6b45o *****
30/60 Tourney Texas Holdem Game Table (NL) ({t} Tournament #424692901) - Fri Dec 04 15:43:53 EST 2026
Table (424692901) Table #1 (Real Money) -- Seat 1 is the button
Total number of players : 2/2
Seat 1: Bob (1000)
Seat 2: Hero (1000)
Bob posts small blind (30)
Hero posts big blind (60)
** Dealing down cards **
Dealt to Hero [ 8c, 8h ]
Bob folds
** Summary **
Main Pot: 90
Hero balance 1030, bet 60, collected 90, net +30
"
        );
        let h = parse_hand_auto(&hand).expect("parse");
        if (h.buyin_cents, h.buyin_known) != (0, false) {
            bad.push(format!("{t}: {:?}", (h.buyin_cents, h.buyin_known)));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

// Guards: the intended readings next to the fallback stay.
#[test]
fn game_word_fallback_still_reads_paid_buyin() {
    for t in [
        "Omaha Series $10+$1",
        "Hold'em Series $10+$1",
        "Road to Millions $10+$1",
    ] {
        let r = hand(t, None);
        assert_eq!((r.1, r.2), (1100, true), "{t}");
    }
    let r = hand("Omaha Sunday $100,000 Guarantee $55", None);
    assert_eq!((r.1, r.2), (5500, true));
    let p = parse_tournament_buyin("Omaha Sunday $100,000 Guarantee $55");
    assert_eq!((p.buyin_cents, p.known), (5500, true));
}

// A guarantee or prize pool amount after a game word is never the buy-in: the title is unknown,
// or the real price when it is named next to it.
#[test]
fn game_word_guarantee_amount_is_never_the_buyin() {
    // (title, the guarantee or prize pool amount in cents, the real price allowed besides unknown)
    let cases: [(&str, i32, Option<i32>); 7] = [
        ("Omaha Guarantee $100,000", 10_000_000, None),
        ("Omaha Sunday Million Guarantee $100,000", 10_000_000, None),
        ("Omaha Series $10 Gtd $5,000", 500_000, Some(1000)),
        ("Omaha Series $55 Guarantee $100,000", 10_000_000, Some(5500)),
        ("Omaha Series $11 Guarantee $50,000 Rebuy $11", 5_000_000, Some(1100)),
        ("Omaha Prize Pool $50,000 $55", 5_000_000, Some(5500)),
        ("Omaha Series $10+$1 Guarantee $50,000", 5_000_000, Some(1100)),
    ];
    let mut bad = Vec::new();
    for (t, guarantee, price) in cases {
        for full in [t.to_string(), format!("{t} Pot Limit Omaha")] {
            let r = hand(&full, None);
            let unknown = (r.1, r.2) == (0, false);
            let price_ok = price.is_some_and(|p| (r.1, r.2) == (p, true));
            if r.1 == guarantee || !(unknown || price_ok) {
                bad.push(format!("{full}: {r:?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

// A title with a guarantee word and a price: a known amount is the price, never the guarantee.
#[test]
fn game_word_guarantee_and_price_never_reads_the_guarantee() {
    let mut bad = Vec::new();
    for (t, price, guarantee) in [
        ("Omaha Series Guarantee $5,000 $10+$1", 1100, 500_000),
        ("Omaha Sunday Guarantee $100,000 $50+$5", 5500, 10_000_000),
        ("Omaha Series $10+$1 Guarantee $50,000 $5", 1100, 5_000_000),
        ("Omaha Sunday Guarantee $100,000 $55", 5500, 10_000_000),
    ] {
        let r = hand(t, None);
        let ok = (r.1, r.2) == (0, false) || (r.1, r.2) == (price, true);
        if r.1 == guarantee || !ok {
            bad.push(format!("{t}: {r:?}"));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

// An unsupported ISO currency code after the amounts keeps the buy-in unknown in the game-word
// fallback as it does for a title without a game word.
#[test]
fn game_word_fallback_unsupported_currency_is_unknown() {
    let mut bad = Vec::new();
    for t in [
        "Omaha Series $10+$1 AUD",
        "Hold'em Series $10+$1 AUD",
        "Omaha Series $11 AUD",
    ] {
        let r = hand(t, None);
        if (r.1, r.2) != (0, false) {
            bad.push(format!("{t}: {r:?}"));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

// Guards: supported currency codes and the price after a larger guarantee keep their reading.
#[test]
fn game_word_fallback_keeps_supported_currency_and_price_after_guarantee() {
    let r = hand("Omaha Series $10+$1 CAD", None);
    assert_eq!((r.1, r.2), (1100, true));
    for t in [
        "Omaha Sunday $100,000 Guarantee $55",
        "Omaha Sunday $100,000 Gtd $55",
    ] {
        let r = hand(t, None);
        assert_eq!((r.1, r.2), (5500, true), "{t}");
    }
    // No game word before the price: the read stays the one of the cut-free path.
    let r = hand("Sunday $100,000 Guarantee $55", None);
    assert_eq!((r.1, r.2), (5500, true));
}
