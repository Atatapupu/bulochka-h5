use pd_model::{
    ActionKind, BoardSet, Currency, GameFormat, GameType, HandRec, RawParsedHand, Room,
};
use pd_parsers::group_a::ps_common::extract_header_timestamp;
use pd_parsers::tournament_meta::{
    parse_gg_tournament_summary, parse_tournament_buyin, reclassify_raw_header_with_source,
};
use pd_parsers::{apply_source_hint_kind, parse_hand_auto, SourceFormatHint};

fn blank_hand_rec(format: GameFormat) -> HandRec {
    HandRec {
        hand_uid: 0,
        dedup_key: 0,
        timestamp_utc: 0,
        sb_units: 0,
        bb_units: 0,
        ante_units: 0,
        straddle_units: 0,
        rake_units: 0,
        splash_units: 0,
        event_offset: 0,
        upload_id: 0,
        flags: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        event_count: 0,
        tournament_level: 0,
        room_id: 0,
        game_type: 0,
        format: format as u8,
        currency: 0,
        table_max: 0,
        n_players: 0,
        button_seat: 0,
        num_boards: 0,
        board_lens: [0; 3],
        buyin_currency: 0,
        boards: [0xFF; 15],
        _pad1: 0,
        board_texture_bits: 0,
        raw_entry_idx: 0,
    }
}

#[test]
fn v5078_k01_wpn_out_of_turn_live_post_anchored_to_first_bb() {
    // Seat 4 posts out-of-turn live $1 after SB (seat 2) and BB (seat 3).
    // Synthesized fold for Hero (seat 5, UTG) MUST occur BEFORE seat 6 raises, anchored to seat 3 (first BB).
    let hh = "\
Hand #1001 - Holdem(No Limit) - $0.50/$1.00 - 2026/05/01 12:00:00 UTC
Table 'Test' 6-max Seat #1 is the button
Seat 1: Btn ($100.00)
Seat 2: Sb ($100.00)
Seat 3: Bb ($100.00)
Seat 4: Poster ($100.00)
Seat 5: Utg ($100.00)
Seat 6: Raiser ($100.00)
Sb posts the small blind $0.50
Bb posts the big blind $1.00
Poster posts $1.00
*** HOLE CARDS ***
Raiser raises $2.50 to $2.50
Btn folds
Sb folds
Bb folds
Poster folds
Uncalled bet ($1.50) returned to Raiser
Raiser collected $3.50 from pot
*** SUMMARY ***
Total pot $3.50 | Rake $0.00
";
    let parsed = parse_hand_auto(hh).expect("parse WPN hand with out-of-turn bare post");
    let fold_utg_pos = parsed
        .events
        .iter()
        .position(|e| e.actor_seat == 5 && e.action == ActionKind::Fold && e.synthesized)
        .expect("synthesized fold for seat 5");
    let raise_pos = parsed
        .events
        .iter()
        .position(|e| e.actor_seat == 6 && e.action == ActionKind::Raise)
        .expect("raise by seat 6");
    assert!(
        fold_utg_pos < raise_pos,
        "synthesized UTG fold must precede seat 6 raise (got fold={fold_utg_pos} vs raise={raise_pos})"
    );
}

#[test]
fn v5078_k11_guarantee_word_orders_spellings_and_satellites() {
    // Both word orders around Guarantee / Gtd / Prize Pool keep smaller buy-in
    for title in [
        "Sunday $55 Guarantee $100,000",
        "Sunday $100,000 Guarantee $55",
        "Sunday Special $55 Gtd $100,000",
        "WSOP Omaha Series $55 Guarantee of $50,000",
        "WSOP Omaha Series $55 GTD. $50,000",
        "WSOP Omaha Series $55 Guarantee - $50,000",
        "WSOP Omaha Series $55 Prize Money $50,000",
        "WSOP Omaha Series $55 Guaranteed Prize $50,000",
        "WSOP Omaha Sunday $100K Guarantee $55",
        "WSOP Omaha Sunday $1M Guarantee $55",
        "WSOP Omaha Sunday $100,000 Guarantee $50+$5",
    ] {
        let pb = parse_tournament_buyin(title);
        assert!(pb.known, "must parse buyin for '{title}', got {pb:?}");
        assert_eq!(pb.buyin_cents, 5500, "wrong buyin for '{title}': {pb:?}");
        assert_eq!(pb.currency, Currency::Usd, "wrong currency for '{title}'");
    }

    // Guarantees / shorthand events without buy-in stay unknown
    for unknown in [
        "Omaha Guarantee $100,000",
        "SCOOP 12-M Guarantee $100,000",
        "Mystery Bounty $250K Guaranteed",
        "Ticket to Main Event $109",
        "Seat to Sunday Million $5.50",
        "WSOP Omaha Series Free Roll $50",
    ] {
        let pb = parse_tournament_buyin(unknown);
        assert!(!pb.known, "title '{unknown}' must remain unknown, got {pb:?}");
    }

    // Non-satellite 'to' keeps buy-in
    let rtm = parse_tournament_buyin("Road to Millions $10+$1");
    assert!(rtm.known);
    assert_eq!(rtm.buyin_cents, 1100);

    // Cash Drops paid event retains GG buyin over FlipoutFree filename hint
    let paid_cd = parse_tournament_buyin("Bounty Hunters $54 [Cash Drops]");
    assert!(paid_cd.known);
    assert_eq!(paid_cd.buyin_cents, 5400);

    let mut gg_hand = RawParsedHand {
        room: Room::GGPoker,
        room_hand_id: "cd1".into(),
        tournament_id: Some("999".into()),
        table_name: "T".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Pko,
        currency: Currency::Chips,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: 1_700_000_000,
        sb_units: 50_000,
        bb_units: 100_000,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 5400,
        bounty_pool_cents: 2500,
        buyin_currency: Currency::Usd,
        buyin_known: true,
        tournament_level: 1,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![],
        events: vec![],
        boards: BoardSet::EMPTY,
        raw_text: String::new(),
    };
    apply_source_hint_kind(SourceFormatHint::FlipoutFree, &mut gg_hand);
    assert_eq!(
        (gg_hand.format, gg_hand.buyin_cents, gg_hand.buyin_known),
        (GameFormat::Pko, 5400, true)
    );
}

#[test]
fn v5078_k37_unsupported_iso_jpy_and_unrelated_sek_guarantee() {
    for title in ["$10+$1 AUD", "Tournament #7701, $10+$1 AUD Hold'em No Limit", "$10+$1 JPY", "1000 JPY", "¥1000 JPY"] {
        let pb = parse_tournament_buyin(title);
        assert!(!pb.known, "unsupported ISO '{title}' must stay unknown, got {pb:?}");
    }

    // Unrelated SEK guarantee in another token must NOT break valid $10+$1 USD buyin
    let ok = parse_tournament_buyin("$10+$1 Sunday 500 SEK Guarantee");
    assert!(ok.known, "must keep USD buyin when 500 SEK is guarantee: {ok:?}");
    assert_eq!((ok.buyin_cents, ok.currency), (1100, Currency::Usd));

    let ok2 = parse_tournament_buyin("$10+$1 Guarantee 500 SEK");
    assert!(ok2.known);
    assert_eq!((ok2.buyin_cents, ok2.currency), (1100, Currency::Usd));

    // Existing ¥ CNY symbol remains Cny
    let cny = parse_tournament_buyin("Zodiac Goat Bounty Â¥108");
    assert!(cny.known);
    assert_eq!((cny.buyin_cents, cny.currency), (10800, Currency::Cny));
}

#[test]
fn v5078_k12_seat_bounty_nickname_and_multi_paren_backfill() {
    let existing = blank_hand_rec(GameFormat::Pko);

    // Nickname with 'bounty' must reclassify plain MTT from single file to Mtt
    let mtt_raw = "\
Winamax Poker - Tournament \"Monster\" buyIn: 4.50€ + 0.50€ level: 1 - HandId: #1 - Holdem no limit (10/20) - 2026/05/01 12:00:00 UTC
Table: 'T1' 6-max Seat #1 is the button
Seat 1: bounty_killer (5000)
Seat 2: Hero (5000)
";
    let (fmt, ..) = reclassify_raw_header_with_source(
        Room::Winamax,
        Some("plain_mtt.txt"),
        mtt_raw,
        &existing,
    )
    .expect("plain MTT must downgrade false PKO");
    assert_eq!(fmt, GameFormat::Mtt as u8);

    // PokerStars-style non-PS room with trailing (moved ...) AFTER bounty paren must stay PKO!
    let moved_pko_raw = "\
Winamax Poker - Tournament \"Special\" buyIn: €9 + €1 level: 1 - HandId: #2 - Holdem no limit (10/20) - 2026/05/01 12:00:00 UTC
Table: 'T2' 6-max Seat #1 is the button
Seat 1: Villain (5000 in chips, $4.60 bounty) out of hand (moved from another table into small blind)
Seat 2: Hero (5000 in chips, $4.60 bounty)
";
    let existing_mtt = blank_hand_rec(GameFormat::Mtt);
    let (fmt_pko, ..) = reclassify_raw_header_with_source(
        Room::Winamax,
        Some("special.txt"),
        moved_pko_raw,
        &existing_mtt,
    )
    .expect("seat bounty before trailing paren must promote to PKO");
    assert_eq!(fmt_pko, GameFormat::Pko as u8);

    // Archive source keeps existing PKO when header has no marker
    let mut existing_zip = blank_hand_rec(GameFormat::Pko);
    existing_zip.buyin_cents = 1000;
    existing_zip.buyin_currency = Currency::Eur as u8;
    existing_zip.flags = pd_model::hand_flags::BUYIN_KNOWN | pd_model::hand_flags::HAS_PKO;
    let pko_by_filename_raw = "\
Winamax Poker - Tournament \"Sunday 10\" buyIn: €9 + €1 level: 1 - HandId: #3 - Holdem no limit (10/20) - 2026/05/01 12:00:00 UTC
Table: 'T3' 6-max Seat #1 is the button
Seat 1: Hero (5000)
Seat 2: Villain (5000)
";
    assert!(
        reclassify_raw_header_with_source(
            Room::Winamax,
            Some("bundle.zip"),
            pko_by_filename_raw,
            &existing_zip,
        )
        .is_none(),
        "archive source must preserve existing PKO"
    );
}

#[test]
fn v5078_k13_k29_k35_ipoker_date_gg_thousands_and_ps_fallback() {
    // K13: ISO startdate parses; unreadable date quarantines (never epoch 0)
    let iso_xml = r#"<session sessioncode="1"><general><nickname>Hero</nickname><tournamentcode>0</tournamentcode><gametype>Holdem NL</gametype><currency>USD</currency><tablesize>2</tablesize></general>
<game gamecode="501"><general><startdate>2026-05-01T14:30:00Z</startdate><players><player seat="1" name="Hero" chips="100" dealer="1" win="0" bet="0.5"/><player seat="2" name="V1" chips="100" dealer="0" win="1.5" bet="1"/></players><smallblind>0.5</smallblind><bigblind>1</bigblind></general>
<round no="0"><action no="1" player="Hero" type="1" sum="0.5"/><action no="2" player="V1" type="2" sum="1"/></round>
<round no="1"><action no="3" player="Hero" type="0" sum="0"/></round>
</game></session>"#;
    let ok = parse_hand_auto(iso_xml).expect("ISO startdate must parse");
    assert!(ok.timestamp_utc > 1_700_000_000);

    let bad_date_xml = iso_xml.replace("2026-05-01T14:30:00Z", "not-a-date");
    assert!(parse_hand_auto(&bad_date_xml).is_err());

    // K29: GG summary with $10,000 prize & comma in nickname
    let sum = parse_gg_tournament_summary(
        "Tournament #326099, Mega $50, Hold'em No Limit\nBuy-in: $50\n2 Players\nTotal Prize Pool: $10,000\nTournament started 2026/11/09 05:11:51\n1st : Lucky,Player, $10,000\nYou finished in 1st place.\n",
    )
    .expect("GG summary with thousands separator");
    assert_eq!(sum.hero_name, "Lucky,Player");
    assert_eq!(sum.hero_prize_cents, Some(1_000_000));

    // K35: PokerStars fall-back day 01:xx ET hour disambiguated via CET
    let first_pass = extract_header_timestamp(
        "PokerStars Hand #1: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/01 6:30:00 CET [2026/11/01 1:30:00 ET]",
    );
    let second_pass = extract_header_timestamp(
        "PokerStars Hand #2: Hold'em No Limit ($0.50/$1.00 USD) - 2026/11/01 7:30:00 CET [2026/11/01 1:30:00 ET]",
    );
    assert_eq!(second_pass - first_pass, 3600, "second 01:30 ET pass must be EST (+3600s)");
}
