use pd_model::{Currency, Room, UNIT_SCALE, canonicalize_and_verify};
use pd_parsers::{
    parse_hand_auto,
    tournament_meta::{
        extract_tournament_buyin_raw_from_raw, extract_tournament_title_from_raw,
        parse_gg_tournament_summary, parse_tournament_buyin, parse_tournament_buyin_with_context,
        reclassify_raw_header,
    },
};

fn hand(prefix: &str, metadata: &str) -> String {
    format!("{prefix}: Tournament #{metadata} Hold'em No Limit - Level IX (500/1000) - 2026/06/01 12:00:00 UTC
Table '991 1' 8-max Seat #1 is the button
Seat 1: Hero (20000 in chips)
Seat 2: Opp (20000 in chips)
Hero: posts small blind 500
Opp: posts big blind 1000
*** HOLE CARDS ***
Hero: folds
Uncalled bet (500) returned to Opp
Opp collected 1000 from pot
*** SUMMARY ***
Total pot 1000 | Rake 0")
}

#[test]
fn tournament_level_blinds_win_over_title_ratios() {
    for prefix in [
        "Poker Hand #TM12",
        "PokerStars Hand #12",
        "CoinPoker Hand #12",
    ] {
        let raw = hand(prefix, "991, Next Level (1/2) $11");
        let parsed = parse_hand_auto(&raw).unwrap();
        assert_eq!(
            (parsed.sb_units, parsed.bb_units),
            (500 * UNIT_SCALE, 1000 * UNIT_SCALE),
            "{prefix}"
        );
        assert_eq!(parsed.tournament_level, 9, "{prefix}");
        let verified = canonicalize_and_verify(parsed, 1, 1).unwrap();
        assert_eq!(verified.accounting.imbalance_units, 0);
    }
}

#[test]
fn tournament_id_is_not_a_buyin_when_title_begins_with_currency() {
    for prefix in [
        "Poker Hand #TM12",
        "PokerStars Hand #12",
        "CoinPoker Hand #12",
    ] {
        let raw = hand(prefix, "991, USD $11");
        let parsed = parse_hand_auto(&raw).unwrap();
        assert_eq!(parsed.tournament_id.as_deref(), Some("991"));
        assert_eq!(
            (parsed.buyin_cents, parsed.buyin_currency),
            (1100, Currency::Usd),
            "{prefix}"
        );
        let room = parsed.room;
        let rec = canonicalize_and_verify(parsed, 1, 1).unwrap().hand_rec;
        assert!(reclassify_raw_header(room, &raw, &rec).is_none());
    }
}

#[test]
fn decimal_comma_inside_title_is_not_a_tournament_id_separator() {
    let raw = hand("Pokerdom Hand #12", "991 Daily 9,50€");
    let parsed = parse_hand_auto(&raw).unwrap();
    assert_eq!(parsed.tournament_id.as_deref(), Some("991"));
    assert_eq!(parsed.buyin_cents, 950);
    assert_eq!(parsed.buyin_currency, Currency::Eur);
    assert_eq!(
        extract_tournament_title_from_raw(Room::Pokerdom, &raw).as_deref(),
        Some("Daily 9,50€")
    );
    let rec = canonicalize_and_verify(parsed, 1, 1).unwrap().hand_rec;
    assert!(reclassify_raw_header(Room::Pokerdom, &raw, &rec).is_none());
}

#[test]
fn guaranteed_pool_with_a_currency_suffix_is_not_a_buyin() {
    for title in [
        "Sunday $100,000 USD Guaranteed",
        "Sunday 100000 USD GTD",
        "Sunday €1000 EUR Prize Pool",
    ] {
        assert!(!parse_tournament_buyin(title).known, "{title}");
    }
    for title in [
        "Sunday $100,000 USD Guaranteed $55",
        "Sunday $55 USD Guaranteed $100,000",
        "Omaha Series $100,000 USD Prize Pool $50+$5",
        "Sunday $50 + $5 USD Guaranteed $100,000",
        "Sunday $50+$5 USD Guaranteed",
    ] {
        let parsed = parse_tournament_buyin(title);
        assert_eq!(
            (parsed.buyin_cents, parsed.currency),
            (5500, Currency::Usd),
            "{title}"
        );
    }
}

#[test]
fn guaranteed_prize_pool_and_currency_before_price_do_not_replace_the_buyin() {
    for title in [
        "Sunday $55 Guaranteed Prize Pool $100,000",
        "Sunday $55 Guaranteed Prize Money $100,000",
        "Sunday $55 GTD USD $100,000",
        "Sunday $55 GTD USD 100000",
        "Sunday $55 Guarantee of EUR 100000",
    ] {
        let parsed = parse_tournament_buyin(title);
        assert_eq!(
            (parsed.buyin_cents, parsed.currency),
            (5500, Currency::Usd),
            "{title}"
        );
    }
    for title in [
        "Sunday Guaranteed Prize Pool $100,000",
        "Sunday GTD USD $100,000",
    ] {
        assert!(!parse_tournament_buyin(title).known, "{title}");
    }
}

#[test]
fn mixed_spacing_around_additive_prices_keeps_all_components() {
    for entry in [
        "$15 +$15 + $3",
        "$15+ $15+$3",
        "$15+$15 + $3",
        "$15\u{a0}+$15 +$3",
    ] {
        let raw = hand("PokerStars Hand #12", &format!("991, {entry} USD"));
        let parsed = parse_hand_auto(&raw).unwrap();
        assert_eq!(
            (parsed.buyin_cents, parsed.bounty_pool_cents),
            (3300, 1500),
            "{entry}"
        );
        let breakdown = extract_tournament_buyin_raw_from_raw(Room::PokerStars, &raw);
        assert_eq!(breakdown.as_deref(), Some("$15+$15+$3"), "{entry}");
        let summary =
            parse_gg_tournament_summary(&format!("Tournament #99, Daily\nBuy-in: {entry}\n"))
                .unwrap();
        assert_eq!(
            (summary.buyin_cents, summary.rake_cents),
            (Some(3300), Some(300)),
            "{entry}"
        );
    }
    assert!(!parse_tournament_buyin("Daily $15 +$15+$3 JPY").known);
    assert!(!parse_tournament_buyin("Tournament 6+ Hold'em No Limit").known);
}

#[test]
fn explicit_game_id_prefix_survives_header_reclassification() {
    let raw =
        hand("PokerStars Game #SG12", "991, Daily $11").replace("Table '991", "Table 'GG 991");
    let parsed = parse_hand_auto(&raw).unwrap();
    assert_eq!(parsed.room, Room::GGPoker);
    assert_eq!(parsed.format, pd_model::GameFormat::BlastSpin);
    let rec = canonicalize_and_verify(parsed, 1, 1).unwrap().hand_rec;
    assert!(reclassify_raw_header(Room::GGPoker, &raw, &rec).is_none());
}

#[test]
fn mixed_price_spacing_preserves_existing_wrapped_and_bare_amounts() {
    let wrapped = parse_tournament_buyin("Daily ($10) + ($1)");
    assert_eq!((wrapped.buyin_cents, wrapped.known), (1100, true));
    for expr in [" 6 + 0.60", " 6+0.60"] {
        let bare = parse_tournament_buyin_with_context(expr, Currency::Eur, true);
        assert_eq!(
            (bare.buyin_cents, bare.currency),
            (660, Currency::Eur),
            "{expr}"
        );
    }
}

#[test]
fn cents_larger_than_the_record_field_never_wrap_to_free_or_negative() {
    for title in ["$42,949,672.96", "$21,474,836+$1", "$21,474,836 + $1"] {
        assert!(!parse_tournament_buyin(title).known, "{title}");
    }
    assert_eq!(
        parse_tournament_buyin("$21,474,836.47").buyin_cents,
        i32::MAX
    );
}

#[test]
fn gg_summary_decimal_comma_is_part_of_the_prize() {
    for (prize, cents) in [("€12,50", 1250), ("€12,5", 1250), ("€12,500", 1250000)] {
        let summary = parse_gg_tournament_summary(&format!(
            "Tournament #99, Daily\nBuy-in: €5\n1st : Hero, {prize}\nYou finished in 1st place."
        ))
        .unwrap();
        assert_eq!(summary.hero_prize_cents, Some(cents), "{prize}");
        assert_eq!(summary.hero_name, "Hero");
    }
}

#[test]
fn gg_summary_rake_excludes_bounty_in_either_additive_order() {
    for (entry, total, rake) in [
        ("$15+$15+$3", 3300, Some(300)),
        ("$15 + $3 + $15", 3300, Some(300)),
        ("$46.50+$3.50", 5000, Some(350)),
        ("$50", 5000, None),
    ] {
        let summary = parse_gg_tournament_summary(&format!(
            "Tournament #99, Daily\nBuy-in: {entry}\n3 Players"
        ))
        .unwrap();
        assert_eq!(summary.buyin_cents, Some(total), "{entry}");
        assert_eq!(summary.rake_cents, rake, "{entry}");
    }
}

#[test]
fn converted_tournament_ante_preserves_grouping_and_decimal_commas() {
    for (amount, ante) in [("1,500", 1500 * UNIT_SCALE), ("0,50", UNIT_SCALE / 2)] {
        let raw = hand("XPoker Hand #12", "991, Next Level $11").replace(
            "Level IX (500/1000)",
            &format!("Level9(500/1000 - Ante {amount})"),
        );
        let parsed = parse_hand_auto(&raw).unwrap();
        assert_eq!(parsed.ante_units, ante);
        assert_eq!(parsed.tournament_level, 9);
    }
}

#[test]
fn price_after_a_game_word_at_the_start_of_the_title_is_preserved() {
    for (title, cents) in [("Omaha Series $55", 5500), ("6+0.60 USD", 660)] {
        let raw = hand("Poker Hand #TM12", &format!("991, {title}"));
        let parsed = parse_hand_auto(&raw).unwrap();
        assert_eq!(parsed.buyin_cents, cents, "{title}");
        assert!(parsed.buyin_known, "{title}");
    }
    let no_price = hand("Poker Hand #TM12", "991,");
    assert!(!parse_hand_auto(&no_price).unwrap().buyin_known);
    for title in [
        "Omaha Series Free Roll $50",
        "Omaha Series Ticket to Main Event $55",
    ] {
        let raw = hand("Poker Hand #TM12", &format!("991, {title}"));
        assert!(!parse_hand_auto(&raw).unwrap().buyin_known, "{title}");
    }
}

#[test]
fn audit_gg_grouped_place_never_uses_another_players_payout() {
    let text = "Tournament #99, Daily\n4th : Other, $500\n4,000th : Actual, $12.50\n\
                You finished in 4,000th place.";
    let result = parse_gg_tournament_summary(text).unwrap();
    assert_eq!(result.hero_place, Some(4000));
    assert_eq!(result.hero_name, "Actual");
    assert_eq!(result.hero_prize_cents, Some(1250));

    let hero = parse_gg_tournament_summary("Tournament #99, Daily\n4,000th : Hero, $12.50").unwrap();
    assert_eq!(hero.hero_place, Some(4000));
    let malformed = parse_gg_tournament_summary(&text.replace("4,000th", "4,00th")).unwrap();
    assert_eq!(malformed.hero_place, None);
    assert_eq!(malformed.hero_prize_cents, None);
}

#[test]
fn gg_hero_result_without_the_finish_sentence_keeps_the_rank() {
    let summary = parse_gg_tournament_summary(
        "Tournament #99, Daily $11\nBuy-in: $11\n2nd : Hero, $115.50\n",
    )
    .unwrap();
    assert_eq!(summary.hero_place, Some(2));
    assert_eq!(summary.hero_prize_cents, Some(11550));
}

#[test]
fn explicit_gg_finish_payout_is_not_lost_without_a_winner_list() {
    for (finish, amount) in [
        ("1st place and won $125.00.", 12500),
        ("2nd place and won $12,000.", 1200000),
        ("3rd place.", 0),
    ] {
        let summary = parse_gg_tournament_summary(&format!(
            "Tournament #99, Spin&Gold\nBuy-in: $50\n3 Players\nYou finished in {finish}"
        ))
        .unwrap();
        assert_eq!(summary.hero_prize_cents, Some(amount), "{finish}");
    }
    let ticket = parse_gg_tournament_summary(
        "Tournament #99, Daily\nYou finished in 1st place and won a ticket.",
    )
    .unwrap();
    assert_eq!(ticket.hero_prize_cents, None);
}
