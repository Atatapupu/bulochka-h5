use pd_model::{canonicalize_and_verify, hand_flags, Currency, GameFormat, Room};
use pd_parsers::tournament_meta::{
    detect_tournament_format_canonical, parse_pt4_tournament_summary,
    reclassify_raw_header_with_source,
};
use pd_parsers::{
    apply_source_hint_kind, detect_source_format_hint, parse_hand_auto, SourceFormatHint,
};

#[test]
fn v5119_battle_royale_restricted_to_ggpoker() {
    assert_eq!(
        detect_tournament_format_canonical(Room::CoinPoker, "₮25 Battle Royale", "", false, 0),
        GameFormat::Mtt
    );
    assert_eq!(
        detect_tournament_format_canonical(Room::CoinPoker, "₮25 Battle Royale PKO", "", false, 0),
        GameFormat::Pko
    );
    assert_eq!(
        detect_tournament_format_canonical(
            Room::Winamax,
            "BATTLE ROYALE FUNDAY 200K",
            "",
            false,
            0
        ),
        GameFormat::Mtt
    );
    assert_eq!(
        detect_tournament_format_canonical(
            Room::GGPoker,
            "Mystery Battle Royale $10",
            "BR",
            false,
            0
        ),
        GameFormat::BattleRoyale
    );
    assert_eq!(
        detect_tournament_format_canonical(
            Room::GGPoker,
            "Mystery Battle Royale $10",
            "TM",
            false,
            0
        ),
        GameFormat::BattleRoyale
    );

    let cp_raw = "\
CoinPoker Hand #195769100001: NLH (50/100/13) 2026/10/03 20:05:11 MSK
Tournament '₮25 Battle Royale' '98598' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts ante 13
Villain: posts ante 13
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Hero: folds
Uncalled bet (50) returned to Villain
Villain collected 126 from pot
*** SUMMARY ***
Total pot 126 | Rake 0
";
    let mut rh = parse_hand_auto(cp_raw).expect("parse CoinPoker Battle Royale");
    assert_eq!(rh.room, Room::CoinPoker);
    assert_eq!(rh.format, GameFormat::Mtt);

    let hint = detect_source_format_hint(r"C:\Temp\CoinPoker__Battle_Royale.txt");
    assert_eq!(hint, SourceFormatHint::BattleRoyale);
    apply_source_hint_kind(hint, &mut rh);
    assert_eq!(rh.format, GameFormat::Mtt, "hint must not promote CoinPoker to BattleRoyale");

    let mut rh_gg = rh.clone();
    rh_gg.room = Room::GGPoker;
    apply_source_hint_kind(hint, &mut rh_gg);
    assert_eq!(rh_gg.format, GameFormat::BattleRoyale, "GGPoker keeps BattleRoyale hint");

    let mut ch = canonicalize_and_verify(rh, 1, 1).unwrap();
    ch.hand_rec.format = GameFormat::BattleRoyale as u8;
    ch.hand_rec.flags |= hand_flags::HAS_PKO;
    let upd_zip =
        reclassify_raw_header_with_source(Room::CoinPoker, Some("bundle.zip"), cp_raw, &ch.hand_rec)
            .expect("CoinPoker BattleRoyale in archive must downgrade to Mtt");
    assert_eq!(upd_zip.0, GameFormat::Mtt as u8);
    assert_eq!(upd_zip.4 & hand_flags::HAS_PKO, 0);

    let upd_none = reclassify_raw_header_with_source(Room::CoinPoker, None, cp_raw, &ch.hand_rec)
        .expect("CoinPoker BattleRoyale without path must downgrade to Mtt");
    assert_eq!(upd_none.0, GameFormat::Mtt as u8);
    assert_eq!(upd_none.4 & hand_flags::HAS_PKO, 0);
}

#[test]
fn v5119_pokerstars_es_com_mystery_vs_pko_and_recompensa() {
    let ps_es_mys = "\
PokerStars Hand #258910631964: Tournament #3955016443, €3+€6+€1 EUR Hold'em No Limit - Level XII (1500/3000) - 2025/12/15 13:41:08 ET
Table '3955016443 102' 6-max Seat #1 is the button
Seat 1: Hero (100000 in chips)
Seat 2: Villain (100000 in chips)
Hero: posts the ante 300
Villain: posts the ante 300
Hero: posts small blind 1500
Villain: posts big blind 3000
*** HOLE CARDS ***
Hero: folds
Uncalled bet (1500) returned to Villain
Villain collected 3600 from pot
*** SUMMARY ***
Total pot 3600 | Rake 0
";
    let rh_mys = parse_hand_auto(ps_es_mys).expect("parse PS.ES Mystery Bounty");
    assert_eq!(rh_mys.room, Room::PokerStars);
    assert_eq!(rh_mys.format, GameFormat::MysteryBounty);

    let mut ch_mys = canonicalize_and_verify(rh_mys, 10, 1).unwrap();
    ch_mys.hand_rec.format = GameFormat::Pko as u8;
    let upd_mys = reclassify_raw_header_with_source(
        Room::PokerStars,
        None,
        ps_es_mys,
        &ch_mys.hand_rec,
    )
    .expect("legacy PS.ES Pko without seat bounty must upgrade to MysteryBounty");
    assert_eq!(upd_mys.0, GameFormat::MysteryBounty as u8);
    assert_ne!(upd_mys.4 & hand_flags::HAS_PKO, 0);

    let ps_com_pko = "\
PokerStars Hand #259756382040: Tournament #3974764596, $38.10+$40.00+$3.90 USD Hold'em No Limit - Level IV (50/100) - 2026/02/16 12:00:00 ET
Table '3974764596 1' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips, $40 bounty)
Seat 2: Villain (10000 in chips, $40 bounty)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Hero: folds
Uncalled bet (50) returned to Villain
Villain collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
    let rh_pko = parse_hand_auto(ps_com_pko).expect("parse PS PKO");
    assert_eq!(rh_pko.format, GameFormat::Pko);

    // Spanish localized seat bounty marker (`recompensa` / `en fichas`)
    let ps_es_pko_es = "\
PokerStars Hand #259756382041: Tournament #3974764597, €4.50+€4.50+€1 EUR Hold'em No Limit - Level IV (50/100) - 2026/02/16 12:00:00 ET
Table '3974764597 1' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips, €4.50 recompensa)
Seat 2: Villain (10000 in chips, €4.50 recompensa)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Hero: folds
Uncalled bet (50) returned to Villain
Villain collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
    let rh_pko_es = parse_hand_auto(ps_es_pko_es).expect("parse PS.ES recompensa PKO");
    assert_eq!(rh_pko_es.format, GameFormat::Pko);
    assert_eq!(rh_pko_es.seats[0].bounty, 45_000);

    // Spanish localized seat line (`en fichas` + `recompensa`) must not fail with TooFewSeats
    let ps_es_en_fichas = "\
PokerStars Hand #259756382042: Tournament #3974764598, €4.50+€4.50+€1 EUR Hold'em No Limit - Level IV (50/100) - 2026/02/16 12:00:00 ET
Table '3974764598 1' 6-max Seat #1 is the button
Seat 1: Hero (10000 en fichas, €4.50 recompensa)
Seat 2: Villain (10000 en fichas, €4.50 recompensa)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Hero: folds
Uncalled bet (50) returned to Villain
Villain collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
    let rh_pko_fichas = parse_hand_auto(ps_es_en_fichas).expect("parse PS.ES en fichas PKO");
    assert_eq!(rh_pko_fichas.format, GameFormat::Pko);
    assert_eq!(rh_pko_fichas.seats[0].bounty, 45_000);
    assert_eq!(rh_pko_fichas.seats[0].starting_stack, 100_000_000);

    // Nickname containing `bounty` must NOT trigger `seat_line_has_bounty` (Vychitka P1-3 fix)
    assert!(!pd_parsers::tournament_meta::seat_line_has_bounty(
        "Seat 1: bounty_hunter (10000 in chips)"
    ));
    assert!(pd_parsers::tournament_meta::seat_line_has_bounty(
        "Seat 1: bounty_hunter (10000 en fichas, €4.50 recompensa)"
    ));
    assert!(pd_parsers::tournament_meta::seat_line_has_bounty(
        "Seat 1: Hero (10000 in chips, $40 bounty)"
    ));

    let mut ch_pko_es = canonicalize_and_verify(rh_pko_es, 11, 1).unwrap();
    ch_pko_es.hand_rec.format = GameFormat::MysteryBounty as u8;
    assert_eq!(
        reclassify_raw_header_with_source(
            Room::PokerStars,
            None,
            ps_es_pko_es,
            &ch_pko_es.hand_rec
        )
        .unwrap()
        .0,
        GameFormat::Pko as u8
    );

    assert_eq!(
        detect_source_format_hint(r"C:\Temp\Poker_Hands_PS_ES__Enigma_€20__3950847482.txt"),
        SourceFormatHint::MysteryBounty
    );
    assert_eq!(
        detect_source_format_hint(r"C:\Temp\Poker_Hands_PS_ES__Cryptic_€50__3950847483.txt"),
        SourceFormatHint::MysteryBounty
    );
}

#[test]
fn v5119_coinpoker_satellites_beat_mystery_target() {
    for title in [
        "20 Seats to ₮109 Golden Globes [Mystery Bounty]",
        "50 Seats to ₮530 Mystery Million [Mystery Bounty]",
        "Step [2] to ₮530 Mystery Million [Mystery Bounty]",
    ] {
        assert_eq!(
            detect_tournament_format_canonical(Room::CoinPoker, title, "", false, 0),
            GameFormat::Satellite,
            "failed for {title}"
        );
        assert_eq!(
            detect_source_format_hint(&format!(r"C:\Temp\{title}.txt")),
            SourceFormatHint::Satellite,
            "hint failed for {title}"
        );
    }

    let raw = "\
CoinPoker Hand #210000001: NLH (50/100/13) 2026/11/15 16:05:00 MSK
Tournament 'Step [2] to ₮530 Mystery Million [Mystery Bounty]' '199111' 8-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts ante 13
Villain: posts ante 13
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Hero: folds
Uncalled bet (50) returned to Villain
Villain collected 126 from pot
*** SUMMARY ***
Total pot 126 | Rake 0
";
    let rh = parse_hand_auto(raw).unwrap();
    assert_eq!(rh.format, GameFormat::Satellite);
    assert!(!rh.buyin_known);

    let mut ch = canonicalize_and_verify(rh, 20, 1).unwrap();
    ch.hand_rec.format = GameFormat::MysteryBounty as u8;
    ch.hand_rec.flags |= hand_flags::HAS_PKO;
    let upd = reclassify_raw_header_with_source(Room::CoinPoker, None, raw, &ch.hand_rec)
        .expect("CoinPoker Step [2] satellite must reclassify from MysteryBounty to Satellite");
    assert_eq!(upd.0, GameFormat::Satellite as u8);
    assert_eq!(upd.4 & hand_flags::HAS_PKO, 0);
}

#[test]
fn v5119_pt4_tournament_summary_parser_wpn_and_888() {
    let wpn_mtt = "\
PokerTracker 4 Tournament Summary
Site: Winning Poker Network
Game: Holdem
Tournament #: 34478243
Started: 2026/12/03 22:00:00
Buyin: $60.00
Fee: $6.00
Prize Pool: $30000.00
Table Type: MTT (8 max)
Tourney Type: No Limit
Players: 500
Place: 1, Player: Hero, Won: $5000.00,
";
    let s1 = parse_pt4_tournament_summary(wpn_mtt).expect("WPN MTT PT4 summary");
    assert_eq!(s1.room, Room::Wpn);
    assert_eq!(s1.tournament_id, "34478243");
    assert_eq!(s1.format, Some(GameFormat::Mtt));
    assert_eq!(s1.buyin_cents, Some(6600));
    assert_eq!(s1.rake_cents, Some(600));
    assert_eq!(s1.buyin_currency, Currency::Usd as u8);
    assert_eq!(s1.players_count, Some(500));
    assert_eq!(s1.total_prize_pool_cents, Some(3_000_000));
    assert_eq!(s1.hero_place, None);
    assert_eq!(s1.hero_prize_cents, None);

    let wpn_pko = "\
PokerTracker 4 Tournament Summary
Site: Winning Poker Network
Game: Holdem
Tournament #: 34535827
Started: 2026/12/03 12:00:00
Buyin: $15.00
Fee: $3.00
Bounty: $15.00
Prize Pool: $10000.00
Table Type: MTT (8 max)
Tourney Type: No Limit
Players: 300
Place: 1, Player: Winner, Won: $1000.00, Bounty: $250.00,
";
    let s2 = parse_pt4_tournament_summary(wpn_pko).expect("WPN PKO PT4 summary");
    assert_eq!(s2.format, Some(GameFormat::Pko));
    assert_eq!(s2.buyin_cents, Some(3300));
    assert_eq!(s2.rake_cents, Some(300));

    let wpn_zero = "\
PokerTracker 4 Tournament Summary
Site: Winning Poker Network
Tournament #: 34504779
Buyin: $0.00
Fee: $0.00
Table Type: MTT (8 max)
";
    let s3 = parse_pt4_tournament_summary(wpn_zero).expect("WPN zero PT4 summary");
    assert_eq!(s3.buyin_cents, None, "$0+$0 without Freeroll must remain unknown");
    assert_eq!(s3.rake_cents, None);

    let wpn_mys = "\
PokerTracker 4 Tournament Summary
Site: Winning Poker Network
Tournament #: 34504780
Buyin: $10.00
Fee: $1.00
Table Type: MTT (8 max) MYSTERY
";
    assert_eq!(
        parse_pt4_tournament_summary(wpn_mys).unwrap().format,
        Some(GameFormat::MysteryBounty)
    );

    let wpn_sat = "\
PokerTracker 4 Tournament Summary
Site: Winning Poker Network
Tournament #: 34504781
Buyin: $5.00
Fee: $0.50
Table Type: MTT (8 max) SATELLITE
";
    assert_eq!(
        parse_pt4_tournament_summary(wpn_sat).unwrap().format,
        Some(GameFormat::Satellite)
    );

    let p888_lot = "\
PokerTracker 4 Tournament Summary
Site: Pacific Poker
Game: Holdem
Tournament #: 245136070
Started: 2023/12/21 00:37:43
Finished: 2023/12/21 00:41:25
Buyin: €46.51
Fee: €3.49
Prize Pool: €93.02
Initial Stack: 0
Table Type: STT (2 max) Super-Turbo SNG LOTTERY TIMEDALLIN
Tourney Type: No Limit
Players: 2

Place: 1, Player: _onyourbike_, Won: €93.02,
Place: 2, Player: chipsdontCry, Won: €0.00,
";
    let s_888 = parse_pt4_tournament_summary(p888_lot).expect("888 PT4 summary");
    assert_eq!(s_888.room, Room::Poker888);
    assert_eq!(s_888.format, Some(GameFormat::BlastSpin));
    assert_eq!(s_888.buyin_cents, Some(5000));
    assert_eq!(s_888.rake_cents, Some(349));
    assert_eq!(s_888.buyin_currency, Currency::Eur as u8);
}
