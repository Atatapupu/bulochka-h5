//! Synthetic native histories with exact chip accounting and corrupt payout controls.
use pd_model::{ActionKind, CanonicalHand, QuarantineReason, Room, Units, canonicalize_and_verify};
use pd_parsers::{archive::split_hands_str, parse_hand_auto};

fn verify(
    text: &str,
    room: Room,
    amounts: (Units, Units, Units, Units),
    nets: &[Units],
) -> CanonicalHand {
    let hands = split_hands_str(text);
    assert_eq!(hands.len(), 1);
    let raw = parse_hand_auto(&hands[0]).unwrap();
    assert_eq!(raw.room, room);
    let hand = canonicalize_and_verify(raw, 1, 1).unwrap();
    let a = &hand.accounting;
    assert_eq!(
        (
            a.total_put_in,
            a.total_returned,
            a.total_collected,
            a.rake_units
        ),
        amounts
    );
    assert_eq!(a.imbalance_units, 0);
    assert_eq!(
        hand.players
            .iter()
            .map(|p| p.rec.net_units)
            .collect::<Vec<_>>(),
        nets
    );
    hand
}

fn rejects_payout(text: &str, good: &str, corrupt: &str) {
    let broken = text.replace(good, corrupt);
    let hands = split_hands_str(&broken);
    assert_eq!(hands.len(), 1);
    let raw = parse_hand_auto(&hands[0]).unwrap();
    assert!(matches!(
        canonicalize_and_verify(raw, 1, 1),
        Err(QuarantineReason::ChipImbalance { .. })
    ));
}

const SHORT_888: &str = r#"*****  Hand History for Game 880101 *****
$0.25/$0.50 Blinds No Limit Holdem - *** 01 05 2026 12:00:00
Table Synthetic 6 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Alpha ( $30 )
Seat 2: Bravo ( $25 )
Alpha posts small blind [$0.25]
Bravo posts big blind [$0.50]
** Dealing down cards **
Dealt to Alpha [ Qs, 7c ]
Alpha folds
** Summary **
Bravo collected [ $0.50 ]
"#;

#[test]
fn native_888_heads_up_tournament_open_and_fold_with_sb_in_the_award() {
    let hand = r#"***** 888poker Hand History for Game 880105 *****
25/50 Blinds No Limit Holdem - *** 01 05 2026 12:00:00
Tournament #8801 Free - Table #3 9 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Alpha ( 1000 )
Seat 2: Bravo ( 1000 )
Alpha posts small blind [25]
Bravo posts big blind [50]
** Dealing down cards **
Dealt to Alpha [ Qs, 7c ]
Alpha raises [100]
Bravo folds
** Summary **
Alpha collected [ 125 ]
"#;
    verify(
        hand,
        Room::Poker888,
        (1_750_000, 750_000, 1_000_000, 0),
        &[500_000, -500_000],
    );
    rejects_payout(hand, "collected [ 125 ]", "collected [ 126 ]");
    rejects_payout(hand, "Alpha collected", "Bravo collected");
    let cash = hand
        .replace("Tournament #8801 Free - Table #3", "Table Synthetic")
        .replace("25/50 Blinds", "$25/$50 Blinds")
        .replace("collected [ 125 ]", "collected [ 100 ]");
    rejects_payout(&cash, "collected [ 100 ]", "collected [ 125 ]");
}

#[test]
fn native_888_short_banner_uses_stakes_to_distinguish_party() {
    verify(
        SHORT_888,
        Room::Poker888,
        (7500, 2500, 5000, 0),
        &[-2500, 2500],
    );
    rejects_payout(SHORT_888, "collected [ $0.50 ]", "collected [ $1.50 ]");
}

#[test]
fn native_888_padded_actor_keeps_both_blinds_and_payout() {
    let padded = SHORT_888
        .replace("  Hand History for ", " 888poker Hand History for ")
        .replace("Bravo (", "Bravo  (")
        .replace("Bravo posts", "Bravo  posts")
        .replace("Bravo collected", "Bravo  collected");
    verify(
        &padded,
        Room::Poker888,
        (7500, 2500, 5000, 0),
        &[-2500, 2500],
    );
    let raw = parse_hand_auto(&padded).unwrap();
    assert_eq!(raw.seats[1].player_name, "Bravo");
    assert_eq!(raw.events[1].action, ActionKind::PostBb);
    assert_eq!(raw.events[1].actor_seat, 2);
    rejects_payout(&padded, "collected [ $0.50 ]", "collected [ $1.50 ]");
}

#[test]
fn native_888_branded_banner_accepts_title_case_for() {
    let branded = SHORT_888.replace("  Hand History for ", " 888poker Hand History For ");
    let hand = verify(
        &branded,
        Room::Poker888,
        (7500, 2500, 5000, 0),
        &[-2500, 2500],
    );
    assert_eq!(hand.room_hand_id, "880101");
    rejects_payout(&branded, "collected [ $0.50 ]", "collected [ $1.50 ]");
    assert!(parse_hand_auto(&branded.replace("880101 ", "")).is_err());
}

const PARTY: &str = r#"***** Hand History For Game 880201 *****
25/50 Tourney Texas Holdem Game Table (NL) (MTT Tournament #8844001) (Buyin $9.00 + $1.00) - Tue Jan 16 14:10:06 EST 2024
Table (8844001) Table #1 (Real Money) -- Seat 1 is the button
Total number of players : 2/6
Seat 1: Alpha (1,250, $2 bounty)
Seat 2: Bravo (2,500)
Alpha posts small blind (25)
Bravo posts big blind (50)
** Dealing down cards **
Dealt to Alpha [ As, 7d ]
Alpha raises 100 to 125
Bravo folds
** Summary **
Main Pot: 100
Alpha balance 1,300, bet 125, collected 175, net +50
Bravo balance 2,450, lost 50 (folded)
"#;

#[test]
fn native_party_grouped_stacks_with_and_without_bounty() {
    use ActionKind::*;
    for banner in ["History For Game", "History for Game"] {
        let text = PARTY.replace("History For Game", banner);
        let hand = verify(
            &text,
            Room::PartyPoker,
            (1_750_000, 750_000, 1_000_000, 0),
            &[500_000, -500_000],
        );
        assert_eq!(hand.players[0].total_returned, 750_000);
        let raw = parse_hand_auto(&text).unwrap();
        assert_eq!(raw.seats[0].starting_stack, 12_500_000);
        assert_eq!(raw.seats[1].starting_stack, 25_000_000);
        assert_eq!(raw.seats[0].bounty, 20_000);
        assert_eq!(
            raw.events.iter().map(|e| e.action).collect::<Vec<_>>(),
            [PostSb, PostBb, Raise, Fold, UncalledReturn, Collect]
        );
        assert_eq!(raw.events[2].amount, 1_250_000);
        assert!(raw.events[2].is_raise_to);
        assert!(!raw.events[2].is_allin_marked);
    }
    rejects_payout(PARTY, "collected 175", "collected 275");
}

const WIN_DEAD: &str = r#"Winamax Poker - CashGame - HandId: #880301-1-1777636800 - Holdem no limit (0.25€/0.50€) - 2026/05/01 12:00:00 UTC
Table: 'Synthetic' 6-max (real money) Seat #3 is the button
Seat 1: Alpha (20€)
Seat 2: Bravo (20€)
Seat 3: Charlie (20€)
*** ANTE/BLINDS ***
Alpha posts small blind 0.25€
Bravo posts big blind 0.50€
Charlie posts dead blind 0.25€
*** PRE-FLOP ***
Charlie folds
Alpha folds
Bravo collected 1.00€ from pot
*** SUMMARY ***
Total pot 1.00€ | No rake
Seat 2: Bravo won 1.00€
"#;

#[test]
fn native_winamax_dead_blind_stays_out_of_the_live_bet() {
    for dead in ["posts dead blind", "posts dead"] {
        let text = WIN_DEAD.replace("posts dead blind", dead);
        let hand = verify(
            &text,
            Room::Winamax,
            (10_000, 2500, 7500, 0),
            &[-2500, 5000, -2500],
        );
        assert_eq!(hand.players[1].total_returned, 2500);
        let raw = parse_hand_auto(&text).unwrap();
        assert_eq!(raw.events[2].action, ActionKind::PostDead);
        assert_eq!(raw.events[2].actor_seat, 3);
        assert_eq!(raw.events[2].amount, 2500);
    }
    rejects_payout(WIN_DEAD, "1.00€", "2.00€");
}

const WIN_DECIMAL: &str = r#"Winamax Poker - CashGame - HandId: #880302-1-1777636801 - Holdem no limit (0,25€/0,50€) - 2026/05/01 12:00:01 UTC
Table: 'Synthetic' 6-max (real money) Seat #1 is the button
Seat 1: Alpha (0,75€)
Seat 2: Bravo (2,50€)
*** ANTE/BLINDS ***
Alpha posts small blind 0,25€
Bravo posts big blind 0,50€
Dealt to Alpha [Ah Kh]
*** PRE-FLOP ***
Alpha raises 0,25€ to 0,75€ and is all-in
Bravo calls 0,25€
*** FLOP *** [Ad 3s 4h]
*** TURN *** [Ad 3s 4h][Jd]
*** RIVER *** [Ad 3s 4h Jd][8d]
*** SHOW DOWN ***
Alpha shows [Ah Kh]
Bravo shows [Qs Qc]
Alpha collected 1,45€ from pot
*** SUMMARY ***
Total pot 1,50€ | Rake 0,05€
Seat 1: Alpha showed [Ah Kh] and won 1,45€
"#;

#[test]
fn native_winamax_decimal_comma_is_part_of_the_stack() {
    let hand = verify(
        WIN_DECIMAL,
        Room::Winamax,
        (15_000, 0, 14_500, 500),
        &[7000, -7500],
    );
    assert!(hand.players[0].is_allin);
    let raw = parse_hand_auto(WIN_DECIMAL).unwrap();
    assert_eq!(raw.seats[0].starting_stack, 7500);
    assert_eq!(raw.seats[1].starting_stack, 25_000);
    assert_eq!(raw.events[2].action, ActionKind::Raise);
    assert_eq!(raw.events[2].amount, 7500);
    assert_eq!(raw.boards.lens[0], 5);
    rejects_payout(WIN_DECIMAL, "1,45€", "2,45€");
}

#[test]
fn native_bounty_separators_keep_both_amounts_intact() {
    for (seat, bounty) in [
        ("1,250,$2 bounty", 20_000),
        ("1,250,$2,50 bounty", 25_000),
        ("1,250,\t2,50€ KO", 25_000),
        ("1250,2 bounty", 20_000),
    ] {
        let text = PARTY.replace("1,250, $2 bounty", seat);
        let raw = parse_hand_auto(&text).unwrap();
        assert_eq!(raw.seats[0].starting_stack, 12_500_000, "{seat}");
        assert_eq!(raw.seats[0].bounty, bounty, "{seat}");
        verify(
            &text,
            Room::PartyPoker,
            (1_750_000, 750_000, 1_000_000, 0),
            &[500_000, -500_000],
        );
    }
    for seat in ["0,75€,1,25€ bounty", "0,75€,\t1,25€ bounty"] {
        let text = WIN_DECIMAL.replace("(0,75€)", &format!("({seat})"));
        let raw = parse_hand_auto(&text).unwrap();
        assert_eq!(raw.seats[0].starting_stack, 7500, "{seat}");
        assert_eq!(raw.seats[0].bounty, 12_500, "{seat}");
        verify(
            &text,
            Room::Winamax,
            (15_000, 0, 14_500, 500),
            &[7000, -7500],
        );
    }
}

const IPOKER: &str = r#"<session sessioncode="8804">
<general><nickname><![CDATA[A&B]]></nickname><gametype>Holdem NL 0.50/1</gametype><currency>EUR</currency><tablename>Synthetic</tablename><tablesize>2</tablesize></general>
<game gamecode="880401">
<general><startdate><![CDATA[2026-05-01 12:00:00]]></startdate><smallblind>0.5</smallblind><bigblind>1</bigblind><players>
<player seat="1" name="A&amp;B" chips="20" dealer="1" win="0" bet="0.5"/>
<player seat="2" name="Bravo" chips="20" dealer="0" win="1.5" bet="1"/>
</players></general>
<round no="0"><action no="1" player="A&amp;B" type="1" sum="0.5"/><action no="2" player="Bravo" type="2" sum="1"/></round>
<round no="1"><cards type="Pocket" player="A&amp;B"><![CDATA[SA HK]]></cards><action no="3" player="A&amp;B" type="0" sum="0"/></round>
</game>
</session>
"#;

#[test]
fn audit_ipoker_mixed_xml_and_cdata_keep_the_complete_nickname() {
    for (nickname, attr, expected) in [
        ("A<![CDATA[&B]]>", "A&amp;B", "A&B"),
        ("<![CDATA[A]]>&amp;B", "A&amp;B", "A&B"),
        ("A<![CDATA[&amp;]]>B", "A&amp;amp;B", "A&amp;B"),
        ("A <![CDATA[&]]> B", "A &amp; B", "A & B"),
    ] {
        let xml = IPOKER
            .replace("A&amp;B", attr)
            .replace("<![CDATA[A&B]]>", nickname)
            .replace("Bravo", "&amp;B");
        let raw = parse_hand_auto(&xml).unwrap();
        assert_eq!(raw.seats[0].player_name, expected);
        assert!(raw.seats[0].is_hero, "{nickname}");
        assert!(!raw.seats[1].is_hero, "{nickname}");
        assert_eq!(raw.seats[0].hole_cards.len, 2);
        canonicalize_and_verify(raw, 1, 1).unwrap();
    }
}

#[test]
fn native_ipoker_cdata_preserves_timestamp_nickname_and_cards() {
    let hand = verify(
        IPOKER,
        Room::IPoker,
        (15_000, 5000, 10_000, 0),
        &[-5000, 5000],
    );
    assert_eq!(hand.hand_rec.timestamp_utc, 1_777_636_800);
    let raw = parse_hand_auto(IPOKER).unwrap();
    assert!(raw.seats[0].is_hero);
    assert_eq!(raw.seats[0].player_name, "A&B");
    assert_eq!(raw.seats[0].hole_cards.len, 2);
    assert_eq!(raw.events[2].action, ActionKind::Fold);
    rejects_payout(IPOKER, "win=\"1.5\"", "win=\"3.5\"");
    let duplicate = parse_hand_auto(&IPOKER.replace("SA HK", "SA SA")).unwrap();
    assert!(matches!(
        canonicalize_and_verify(duplicate, 1, 1),
        Err(QuarantineReason::DuplicateCard(_))
    ));
    assert!(parse_hand_auto(&IPOKER.replace("2026-05-01 12:00:00", "bad-date")).is_err());
}

const ALL_IN_888: &str = r#"#Game No : 880104
***** 888poker Hand History for Game 880104 *****
$0.25/$0.50 Blinds No Limit Holdem - *** 01 05 2026 12:00:03
Table Synthetic 6 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Alpha ( $5 )
Seat 2: Bravo ( $3 )
Alpha posts small blind [$0.25]
Bravo posts big blind [$0.50]
** Dealing down cards **
Dealt to Alpha [ Ad, Ah ]
Alpha is all-In.
Bravo calls [$2.50]
** Dealing flop ** [ 2d, 5c, 9h ]
** Dealing turn ** [ Qs ]
** Dealing river ** [ 3c ]
** Summary **
Alpha shows [ Ad, Ah ]
Bravo shows [ Kd, Kh ]
Alpha collected [ $5.70 ]
"#;

#[test]
fn native_888_amountless_allin_returns_excess_to_the_deeper_stack() {
    let text = ALL_IN_888;
    let hand = verify(
        text,
        Room::Poker888,
        (80_000, 20_000, 57_000, 3000),
        &[27_000, -30_000],
    );
    assert_eq!(hand.players[0].total_returned, 20_000);
    assert_eq!(hand.players[1].total_returned, 0);
    let raw = parse_hand_auto(text).unwrap();
    assert_eq!(raw.events[2].action, ActionKind::AllIn);
    assert_eq!(raw.events[2].amount, 47_500);
    assert_eq!(raw.events[3].action, ActionKind::Call);
    assert_eq!(raw.events[3].amount, 25_000);
    assert_eq!(raw.events[4].action, ActionKind::UncalledReturn);
    assert_eq!(raw.events[4].actor_seat, 1);
    let explicit = text.replace("is all-In.", "is all-in [$4.75]");
    verify(
        &explicit,
        Room::Poker888,
        (80_000, 20_000, 57_000, 3000),
        &[27_000, -30_000],
    );
    rejects_payout(text, "collected [ $5.70 ]", "collected [ $9.70 ]");
    let malformed = text.replace("is all-In.", "is all-In [broken]");
    assert!(matches!(
        parse_hand_auto(&malformed),
        Err(QuarantineReason::InvalidAction(_))
    ));
}

#[test]
fn native_888_gross_and_net_awards_keep_the_same_rake() {
    let gross = ALL_IN_888.replace("$5.70", "$7.70");
    for text in [ALL_IN_888, gross.as_str()] {
        for summary in ["", "Total pot $6 | Rake $0.30\n"] {
            let hand = verify(
                &format!("{text}{summary}"),
                Room::Poker888,
                (80_000, 20_000, 57_000, 3000),
                &[27_000, -30_000],
            );
            assert_eq!(hand.players[0].total_returned, 20_000);
            assert_eq!(hand.players[0].total_collected, 57_000);
        }
        for summary in [
            "Total pot $8 | Rake $0.30",
            "Total pot $6 | Rake $0",
            "Total pot $6 | No rake",
            "Rake $0.30\nRake $0",
            "Rake invalid",
        ] {
            assert!(matches!(
                parse_hand_auto(&format!("{text}{summary}\n")),
                Err(QuarantineReason::ParseError(_))
            ));
        }
    }
    verify(
        &SHORT_888.replace("collected [ $0.50 ]", "collected [ $0.75 ]"),
        Room::Poker888,
        (7500, 2500, 5000, 0),
        &[-2500, 2500],
    );
    verify(
        &gross.replace("$7.70", "$7.40"),
        Room::Poker888,
        (80_000, 20_000, 54_000, 6000),
        &[24_000, -30_000],
    );
}

#[test]
fn native_888_never_balances_an_ambiguous_or_excessive_award() {
    for bad in [
        "Bravo collected [ $7.70 ]",
        "Alpha collected [ $7.39 ]",
        "Alpha collected [ $4.85 ]\nBravo collected [ $2.85 ]",
        "Alpha collected [ $5.70 ]\nAlpha collected [ $2.00 ]",
    ] {
        rejects_payout(ALL_IN_888, "Alpha collected [ $5.70 ]", bad);
    }
    // A straight flush on the board splits the net pot evenly.
    let split = ALL_IN_888
        .replace("2d, 5c, 9h", "2d, 3d, 4d")
        .replace("[ Qs ]", "[ 5d ]")
        .replace("[ 3c ]", "[ 6d ]")
        .replace("$5.70 ]", "$2.85 ]\nBravo collected [ $2.85 ]");
    verify(
        &split,
        Room::Poker888,
        (80_000, 20_000, 57_000, 3000),
        &[-1500, -1500],
    );
}

#[test]
fn audit_888_no_rake_checks_both_fields_in_either_order() {
    for summary in ["No rake | Total pot $6", "Total pot $6 | No rake"] {
        assert!(matches!(
            parse_hand_auto(&format!("{ALL_IN_888}{summary}\n")),
            Err(QuarantineReason::ParseError(_))
        ));
    }
    let text = format!("{SHORT_888}No rake | Total pot $0.50\n");
    verify(&text, Room::Poker888, (7500, 2500, 5000, 0), &[-2500, 2500]);
    assert!(parse_hand_auto(&text.replace("Total pot $0.50", "Total pot $1")).is_err());
}

#[test]
fn native_888_rake_can_be_a_player_name_and_a_fee() {
    for name in ["Rake", "Rake Runner"] {
        let text = ALL_IN_888
            .replace("Bravo", name)
            .replace("shows [ Kd, Kh ]", "did not collect anything");
        verify(
            &format!("{text}Rake $0.30\n"),
            Room::Poker888,
            (80_000, 20_000, 57_000, 3000),
            &[27_000, -30_000],
        );
        for bad in [
            "Rake $0.40",
            "Rake invalid",
            "Rake",
            "Total pot $6 | Rake",
            "Rake unknown did not collect anything",
        ] {
            assert!(parse_hand_auto(&format!("{text}{bad}\n")).is_err());
        }
    }
}

#[test]
fn native_888_small_return_requires_an_explicit_gross_match() {
    let text = ALL_IN_888
        .replace("( $5 )", "( $3.10 )")
        .replace("$5.70", "$5.80");
    verify(
        &format!("{text}Total pot $6 | Rake $0.30\n"),
        Room::Poker888,
        (61_000, 1000, 57_000, 3000),
        &[27_000, -30_000],
    );
    for summary in ["", "Rake $0.20\n"] {
        verify(
            &format!("{text}{summary}"),
            Room::Poker888,
            (61_000, 1000, 58_000, 2000),
            &[28_000, -30_000],
        );
    }
    assert!(parse_hand_auto(&format!("{text}Rake $0.40\n")).is_err());
    let wrong = text.replace("Alpha collected", "Bravo collected");
    assert!(parse_hand_auto(&format!("{wrong}Rake $0.30\n")).is_err());
}
