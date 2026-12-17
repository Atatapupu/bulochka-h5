//! Regression tests for v5.0.109 room parsing, pot-accounting, blind recovery, and short-BB rules.
//! All hand IDs, tournament IDs, table names, timestamps, and player handles are synthetic.

use pd_model::pot_layers::has_capped_individual_short_ante;
use pd_model::{canonicalize_and_verify, ActionKind, QuarantineReason, Room, Street};
use pd_parsers::parse_hand_auto;

fn assert_ok(raw_text: &str, expected_room: Room, label: &str) -> pd_model::CanonicalHand {
    let raw = parse_hand_auto(raw_text).unwrap_or_else(|e| panic!("{label} parse failed: {e:?}"));
    assert_eq!(raw.room, expected_room, "{label} room mismatch");
    let ch = canonicalize_and_verify(raw, 1, 1)
        .unwrap_or_else(|e| panic!("{label} canonicalize failed: {e:?}"));
    assert_eq!(ch.accounting.imbalance_units, 0, "{label} imbalance != 0");
    ch
}

#[test]
fn ipoker_preflop_uncalled_ante_excluded_bet_and_short_bb_call_and_tocall() {
    // 1) Preflop steal with ante: put=260, net=110, XML bet="250" (= put - ante).
    let steal_xml = r#"<session sessioncode="910001"><general><nickname>IpHero</nickname><gametype>Holdem NL 50/100</gametype><currency>USD</currency><tablename>IpTable1</tablename><tablesize>6</tablesize></general>
<game gamecode="910101"><general><startdate>2026-05-01 12:00:00</startdate><smallblind>50</smallblind><bigblind>100</bigblind><rake>0</rake><players>
<player seat="1" name="IpHero" chips="2000" dealer="1" win="280" bet="250"/>
<player seat="2" name="IpVillain" chips="2000" dealer="0" win="0" bet="60"/>
<player seat="3" name="IpBB" chips="2000" dealer="0" win="0" bet="110"/></players></general>
<round no="0"><action no="1" player="IpHero" type="15" sum="10"/><action no="2" player="IpVillain" type="15" sum="10"/><action no="3" player="IpBB" type="15" sum="10"/><action no="4" player="IpVillain" type="1" sum="50"/><action no="5" player="IpBB" type="2" sum="100"/></round>
<round no="1"><cards type="Pocket" player="IpHero">SA HK</cards><action no="6" player="IpHero" type="23" sum="250"/><action no="7" player="IpVillain" type="0" sum="0"/><action no="8" player="IpBB" type="0" sum="0"/></round>
</game></session>"#;
    let ch1 = assert_ok(steal_xml, Room::IPoker, "ipoker ante-excluded bet");
    let hero1 = ch1.players.iter().find(|p| p.player_name == "IpHero").unwrap();
    assert_eq!(hero1.total_put_in, 2_600_000);
    assert_eq!(hero1.total_returned, 1_500_000);
    assert_eq!(hero1.total_collected, 2_800_000);

    // 2) Short all-in BB (39 < SB 50, missing <bigblind> -> nominal bb = 100): two callers put 100,
    // SB completes +50 to 100, and folding seat has preflop to_call = 100 (full nominal BB, not SB 50).
    let short_bb_xml = r#"<session sessioncode="910002"><general><nickname>IpHero</nickname><gametype>Holdem NL 50/100</gametype><currency>USD</currency><tablename>IpTable2</tablename><tablesize>5</tablesize></general>
<game gamecode="910102"><general><startdate>2026-05-01 12:01:00</startdate><smallblind>50</smallblind><rake>0</rake><players>
<player seat="1" name="IpBtn" chips="2000" dealer="1" win="339" bet="100"/>
<player seat="2" name="IpSB" chips="2000" dealer="0" win="0" bet="100"/>
<player seat="3" name="IpShortBB" chips="39" dealer="0" win="0" bet="39"/>
<player seat="4" name="IpUTG" chips="2000" dealer="0" win="0" bet="100"/>
<player seat="5" name="IpCO" chips="2000" dealer="0" win="0" bet="0"/></players></general>
<round no="0"><action no="1" player="IpSB" type="1" sum="50"/><action no="2" player="IpShortBB" type="2" sum="39"/></round>
<round no="1"><cards type="Pocket" player="IpBtn">SA SK</cards><cards type="Pocket" player="IpShortBB">C4 D2</cards><cards type="Pocket" player="IpUTG">H9 C8</cards><cards type="Pocket" player="IpSB">D9 S8</cards><action no="3" player="IpUTG" type="3" sum="100"/><action no="4" player="IpCO" type="0" sum="0"/><action no="5" player="IpBtn" type="3" sum="100"/><action no="6" player="IpSB" type="3" sum="50"/></round>
<round no="2"><cards type="Flop">HA D7 S2</cards><action no="7" player="IpSB" type="4" sum="0"/><action no="8" player="IpUTG" type="4" sum="0"/><action no="9" player="IpBtn" type="4" sum="0"/></round>
<round no="3"><cards type="Turn">C3</cards><action no="10" player="IpSB" type="4" sum="0"/><action no="11" player="IpUTG" type="4" sum="0"/><action no="12" player="IpBtn" type="4" sum="0"/></round>
<round no="4"><cards type="River">S9</cards><action no="13" player="IpSB" type="4" sum="0"/><action no="14" player="IpUTG" type="4" sum="0"/><action no="15" player="IpBtn" type="4" sum="0"/></round>
</game></session>"#;
    let ch2 = assert_ok(short_bb_xml, Room::IPoker, "ipoker short bb nominal cur_bet");
    assert_eq!(ch2.hand_rec.bb_units, 1_000_000);
    let co_fold = ch2
        .events
        .iter()
        .find(|e| e.street == Street::Preflop as u8 && e.action == ActionKind::Fold as u8)
        .expect("IpCO preflop fold event must exist");
    assert_eq!(
        co_fold.effective_amount, 1_000_000,
        "preflop fold facing short all-in BB 39 must face nominal BB 100 (1_000_000), not SB 50"
    );

    // 3) Short all-in BB in [SB, 2*SB) (e.g. SB=1200, ShortBB=1204 all-in, missing <bigblind> -> nominal bb=2400).
    let short_bb_above_sb_xml = r#"<session sessioncode="910003"><general><nickname>IpHero</nickname><gametype>Tournament Holdem NL</gametype><tablename>IpTable3</tablename><tablesize>5</tablesize></general>
<game gamecode="910103"><general><startdate>2026-05-01 12:02:00</startdate><smallblind>1200</smallblind><rake>0</rake><players>
<player seat="1" name="IpBtn" chips="20000" dealer="1" win="6004" bet="2400"/>
<player seat="2" name="IpSB" chips="20000" dealer="0" win="0" bet="2400"/>
<player seat="3" name="IpShortBB" chips="1204" dealer="0" win="0" bet="1204"/>
<player seat="4" name="IpCO" chips="20000" dealer="0" win="0" bet="0"/></players></general>
<round no="0"><action no="1" player="IpSB" type="1" sum="1200"/><action no="2" player="IpShortBB" type="2" sum="1204"/></round>
<round no="1"><cards type="Pocket" player="IpBtn">SA SK</cards><cards type="Pocket" player="IpShortBB">C4 D2</cards><cards type="Pocket" player="IpSB">D9 S8</cards><action no="3" player="IpCO" type="0" sum="0"/><action no="4" player="IpBtn" type="3" sum="2400"/><action no="5" player="IpSB" type="3" sum="1200"/></round>
<round no="2"><cards type="Flop">HA D7 S2</cards><action no="6" player="IpSB" type="4" sum="0"/><action no="7" player="IpBtn" type="4" sum="0"/></round>
<round no="3"><cards type="Turn">C3</cards><action no="8" player="IpSB" type="4" sum="0"/><action no="9" player="IpBtn" type="4" sum="0"/></round>
<round no="4"><cards type="River">S9</cards><action no="10" player="IpSB" type="4" sum="0"/><action no="11" player="IpBtn" type="4" sum="0"/></round>
</game></session>"#;
    let ch3 = assert_ok(short_bb_above_sb_xml, Room::IPoker, "ipoker short bb [SB, 2*SB)");
    assert_eq!(ch3.hand_rec.bb_units, 24_000_000);
    let co_fold3 = ch3
        .events
        .iter()
        .find(|e| e.street == Street::Preflop as u8 && e.action == ActionKind::Fold as u8)
        .expect("IpCO fold in ch3");
    assert_eq!(co_fold3.effective_amount, 24_000_000);
}

#[test]
fn winamax_side_pot_uncalled_normalized_excess_and_collapsed_multi_pot_tags() {
    // Collapsed Main + Side pot 1 + renumbered side pot (anonymized Winamax pattern)
    let wmx_collapsed = "\
Winamax Poker - Tournament \"TEST_MTT_A\" buyIn: 18€ + 2€ level: 7 - HandId: #9100001-1-1700000001 - Holdem no limit (70/300/600) - 2026/05/01 08:27:01 UTC
Table: 'TEST_MTT_A(100001)#002' 6-max (real money) Seat #1 is the button
Seat 1: WmxP1 (117782)
Seat 2: WmxP2 (43378)
Seat 3: WmxP3 (4064)
Seat 4: WmxP4 (26013)
Seat 5: WmxP5 (30408)
Seat 6: WmxP6 (18612)
*** ANTE/BLINDS ***
WmxP2 posts ante 70
WmxP3 posts ante 70
WmxP1 posts ante 70
WmxP4 posts ante 70
WmxP5 posts ante 70
WmxP6 posts ante 70
WmxP2 posts small blind 300
WmxP3 posts big blind 600
Dealt to WmxP6 [7h Ah]
*** PRE-FLOP ***
WmxP4 calls 600
WmxP5 folds
WmxP6 calls 600
WmxP1 folds
WmxP2 folds
WmxP3 raises 3394 to 3994 and is all-in
WmxP4 calls 3394
WmxP6 raises 14548 to 18542 and is all-in
WmxP4 calls 14548
*** FLOP *** [2h 4s 5s]
*** TURN *** [2h 4s 5s][2c]
*** RIVER *** [2h 4s 5s 2c][Th]
*** SHOW DOWN ***
WmxP4 shows [Qh Jc] (One pair : 2)
WmxP3 shows [Ac 7c] (One pair : 2)
WmxP6 shows [7h Ah] (One pair : 2)
WmxP6 collected 35447 from side pot 1
WmxP3 collected 6351 from main pot
*** SUMMARY ***
Total pot 41798 | No rake
Board: [2h 4s 5s 2c Th]
Seat 3: WmxP3 (big blind) showed [Ac 7c] and won 6351 with One pair : 2
Seat 4: WmxP4 showed [Qh Jc] and lost with One pair : 2
Seat 6: WmxP6 showed [7h Ah] and won 35447 with One pair : 2";
    let ch1 = assert_ok(wmx_collapsed, Room::Winamax, "winamax collapsed multi-pot split");
    let p3 = ch1.players.iter().find(|p| p.player_name == "WmxP3").unwrap();
    let p6 = ch1.players.iter().find(|p| p.player_name == "WmxP6").unwrap();
    assert_eq!(p3.total_collected, 63_510_000);
    assert_eq!(p6.total_collected, 354_470_000);

    // Side pot return where Winamax omits Uncalled bet returned and writes `collected X from side pot 1`
    let wmx_side_uncalled = "\
Winamax Poker - Tournament \"TEST_MTT_B\" buyIn: 9€ + 1€ level: 5 - HandId: #9100002-1-1700000002 - Holdem no limit (100/200) - 2026/05/02 10:00:00 UTC
Table: 'TEST_MTT_B(100002)#001' 2-max (real money) Seat #1 is the button
Seat 1: Alpha (2000)
Seat 2: Bravo (500)
*** ANTE/BLINDS ***
Alpha posts small blind 100
Bravo posts big blind 200
Dealt to Alpha [As Ks]
*** PRE-FLOP ***
Alpha raises 1900 to 2000 and is all-in
Bravo calls 300 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h][Js]
*** RIVER *** [2c 7d 9h Js][4d]
*** SHOW DOWN ***
Alpha shows [As Ks] (High card : Ace)
Bravo shows [Qd Qc] (One pair : Queens)
Alpha collected 1500 from side pot 1
Bravo collected 1000 from main pot
*** SUMMARY ***
Total pot 2500 | No rake
Board: [2c 7d 9h Js 4d]
Seat 1: Alpha (small blind) showed [As Ks] and won 1500 with High card : Ace
Seat 2: Bravo (big blind) showed [Qd Qc] and won 1000 with One pair : Queens";
    let ch2 = assert_ok(wmx_side_uncalled, Room::Winamax, "winamax side pot uncalled");
    let alpha = ch2.players.iter().find(|p| p.player_name == "Alpha").unwrap();
    assert_eq!(alpha.total_returned, 15_000_000);
    assert_eq!(alpha.total_collected, 0);

    // Winamax `normalized_excess` deducted with `total_returned == 0` when short caller folds after capping
    let wmx_norm_excess = "\
Winamax Poker - Tournament \"TEST_MTT_B\" buyIn: 9€ + 1€ level: 5 - HandId: #9100003-1-1700000003 - Holdem no limit (100/200) - 2026/05/02 10:05:00 UTC
Table: 'TEST_MTT_B(100002)#001' 3-max (real money) Seat #1 is the button
Seat 1: Alpha (1000)
Seat 2: Bravo (2000)
Seat 3: Charlie (500)
*** ANTE/BLINDS ***
Bravo posts small blind 100
Charlie posts big blind 200
Dealt to Alpha [As Ah]
*** PRE-FLOP ***
Alpha raises 800 to 1000 and is all-in
Bravo calls 1900 and is all-in
Charlie folds
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h][Js]
*** RIVER *** [2c 7d 9h Js][4d]
*** SHOW DOWN ***
Alpha shows [As Ah] (One pair : Aces)
Bravo shows [Kc Qd] (High card : King)
Alpha collected 2200 from main pot
Bravo collected 1000 from side pot 1
*** SUMMARY ***
Total pot 3200 | No rake
Board: [2c 7d 9h Js 4d]
Seat 1: Alpha (button) showed [As Ah] and won 2200 with One pair : Aces
Seat 2: Bravo (small blind) showed [Kc Qd] and lost with High card : King";
    assert_ok(wmx_norm_excess, Room::Winamax, "winamax normalized excess");
}

#[test]
fn wpn_side_pot_space_parens_folded_uncalled_3way_remainder_and_level_recovery() {
    // 1) `Side pot (1) N` whitespace + 3-way full odd-chip remainder (`45866 / 45866 / 45868`)
    let wpn_3way = "\
Game Hand #9200001 - Tournament #900001 - Holdem (No Limit) - Level 26 (8000/16000) - 2026/05/01 22:19:50 UTC
Table 'TestT1' 8-max Seat #6 is the button
Seat 1: WpnP1 (670450)
Seat 2: WpnP2 (806998)
Seat 3: WpnP3 (2265072)
Seat 4: WpnP4 (505458)
Seat 5: WpnP5 (1861650)
Seat 6: WpnP6 (1113834)
Seat 7: WpnP7 (553100)
Seat 8: WpnP8 (214550)
WpnP1 posts ante 2400
WpnP2 posts ante 2400
WpnP3 posts ante 2400
WpnP4 posts ante 2400
WpnP5 posts ante 2400
WpnP6 posts ante 2400
WpnP7 posts ante 2400
WpnP8 posts ante 2400
WpnP7 posts the small blind 8000
WpnP8 posts the big blind 16000
*** HOLE CARDS ***
WpnP1 folds
WpnP2 folds
WpnP3 raises 36800 to 36800
WpnP4 folds
WpnP5 folds
WpnP6 calls 36800
WpnP7 folds
WpnP8 calls 20800
*** FLOP *** [Jd Ad 6d]
Main pot 137600
WpnP8 checks
WpnP3 checks
WpnP6 checks
*** TURN *** [Jd Ad 6d] [7d]
Main pot 137600
WpnP8 checks
WpnP3 checks
WpnP6 checks
*** RIVER *** [Jd Ad 6d 7d] [9d]
Main pot 137600
WpnP8 checks
WpnP3 checks
WpnP6 checks
*** SHOW DOWN ***
Main pot 137600
WpnP3: shows [7s Ts]
WpnP6: shows [Tc 9c]
WpnP8: shows [Jc 4c]
WpnP6 collected 45866 from main pot
WpnP3 collected 45866 from main pot
WpnP8 collected 45868 from main pot
*** SUMMARY ***
Total pot 137600
Seat 1: WpnP1 folded on the Pre-Flop and did not bet
Seat 2: WpnP2 folded on the Pre-Flop and did not bet
Seat 3: WpnP3 showed [7s Ts] and won 45866 with Flush [Ad Jd 9d 7d 6d]
Seat 4: WpnP4 folded on the Pre-Flop and did not bet
Seat 5: WpnP5 folded on the Pre-Flop and did not bet
Seat 6: WpnP6 (button) showed [Tc 9c] and won 45866 with Flush [Ad Jd 9d 7d 6d]
Seat 7: WpnP7 (small blind) folded on the Pre-Flop
Seat 8: WpnP8 (big blind) showed [Jc 4c] and won 45868 with Flush [Ad Jd 9d 7d 6d]";
    assert_ok(wpn_3way, Room::Wpn, "wpn 3way full remainder split");

    // Negative controls: unequal 45865/45866/45869 MUST reject, and non-WPN room with 45866/45866/45868 MUST reject
    let wpn_bad_split = wpn_3way
        .replace("WpnP6 collected 45866", "WpnP6 collected 45865")
        .replace("WpnP8 collected 45868", "WpnP8 collected 45869");
    let bad_wpn = parse_hand_auto(&wpn_bad_split).and_then(|r| canonicalize_and_verify(r, 1, 1));
    assert!(
        matches!(bad_wpn, Err(QuarantineReason::ChipImbalance { .. })),
        "unequal 45865/45866/45869 must reject: {bad_wpn:?}"
    );
    let ps_3way_non_wpn = "\
PokerStars Hand #9200002: Tournament #900001, $200+$15 USD Hold'em No Limit - Level XXVI (8000/16000) - 2026/05/01 22:20:00 UTC
Table 'TestT1' 8-max Seat #6 is the button
Seat 1: PsP1 (100000 in chips)
Seat 2: PsP2 (100000 in chips)
Seat 3: PsP3 (2265072 in chips)
Seat 4: PsP4 (100000 in chips)
Seat 5: PsP5 (100000 in chips)
Seat 6: PsP6 (1113834 in chips)
Seat 7: PsP7 (100000 in chips)
Seat 8: PsP8 (214550 in chips)
PsP1: posts the ante 2400
PsP2: posts the ante 2400
PsP3: posts the ante 2400
PsP4: posts the ante 2400
PsP5: posts the ante 2400
PsP6: posts the ante 2400
PsP7: posts the ante 2400
PsP8: posts the ante 2400
PsP7: posts small blind 8000
PsP8: posts big blind 16000
*** HOLE CARDS ***
PsP1: folds
PsP2: folds
PsP3: raises 20800 to 36800
PsP4: folds
PsP5: folds
PsP6: calls 36800
PsP7: folds
PsP8: calls 20800
*** FLOP *** [Jd Ad 6d]
*** TURN *** [Jd Ad 6d] [7d]
*** RIVER *** [Jd Ad 6d 7d] [9d]
*** SHOW DOWN ***
PsP3: shows [7s Ts] (a flush, Ace high)
PsP6: shows [Tc 9c] (a flush, Ace high)
PsP8: shows [Jc 4c] (a flush, Ace high)
PsP6 collected 45866 from pot
PsP3 collected 45866 from pot
PsP8 collected 45868 from pot
*** SUMMARY ***
Total pot 137600 | Rake 0";
    let bad_ps = parse_hand_auto(ps_3way_non_wpn).and_then(|r| canonicalize_and_verify(r, 1, 1));
    assert!(
        matches!(bad_ps, Err(QuarantineReason::ChipImbalance { .. })),
        "non-WPN room with 45866/45866/45868 must still reject: {bad_ps:?}"
    );

    // 2) WPN merged `Uncalled bet` + MTT blind level recovery (`6000/12000` header vs actual `7000/14000` posts)
    let wpn_merged_uncalled = "\
Game Hand #9200003 - Tournament #900002 - Holdem (No Limit) - Level 14 (6000/12000) - 2026/05/01 21:10:26 UTC
Table 'TestT2' 8-max Seat #2 is the button
Seat 2: WpnP2 (456501)
Seat 3: WpnP3 (368426)
Seat 5: WpnP5 (1193314)
Seat 1: WpnP1 (948196)
Seat 4: WpnP4 (114675)
Seat 6: WpnP6 (854225)
Seat 7: WpnP7 (1299223)
Seat 8: WpnP8 (797160)
WpnP1 posts ante 1750
WpnP2 posts ante 1750
WpnP3 posts ante 1750
WpnP4 posts ante 1750
WpnP5 posts ante 1750
WpnP6 posts ante 1750
WpnP7 posts ante 1750
WpnP8 posts ante 1750
WpnP3 posts the small blind 7000
WpnP4 posts the big blind 14000
*** HOLE CARDS ***
WpnP5 folds
WpnP6 folds
WpnP7 raises 29400 to 29400
WpnP8 folds
WpnP1 calls 29400
WpnP2 folds
WpnP3 folds
WpnP4 calls 15400
*** FLOP *** [6h 7h 6c]
Main pot 109200
WpnP4 bets 83525 and is all-in
WpnP7 calls 83525
WpnP1 raises 230251 to 230251
WpnP7 raises 390291 to 473816
WpnP1 folds
Uncalled bet (537017) returned to WpnP7
WpnP7 does not show
*** TURN *** [6h 7h 6c] [Td]
Main pot 359775
*** RIVER *** [6h 7h 6c Td] [Jd]
Main pot 359775
*** SHOW DOWN ***
Main pot 359775
WpnP7: shows [Ad 6d]
WpnP4: shows [Qd 7d]
WpnP7 collected 359775 from main pot
*** SUMMARY ***
Total pot 359775
Seat 2: WpnP2 (button) folded on the Pre-Flop and did not bet
Seat 3: WpnP3 (small blind) folded on the Pre-Flop
Seat 5: WpnP5 folded on the Pre-Flop and did not bet
Seat 1: WpnP1 folded on the Flop
Seat 4: WpnP4 (big blind) showed [Qd 7d] and lost
Seat 6: WpnP6 folded on the Pre-Flop and did not bet
Seat 7: WpnP7 showed [Ad 6d] and won 359775 with ThreeOfAKind [6h 6d 6c Ad Jd]
Seat 8: WpnP8 folded on the Pre-Flop and did not bet";
    let ch_merged = assert_ok(wpn_merged_uncalled, Room::Wpn, "wpn merged folded side pot uncalled");
    assert_eq!(ch_merged.hand_rec.sb_units, 70_000_000);
    assert_eq!(ch_merged.hand_rec.bb_units, 140_000_000);
    let p7 = ch_merged.players.iter().find(|p| p.player_name == "WpnP7").unwrap();
    assert_eq!(p7.total_returned + p7.total_collected, 8_967_920_000);

    let wpn_side_paren = "\
Game Hand #9200004 - Tournament #900003 - Holdem (No Limit) - Level 10 (500/1000) - 2026/05/03 12:01:00 UTC
Table 'TestT3' 3-max Seat #1 is the button
Seat 1: Alpha (20000)
Seat 2: Bravo (5000)
Seat 3: Charlie (12000)
Alpha posts ante 100
Bravo posts ante 100
Charlie posts ante 100
Bravo posts the small blind 500
Charlie posts the big blind 1000
*** HOLE CARDS ***
Alpha raises 11900 to 11900
Bravo calls 4400 and is all-in
Charlie calls 10900 and is all-in
*** FLOP *** [2c 7d 9h]
Main pot 15000 | Side pot (1) 14000
*** TURN *** [2c 7d 9h] [Js]
*** RIVER *** [2c 7d 9h Js] [4d]
*** SHOW DOWN ***
Alpha: shows [As Ah]
Bravo: shows [Ks Kh]
Charlie: shows [Qd Qc]
Alpha collected 15000 from main pot
Alpha collected 14000 from side pot-1
*** SUMMARY ***
Total pot 29000 | Main pot 15000 | Side pot (1) 14000
Seat 1: Alpha (button) showed [As Ah] and won 29000";
    assert_ok(wpn_side_paren, Room::Wpn, "wpn Side pot (1) spacing");
}

#[test]
fn clubgg_odd_cent_proportional_rake_and_per_pot_net_layers() {
    // 1) Single-pot odd-cent proportional rake + BBJ (`30.62/30.60 - 4.53 -> 28.35/28.34`)
    let clubgg_hand = "\
ROUND #9300001: PLO5 - 2026-05-01 02:00:50
02:00:50
PLO5, SB:0.50 BB:1.00 Ante:0.20
02:00:50
Table:TestPLO5, 6-max Seat #2 is the dealer.
02:00:50
Seat 3 SB CgP3 (347.96 in chips)
Seat 4 BB CgP4 (27.86 in chips)
Seat 5 UTG CgP5 (270.94 in chips)
Seat 6 MP CgP6 (166.67 in chips)
Seat 1 CO CgP1 (361.81 in chips)
Seat 2 BTN CgP2 (347.52 in chips)
posts ante (6 player 0.20)
Seat 3 posts small blind 0.50
Seat 4 posts big blind 1.00
*** HOLE CARDS ***
Dealt to Seat 4 [As Kc Qh Jd 3c]
Seat 5 raise 4.70 (Button Click) Total Bet:4.70
Seat 6 fold (Button Click)
Seat 1 fold (Button Click)
Seat 2 fold (Button Click)
Seat 3 call 4.20 (Button Click) Total Bet:4.70
Seat 4 raise 19.00 (Button Click) Total Bet:20.00
Seat 5 raise 61.20 (Button Click) Total Bet:65.90
Seat 3 fold (Button Click)
Seat 4 all-in 7.66 (Button Click) Total Bet:27.66
Seat 5: returned 38.24
*** FLOP *** [6S 9D 5H]
*** TURN *** [6S 9D 5H] [8H]
*** RIVER *** [6S 9D 5H 8H] [7C]
*** SHOW DOWN ***
*** SUMMARY ***
Total pot:61.22 Rake:4.28 Pot Count:1 Bad Beat Jackpot fee:0.25
Seat 4 Collects 30.62 from main pot
Seat 5 Collects 30.60 from main pot
Board [6s 9d 5h 8h 7c]";
    let ch = assert_ok(clubgg_hand, Room::ClubGG, "clubgg odd-cent split");
    let s4 = ch.players.iter().find(|p| p.player_name == "CgP4").unwrap();
    let s5 = ch.players.iter().find(|p| p.player_name == "CgP5").unwrap();
    assert_eq!(s4.total_collected, 283_500);
    assert_eq!(s5.total_collected, 283_400);

    // 2) Multi-pot PLO5 (`Pot Idx 0`: 96.80 - 2.31 - 0.25 = 94.24; `Pot Idx 1`: 113.60 - 2.69 = 110.91)
    let clubgg_multipot = "\
ROUND #9300002: PLO5 - 2026-05-01 01:34:16
01:34:16
PLO5, SB:0.50 BB:1.00 Ante:0.20
01:34:16
Table:TestPLO5, 6-max Seat #4 is the dealer.
01:34:16
Seat 5 SB CgP5 (109.96 in chips)
Seat 6 BB CgP6 (88.70 in chips)
Seat 1 UTG CgP1 (314.55 in chips)
Seat 2 MP CgP2 (279.47 in chips)
Seat 3 CO CgP3 (387.82 in chips)
Seat 4 BTN CgP4 (31.90 in chips)
posts ante (6 player 0.20)
Seat 5 posts small blind 0.50
Seat 6 posts big blind 1.00
*** HOLE CARDS ***
Dealt to Seat 5 [Tc 4h 3d 3h 2s]
Dealt to Seat 6 [Ah Ac Qs 6d 2h]
Dealt to Seat 1 [As Ad 8s 7d 3c]
Dealt to Seat 2 [Ks Qh 9d 6c 2d]
Dealt to Seat 3 [Kc 8h 5d 4s 2c]
Dealt to Seat 4 [Jc 9h 8d 5s 5c]
Seat 1 raise 4.70 (Button Click) Total Bet:4.70
Seat 2 fold (Button Click)
Seat 3 fold (Button Click)
Seat 4 call 4.70 (Button Click) Total Bet:4.70
Seat 5 fold (Button Click)
Seat 6 raise 19.50 (Button Click) Total Bet:20.50
Seat 1 raise 63.20 (Button Click) Total Bet:67.90
Seat 4 all-in 27.00 (Button Click) Total Bet:31.70
Seat 6 all-in 68.00 (Button Click) Total Bet:88.50
Seat 1 call 20.60 (Button Click) Total Bet:88.50
*** FLOP *** [KH 4C JD]
*** TURN *** [KH 4C JD] [5H]
*** RIVER *** [KH 4C JD 5H] [7S]
*** SHOW DOWN ***
*** SUMMARY ***
Total pot:210.40 Rake:5.00 Pot Count:2 Bad Beat Jackpot fee:0.25
Pot Idx 0 - Pot:96.80 Rake:2.31 Bad Beat Jackpot fee:0.25
Pot Idx 1 - Pot:113.60 Rake:2.69
Seat 1 Collects 56.80 from side pot - 1
Seat 6 Collects 56.80 from side pot - 1
Seat 4 Collects 96.80 from main pot
Board [Kh 4c Jd 5h 7s]";
    let ch_mp = assert_ok(clubgg_multipot, Room::ClubGG, "clubgg multi-pot Pot Idx net layers");
    assert_eq!(ch_mp.accounting.declared_net_layers, vec![942_400, 1_109_100]);
}

#[test]
fn p888_hidden_showdown_commas_and_coinpoker_short_ante_and_gg_straddle_dead_sb() {
    // 1) 888 hidden showdown `shows [ ,  ]`
    let h888 = "\
#Game No : 888123456
***** 888poker Hand History for Game 888123456 *****
$0.50/$1.00 Blinds No Limit Holdem - *** 01 05 2026 12:00:00
Table Test888 2 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Hero ( $100.00 )
Seat 2: Vil ( $100.00 )
Hero posts small blind [$0.50]
Vil posts big blind [$1.00]
** Dealing down cards **
Dealt to Hero [ As, Ah ]
Hero calls [$0.50]
Vil checks
** Dealing flop ** [ 2c, 7d, 9h ]
Vil checks
Hero checks
** Dealing turn ** [ Js ]
Vil checks
Hero checks
** Dealing river ** [ 4d ]
Vil checks
Hero checks
** Summary **
Hero shows [ As, Ah ]
Vil shows [ ,  ]
Hero collected [ $1.90 ]";
    assert_ok(h888, Room::Poker888, "888 hidden shows [ ,  ]");

    // 2) CoinPoker multi-ante short all-in builds Side pot 1 via has_capped_individual_short_ante
    assert!(has_capped_individual_short_ante(
        4,
        &[875, 875, 135, 875],
        &[3500, 0, 0, 0],
        &[0, 2],
    ));

    // 3) GGPoker Cash straddle $4 (total-to semantics) + second dead SB
    let gg_straddle = "\
PokerStars Hand #9400001: Hold'em No Limit ($1/$2) - 2026/05/01 22:43:52
Table 'TestGG1' 6-max Seat #4 is the button
Seat 1: GgP1 ($39.62 in chips)
Seat 4: GgP4 ($820.07 in chips)
Seat 5: GgP5 ($204 in chips)
Seat 6: GgP6 ($230.92 in chips)
GgP5: posts small blind $1
GgP6: posts big blind $2
GgP6: straddle $4
*** HOLE CARDS ***
GgP1: calls $4
GgP4: folds
GgP5: folds
GgP6: checks
*** FLOP *** [8d 6s 4c]
GgP6: checks
GgP1: checks
*** TURN *** [8d 6s 4c] [3d]
GgP6: bets $6.75
GgP1: calls $6.75
*** RIVER *** [8d 6s 4c 3d] [9d]
GgP6: bets $220.17 and is all-in
GgP1: folds
Uncalled bet ($220.17) returned to GgP6
*** SHOWDOWN ***
GgP6 collected $21.38 from pot
*** SUMMARY ***
Total pot $22.5 | Rake $1.12 | Jackpot $0 | Bingo $0
Board [8d 6s 4c 3d 9d]
Seat 1: GgP1 folded on the River
Seat 4: GgP4 (button) folded before Flop (didn't bet)
Seat 5: GgP5 (small blind) folded before Flop
Seat 6: GgP6 (big blind) collected ($21.38)";
    let ch_gg = assert_ok(gg_straddle, Room::GGPoker, "ggpoker straddle $4");
    let wt = ch_gg.players.iter().find(|p| p.player_name == "GgP6").unwrap();
    assert_eq!(wt.total_put_in, 2_309_200);
    assert_eq!(wt.total_returned, 2_201_700);
    assert_eq!(wt.total_put_in - wt.total_returned, 107_500);

    let gg_dead_sb = "\
PokerStars Hand #9400002: Hold'em No Limit ($1/$2) - 2026/05/01 22:00:00
Table 'TestGG1' 6-max Seat #1 is the button
Seat 1: Hero ($100 in chips)
Seat 2: FirstSB ($100 in chips)
Seat 3: DeadSB ($100 in chips)
Seat 4: BigBlind ($100 in chips)
FirstSB: posts small blind $1
DeadSB: posts small blind $1
BigBlind: posts big blind $2
*** HOLE CARDS ***
Hero: folds
DeadSB: calls $2
FirstSB: folds
BigBlind: checks
*** FLOP *** [2c 7d 9h]
BigBlind: bets $4
DeadSB: folds
Uncalled bet ($4) returned to BigBlind
*** SHOWDOWN ***
BigBlind collected $6 from pot
*** SUMMARY ***
Total pot $6 | Rake $0 | Jackpot $0";
    let ch_dead = assert_ok(gg_dead_sb, Room::GGPoker, "ggpoker dead second SB");
    let has_dead = ch_dead
        .events
        .iter()
        .any(|e| e.action == ActionKind::PostDead as u8);
    assert!(has_dead, "second seat posting small blind must canonicalize as PostDead");
}
