use pd_model::{canonicalize_and_verify, GameFormat, GameType, Room, UNIT_SCALE};
use pd_parsers::parse_hand_auto;

#[test]
fn partypoker_spins_sidepot_uncalled_and_out_of_order_allin() {
    let spins_sidepot = "\
***** Hand History For Game 17964170574227ukmkx6b45o *****
30/60 Tourney Texas Holdem Game Table (NL) (SNG JackPot Tournament #424692901) (Buyin $0.92 + $0.08) - Fri Dec 04 15:43:53 EST 2026
Table (424692901) Table #1 (Real Money) -- Seat 1 is the button
Total number of players : 3/3
Seat 1: Player3 (443)
Seat 2: Player1 (163)
Seat 3: Hero (294)
Player1 posts small blind (30)
Hero posts big blind (60)
** Dealing down cards **
Dealt to Hero [ 8c, 8h ]
Player3 raises 443 to 443
Player3 is all-In.
Player1 calls (133)
Player1 is all-In.
Hero calls (234)
Hero is all-In.
Creating Main Pot with  489 with Player1
Creating Side Pot 1 with 262 with Hero
** Dealing Flop ** :  [ Qh, 4d, 7d ]
** Dealing Turn ** :  [ 6d ]
** Dealing River ** :  [ 4s ]
** Summary **
Main Pot: 489 Side Pot 1: 262 
Board: [ Qh, 4d, 7d, 6d, 4s ]
Player3 balance 149, bet 443, collected 149, lost 294[ Tc, Ad ] [ a pair of fours -- Ad,Qh,Tc,4d,4s ]
Player1 balance 489, bet 163, collected 489, net +326[ 2d, Qc ] [ two pairs, queens and fours -- Qc,Qh,7d,4d,4s ]
Hero balance 262, bet 294, collected 262, lost 32[ 8c, 8h ] [ two pairs, eights and fours -- Qh,8c,8h,4d,4s ]
";

    let raw = parse_hand_auto(spins_sidepot).expect("parse SPINS side pot");
    assert_eq!(raw.room, Room::PartyPoker);
    assert_eq!(raw.format, GameFormat::BlastSpin);
    assert_eq!(raw.game_type, GameType::Nlh);
    assert_eq!(raw.tournament_id.as_deref(), Some("424692901"));
    assert_eq!(raw.buyin_cents, 100);
    assert_eq!(raw.sb_units, 30 * UNIT_SCALE);
    assert_eq!(raw.bb_units, 60 * UNIT_SCALE);

    let ch = canonicalize_and_verify(raw, 1, 1).expect("canonicalize SPINS side pot");
    assert_eq!(ch.accounting.imbalance_units, 0);
    assert_eq!(ch.accounting.total_returned, 149 * UNIT_SCALE);
    assert_eq!(ch.accounting.total_collected, 751 * UNIT_SCALE);

    let p3 = ch.players.iter().find(|p| p.player_name == "Player3").unwrap();
    assert_eq!(p3.rec.hole_len, 2);
    assert_eq!(p3.total_returned, 149 * UNIT_SCALE);
    assert_eq!(p3.total_collected, 0);
    assert_eq!(p3.rec.net_units, -294 * UNIT_SCALE);

    let p1 = ch.players.iter().find(|p| p.player_name == "Player1").unwrap();
    assert_eq!(p1.rec.net_units, 326 * UNIT_SCALE);

    let hero = ch.players.iter().find(|p| p.player_name == "Hero").unwrap();
    assert_eq!(hero.rec.net_units, -32 * UNIT_SCALE);

    // Delayed `Hero is all-In.` after `Dealt to Hero` and `Player3 folds` when Hero posted SB all-in
    let delayed_allin = "\
***** Hand History For Game 1796416067865sn334unexa *****
10/20 Tourney Texas Holdem Game Table (NL) (SNG JackPot Tournament #424692652) (Buyin $0.92 + $0.08) - Fri Dec 04 15:27:36 EST 2026
Table (424692652) Table #1 (Real Money) -- Seat 1 is the button
Total number of players : 3/3
Seat 1: Player3 (620)
Seat 2: Hero (10)
Seat 3: Player2 (270)
Hero posts small blind (10)
Player2 posts big blind (20)
** Dealing down cards **
Dealt to Hero [ Kd, 9d ]
Player3 folds 
Hero is all-In.
Creating Main Pot with  20 with Hero
** Dealing Flop ** :  [ Ac, 4h, 3s ]
** Dealing Turn ** :  [ 5d ]
** Dealing River ** :  [ 9c ]
** Summary **
Main Pot: 20 
Board: [ Ac, 4h, 3s, 5d, 9c ]
Player3 balance 620, didn't bet (folded)
Hero balance 20, bet 10, collected 20, net +10[ Kd, 9d ] [ a pair of nines -- Ac,Kd,9d,9c,5d ]
Player2 balance 260, bet 20, collected 10, lost 10[ Qs, 2c ] [ high card ace -- Ac,Qs,9c,5d,4h ]
";
    let raw2 = parse_hand_auto(delayed_allin).expect("parse delayed all-in");
    let ch2 = canonicalize_and_verify(raw2, 1, 2).expect("canonicalize delayed all-in");
    assert_eq!(ch2.accounting.imbalance_units, 0);
    assert_eq!(ch2.accounting.total_returned, 10 * UNIT_SCALE);
    let h2 = ch2.players.iter().find(|p| p.player_name == "Hero").unwrap();
    assert!(h2.is_allin);
    assert_eq!(h2.rec.net_units, 10 * UNIT_SCALE);
}

#[test]
fn partypoker_mtt_antes_sits_out_disconnected_and_dead_sb() {
    let mtt = "\
***** Hand History For Game 1705432236714umtn34qiyck *****
250/500 Tourney Texas Holdem Game Table (NL) (MTT Tournament #378438872) (Buyin $10.0 + $1.0) - Tue Jan 16 14:10:06 EST 2024
Table (378438872) Table #3 (Real Money) -- Seat 4 is the button
Total number of players : 4/8
Seat 2: Player2 (52700)
Seat 4: Hero (48900)
Seat 5: Player5 (48876)
Seat 6: Player6 (53050)
Seat 8: SitOut8 (50000)
Player2 posts ante (50)
Hero posts ante (50)
Player5 posts ante (50)
Player6 posts ante (50)
Player5 posts small blind (250)
Player6 posts big blind (500)
** Dealing down cards **
Dealt to Hero [ 9c, 8d ]
Player2 raises 1500 to 1500
Hero could not respond in time.(disconnected)
Hero folds
Player5 folds
Player6 folds
** Summary **
Main Pot: 1450
Player2 balance 53800, bet 1550, collected 2450, net +900
Hero balance 48850, lost 50 (folded)
Player5 balance 48576, lost 300 (folded)
Player6 balance 52500, lost 550 (folded)
SitOut8 balance 50000, sits out
";
    let raw = parse_hand_auto(mtt).expect("parse PartyPoker MTT");
    assert_eq!(raw.room, Room::PartyPoker);
    assert_eq!(raw.format, GameFormat::Mtt);
    assert_eq!(raw.tournament_id.as_deref(), Some("378438872"));
    assert_eq!(raw.buyin_cents, 1100);
    assert_eq!(raw.seats.len(), 4, "inactive sits out seat must be dropped");
    assert!(raw.seats.iter().all(|s| s.player_name != "SitOut8"));

    let ch = canonicalize_and_verify(raw, 1, 1).expect("canonicalize PartyPoker MTT");
    assert_eq!(ch.accounting.imbalance_units, 0);
    assert_eq!(ch.accounting.total_returned, 1000 * UNIT_SCALE);
}

#[test]
fn partypoker_cash_fastforward_plo_and_no_888_collision() {
    let cash_nlh = "\
***** Hand History For Game 223344556677 *****
$0.50/$1 USD NL Texas Hold'em - Tue Jan 16 14:10:06 EST 2024
Table Badwater (Real Money) -- Seat 1 is the button
Total number of players : 2/6
Seat 1: BTN_Hero ($100 USD)
Seat 2: BB_Villain ($100 USD)
BTN_Hero posts small blind [$0.50 USD].
BB_Villain posts big blind [$1 USD].
** Dealing down cards **
Dealt to BTN_Hero [ Ah, Kh ]
BTN_Hero raises [$2 USD] to [$2.50 USD]
BB_Villain calls [$1.50 USD].
** Dealing Flop ** : [ Ad, 7c, 2s ]
BB_Villain checks
BTN_Hero bets [$3 USD].
BB_Villain calls [$3 USD].
** Dealing Turn ** : [ 9h ]
BB_Villain checks
BTN_Hero checks
** Dealing River ** : [ 3d ]
BB_Villain checks
BTN_Hero checks
** Summary **
Main Pot: $10.45 | Rake $0.55
Board: [ Ad, 7c, 2s, 9h, 3d ]
BTN_Hero balance $104.95, bet $5.50, collected $10.45, net +$4.95 [ Ah, Kh ] [ a pair of aces -- Ah,Ad,Kh,9h,7c ]
BB_Villain balance $94.50, bet $5.50, lost $5.50 [ Qc, Jc ] [ high card ace -- Ad,Qc,Jc,9h,7c ]
";
    let raw_c = parse_hand_auto(cash_nlh).expect("parse PartyPoker Cash");
    assert_eq!(raw_c.room, Room::PartyPoker);
    assert_eq!(raw_c.format, GameFormat::Cash);
    assert_eq!(raw_c.game_type, GameType::Nlh);
    let ch_c = canonicalize_and_verify(raw_c, 1, 1).expect("canonicalize PartyPoker Cash");
    assert_eq!(ch_c.accounting.imbalance_units, 0);
    assert_eq!(ch_c.accounting.rake_units, 5500);

    let ff_plo5 = "\
***** Hand History For Game 223344556688 *****
€0.25/€0.50 EUR PL Omaha 5 FastForward - Tue Jan 16 14:10:06 CET 2024
Table FastTable (Real Money) -- Seat 1 is the button
Total number of players : 2/6
Seat 1: A (€50 EUR)
Seat 2: B (€50 EUR)
A posts small blind (€0.25)
B posts big blind (€0.50)
** Dealing down cards **
A folds
** Summary **
Main Pot: €0.50
A balance €49.75, lost €0.25 (folded)
B balance €50.25, bet €0.50, collected €0.75, net +€0.25
";
    let raw_ff = parse_hand_auto(ff_plo5).expect("parse PartyPoker FF PLO5");
    assert_eq!(raw_ff.room, Room::PartyPoker);
    assert_eq!(raw_ff.format, GameFormat::SnapZoom);
    assert_eq!(raw_ff.game_type, GameType::Plo5);
    let ch_ff = canonicalize_and_verify(raw_ff, 1, 2).expect("canonicalize FF PLO5");
    assert_eq!(ch_ff.accounting.imbalance_units, 0);

    // Ensure 888poker still parses cleanly as 888poker!
    let p888 = "\
#Game No : 682735852
***** 888poker Hand History for Game 682735852 *****
$0.05/$0.10 Blinds No Limit Holdem - *** 11 08 2024 19:20:42
Table Miami 6 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Hero ( $10 )
Seat 2: Villain ( $10 )
Hero posts small blind [$0.05]
Villain posts big blind [$0.10]
** Dealing down cards **
Hero folds
** Summary **
Villain collected [ $0.10 ]
";
    let raw_888 = parse_hand_auto(p888).expect("parse 888");
    assert_eq!(raw_888.room, Room::Poker888);
}

#[test]
fn partypoker_and_native_coinpoker_split_hands_str() {
    let combined = "\
***** Hand History For Game 17964170574227ukmkx6b45o *****
line2
body1

***** Hand History For Game 1796417102119xvi64oux6o *****
line2
body2

Hand #3937070001: NLH (700/1,400/238) 2026/05/03 19:04:38 EEST
Tournament 'WPM-L' '52001' 6-max Seat #1 is the button
body3

Hand #3999300032: PLO 4 (300/600/90) 2026/05/03 21:38:26 EDT
Tournament 'PLO' '53309' 7-max Seat #1 is the button
body4
";
    let chunks = pd_parsers::archive::split_hands_str(combined);
    assert_eq!(chunks.len(), 4, "expected 4 split hands, got: {chunks:#?}");
    assert!(chunks[0].starts_with("***** Hand History For Game 17964170574227ukmkx6b45o"));
    assert!(chunks[1].starts_with("***** Hand History For Game 1796417102119xvi64oux6o"));
    assert!(chunks[2].starts_with("Hand #3937070001: NLH"));
    assert!(chunks[3].starts_with("Hand #3999300032: PLO 4"));
}

