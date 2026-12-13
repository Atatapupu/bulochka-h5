use pd_model::{ActionKind, Position, QuarantineReason, Room, UNIT_SCALE, canonicalize_and_verify};
use pd_parsers::{archive::split_hands_str, parse_hand_auto};

const ROOMS: [Room; 3] = [Room::PokerStars, Room::GGPoker, Room::CoinPoker];

// Three occupied seats at a six-max table. A $6 raise is called by the BB,
// the $7 flop bet comes back, and the $13 pot pays $12 after $1 rake.
fn hand(room: Room, id: u32) -> String {
    let (header, returned) = match room {
        Room::PokerStars => (
            format!(
                "PokerStars Hand #{id}: Hold'em No Limit ($1/$2 USD) - 2026/05/11 12:34:00 UTC"
            ),
            "Uncalled bet ($7) returned to Hero",
        ),
        Room::GGPoker => (
            format!("Poker Hand #HD{id}: Hold'em No Limit ($1/$2) - 2026/05/11 12:34:00"),
            "Uncalled bet ($7) returned to Hero",
        ),
        Room::CoinPoker => (
            format!("Hand #{id}: NLH ($1/$2) 2026/05/11 12:34:00 EEST"),
            "Hero: RETURN $7",
        ),
        _ => unreachable!(),
    };
    let text = format!(
        "{header}
Table 'Daily' 6-max Seat #2 is the button
Seat 2: Hero ($100 in chips)
Seat 4: Small ($100 in chips)
Seat 6: Big ($100 in chips)
Small: posts small blind $1
Big: posts big blind $2
*** HOLE CARDS ***
Dealt to Hero [As Ks]
Hero: raises $4 to $6
Small: folds
Big: calls $4
*** FLOP *** [2c 5h 9s]
Big: checks
Hero: bets $7
Big: folds
{returned}
Hero collected $12 from pot
*** SUMMARY ***
Total pot $13 | Rake $1
Board [2c 5h 9s]"
    );
    if room == Room::CoinPoker {
        text.replace('$', "₮")
    } else {
        text
    }
}

fn valid(room: Room) -> Vec<(&'static str, String)> {
    let symbol = if room == Room::CoinPoker { "₮" } else { "$" };
    let mut cases = vec![
        ("control", hand(room, 770001)),
        (
            "blank_lines",
            hand(room, 770002)
                .replace("\nTable", "\n\nTable")
                .replace("\nSeat 4", "\n \nSeat 4"),
        ),
        ("spaced_blinds", hand(room, 770003).replacen('/', " / ", 1)),
        (
            "action_tab",
            hand(room, 770004).replace("Big: calls", "Big:\tcalls"),
        ),
        (
            "collector_spacing",
            hand(room, 770005).replace("Hero collected", "Hero   collected"),
        ),
        (
            "separate_amount",
            hand(room, 770006).replace(
                &format!("collected {symbol}12"),
                &format!("collected {symbol}\u{a0}12"),
            ),
        ),
        (
            "seat_tab",
            hand(room, 770007).replace("Seat 4: Small", "Seat 4:\tSmall"),
        ),
    ];
    if room == Room::GGPoker {
        cases.push((
            "pokerok",
            hand(room, 770008).replacen("Poker Hand", "PokerOK Hand", 1),
        ));
    }
    cases
}

fn invalid(room: Room) -> [(&'static str, String); 3] {
    [
        (
            "missing_payout",
            hand(room, 771001).replace("Hero collected", "Unknown collected"),
        ),
        (
            "duplicate_card",
            hand(room, 771002).replace("[As Ks]", "[As 9s]"),
        ),
        ("bad_blinds", hand(room, 771003).replacen('/', " / bad", 1)),
    ]
}

fn verify(room: Room, text: &str) -> Result<(), String> {
    let hands = split_hands_str(text);
    if hands.len() != 1 {
        return Err(format!("split_count={}", hands.len()));
    }
    assert_eq!(hands[0], text);
    let raw = parse_hand_auto(&hands[0]).map_err(|e| format!("{e:?}"))?;
    if raw.room != room {
        return Err(format!("wrong_room={:?}", raw.room));
    }
    let actions: Vec<_> = raw
        .events
        .iter()
        .map(|e| (e.actor_seat, e.action, e.amount))
        .collect();
    let parsed = canonicalize_and_verify(raw, 1, 1).map_err(|e| format!("{e:?}"))?;
    let u = UNIT_SCALE;
    use ActionKind::*;
    assert_eq!(
        actions,
        [
            (4, PostSb, u),
            (6, PostBb, 2 * u),
            (2, Raise, 6 * u),
            (4, Fold, 0),
            (6, Call, 4 * u),
            (6, Check, 0),
            (2, Bet, 7 * u),
            (6, Fold, 0),
            (2, UncalledReturn, 7 * u),
            (2, Collect, 12 * u),
        ]
    );
    assert_eq!(
        (parsed.hand_rec.button_seat, parsed.hand_rec.table_max),
        (2, 6)
    );
    assert_eq!(
        (parsed.hand_rec.sb_units, parsed.hand_rec.bb_units),
        (u, 2 * u)
    );
    assert_eq!(parsed.players.len(), 3);
    for (name, pos, net) in [
        ("Hero", Position::Btn, 6),
        ("Small", Position::Sb, -1),
        ("Big", Position::Bb, -6),
    ] {
        let p = parsed
            .players
            .iter()
            .find(|p| p.player_name == name)
            .unwrap();
        assert_eq!((p.rec.position, p.rec.net_units), (pos as u8, net * u));
    }
    let a = parsed.accounting;
    assert_eq!(
        (a.total_put_in, a.total_returned, a.total_collected),
        (20 * u, 7 * u, 12 * u)
    );
    assert_eq!((a.rake_units, a.imbalance_units), (u, 0));
    Ok(())
}

#[test]
fn valid_exports_preserve_the_action_and_payout_ledger() {
    let mut failures = vec![];
    for room in ROOMS {
        for (name, text) in valid(room) {
            if let Err(reason) = verify(room, &text) {
                failures.push(format!("{room:?}/{name}: {reason}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn pokerok_hand_after_an_unterminated_board_is_a_separate_hand() {
    let first = hand(Room::GGPoker, 770011);
    let second = hand(Room::GGPoker, 770012).replacen("Poker Hand", "PokerOK Hand", 1);
    assert_eq!(
        split_hands_str(&format!("{first}{second}")),
        [first, second]
    );
}

#[test]
fn malformed_hands_still_fail_with_the_same_reason() {
    for room in ROOMS {
        for (name, text) in invalid(room) {
            let hands = split_hands_str(&text);
            assert_eq!(hands.len(), 1, "{room:?}/{name}");
            let err = parse_hand_auto(&hands[0])
                .and_then(|h| canonicalize_and_verify(h, 1, 1))
                .unwrap_err();
            assert!(
                matches!(
                    (name, &err),
                    ("missing_payout", QuarantineReason::ChipImbalance { .. })
                        | ("duplicate_card", QuarantineReason::DuplicateCard(_))
                        | ("bad_blinds", QuarantineReason::ParseError(_))
                ),
                "{room:?}/{name}: {err:?}"
            );
        }
    }
}

#[test]
fn leading_amount_keeps_its_value_with_or_without_currency_spacing() {
    use pd_parsers::group_a::ps_common::parse_leading_units;
    for symbol in [
        "$", "€", "£", "₽", "¥", "₮", "US$", "CA$", "AU$", "NZ$", "C$", "R$",
    ] {
        for space in ["", " ", "\u{00a0}", "\u{202f}", "\t"] {
            let line = format!("({symbol}{space}1,234.50) from pot");
            assert_eq!(parse_leading_units(&line), Some(12_345_000), "{line}");
        }
    }
    assert_eq!(parse_leading_units("$\u{a0}1.00"), Some(UNIT_SCALE));
    assert_eq!(parse_leading_units("₮ -26.00"), Some(-26 * UNIT_SCALE));
    assert_eq!(parse_leading_units("$ from pot 1"), None);
    assert_eq!(parse_leading_units("€"), None);
}

#[test]
fn spaces_around_blinds_preserve_the_ante_and_require_valid_trailing_tokens() {
    use pd_parsers::group_a::ps_common::parse_stakes_parens;
    assert_eq!(
        parse_stakes_parens("1,500 / 3,000 / 350 USD"),
        Some((1_500 * UNIT_SCALE, 3_000 * UNIT_SCALE, 350 * UNIT_SCALE))
    );
    assert_eq!(parse_stakes_parens("1 / 2 stack"), None);
    assert_eq!(parse_stakes_parens("1 / bad USD"), None);
    assert_eq!(parse_stakes_parens("1 2 / 3 USD"), None);
    assert_eq!(
        parse_stakes_parens("$\u{a0}1 / $\u{202f}2 USD"),
        Some((UNIT_SCALE, 2 * UNIT_SCALE, 0))
    );
}
