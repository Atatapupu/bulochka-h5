//! Regression: 888 cash header stakes must survive a short all-in big blind.

use pd_model::{GameFormat, UNIT_SCALE};
use pd_parsers::group_a::p888::P888Parser;
use pd_parsers::RoomParser;

fn cash_hand(header: &str, sb_post: &str, bb_post: &str, bb_stack: &str) -> String {
    format!(
        "\
#Game No : 3001
***** 888poker Hand History for Game 3001 *****
{header} Blinds No Limit Holdem - *** 02 05 2026 19:15:14
Table Alpha 6 Max (Real Money)
Seat 3 is the button
Total number of players : 3
Seat 1: Hero ( {bb_stack} )
Seat 3: Bob ( $500 )
Seat 5: Cat ( $500 )
Cat posts small blind [{sb_post}]
Hero posts big blind [{bb_post}]
** Dealing down cards **
Dealt to Hero [ As, Ks ]
Bob raises [$15]
Cat folds
** Dealing flop ** [ 2d, 5c, 9h ]
** Dealing turn ** [ Qs ]
** Dealing river ** [ 3c ]
** Summary **
Hero shows [ As, Ks ]
Hero collected [ $8 ]
"
    )
}

// P8C-1: header $2/$5, BB all-in short for $3 -> stakes stay 2/5, no repair flag.
#[test]
fn cash_short_bb_keeps_header_stakes() {
    let raw = cash_hand("$2/$5", "$2", "$3", "$3");
    let p = P888Parser.parse_hand(&raw).expect("parse 888 cash");
    assert_eq!(p.format, GameFormat::Cash);
    assert_eq!(p.sb_units, 2 * UNIT_SCALE);
    assert_eq!(p.bb_units, 5 * UNIT_SCALE);
    assert!(!p.fixed_short_bb);
}

// P8C-1: same for another non-1:2 ladder, 0.10/0.25 with a 0.15 all-in BB.
#[test]
fn cash_short_bb_keeps_header_stakes_micro() {
    let raw = cash_hand("$0.10/$0.25", "$0.10", "$0.15", "$0.15");
    let p = P888Parser.parse_hand(&raw).expect("parse 888 cash micro");
    assert_eq!(p.format, GameFormat::Cash);
    assert_eq!(p.sb_units, UNIT_SCALE / 10);
    assert_eq!(p.bb_units, UNIT_SCALE / 4);
    assert!(!p.fixed_short_bb);
}

// P8C-1: a header that only repeats the short post ($2/$3 with a $3 all-in BB) is still repaired to 2/4.
#[test]
fn cash_header_equal_to_short_post_is_still_repaired() {
    let raw = cash_hand("$2/$3", "$2", "$3", "$3");
    let p = P888Parser.parse_hand(&raw).expect("parse 888 cash repaired");
    assert_eq!(p.format, GameFormat::Cash);
    assert_eq!(p.sb_units, 2 * UNIT_SCALE);
    assert_eq!(p.bb_units, 4 * UNIT_SCALE);
    assert!(p.fixed_short_bb);
}
