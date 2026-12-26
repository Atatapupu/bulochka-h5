//! A Winamax tournament has one ID, whichever path asks for it: the parser, the hand detail
//! (`pd_parsers::tournament_meta`) or the hash backfill (`pd_storage`).

use pd_model::Room;
use pd_parsers::parse_hand_auto;

const HAND: &str = "\
Winamax Poker - Tournament \"EXAMPLE DAILY\" buyIn: 9€ + 1€ level: 1 - HandId: #3865470579284901889-1-1767614400 - Holdem no limit (10/50/100) - 2026/01/05 12:00:00 UTC
Table: 'EXAMPLE DAILY(900000003)#001' 6-max (real money) Seat #1 is the button
Seat 1: NickA (10000)
Seat 2: PlayerB (10000)
Seat 3: PlayerC (10000)
*** ANTE/BLINDS ***
NickA posts ante 10
PlayerB posts ante 10
PlayerC posts ante 10
PlayerB posts small blind 50
PlayerC posts big blind 100
Dealt to NickA [As Kd]
*** PRE-FLOP ***
NickA raises 150 to 250
PlayerB folds
PlayerC calls 150
*** FLOP *** [Ah 7c 2d]
PlayerC checks
NickA bets 300
PlayerC folds
NickA collected 880 from pot
*** SUMMARY ***
Total pot 880 | No rake
Board: [Ah 7c 2d]
Seat 1: NickA (button) won 880";

fn ids(raw: &str) -> [Option<String>; 3] {
    [
        parse_hand_auto(raw).unwrap().tournament_id,
        pd_parsers::tournament_meta::extract_tournament_id_from_raw(Room::Winamax, raw),
        pd_storage::extract_tournament_id_from_raw(Room::Winamax, raw),
    ]
}

fn same(id: &str) -> [Option<String>; 3] {
    std::array::from_fn(|_| Some(id.to_owned()))
}

#[test]
fn every_path_reads_the_same_tournament_id() {
    let without_number = HAND.replace("(900000003)#001", "");
    for (case, raw) in [
        ("number in the table title", HAND.to_owned()),
        ("apostrophes in the title", HAND.replace("EXAMPLE DAILY(", "L'EXEMPLE D'UN SOIR(")),
        ("another number in the title", HAND.replace("EXAMPLE DAILY", "EXAMPLE TOURNAMENT #3")),
        ("table size after the number", HAND.replace("#001'", "#001 (6-max)'")),
        ("Windows line endings and a BOM", format!("\u{feff}{}", HAND.replace('\n', "\r\n"))),
        // The first HandId segment is `900000003 << 32 | (table + 1)`: two tables of one tournament
        // used to get two different IDs here.
        ("no number, table 0", without_number.clone()),
        ("no number, table 41", without_number.replace("4901889-", "4901930-")),
    ] {
        assert_eq!(ids(&raw), same("900000003"), "{case}");
    }
}

#[test]
fn hand_ids_without_a_tournament_half_stay_whole() {
    let without_number = HAND.replace("(900000003)#001", "");
    // `20881991607 >> 32` is 4, but its lower half is no table number.
    for short in ["9100001", "20881991607"] {
        let raw = without_number.replace("3865470579284901889", short);
        assert_eq!(ids(&raw), same(short));
    }
}

#[test]
fn cash_hands_have_no_tournament_id() {
    let header = "Winamax Poker - CashGame - HandId: #3865470579284901889-1-1767614400 - Holdem no limit (0.50€/1€) - 2026/01/05 12:00:00 UTC\nTable: 'Nice 07' 6-max (real money) Seat #1 is the button\n";
    assert_eq!(
        pd_parsers::tournament_meta::extract_tournament_id_from_raw(Room::Winamax, header),
        None
    );
}
