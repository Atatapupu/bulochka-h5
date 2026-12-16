use pd_model::{canonicalize_and_verify, pf_flags, GameFormat, GameType, QuarantineReason, Room, UNIT_SCALE};
use pd_parsers::parse_hand_auto;

#[test]
fn fix1_coinpoker_native_mtt_nlh_and_plo4() {
    let nlh = "\
Hand #3937070001: NLH (700/1,400/238) 2026/05/03 19:04:38 EEST
Tournament 'WPM-L ₮44 Sunday Warm-Up' '52001' 6-max Seat #1 is the button
Seat 1: b7a6bca0 (75,000 in chips)
Seat 2: Hero (75,000 in chips)
Seat 3: 4c0987f2 (75,000 in chips)
b7a6bca0: posts ante 238
Hero: posts ante 238
4c0987f2: posts ante 238
Hero: posts small blind 700
4c0987f2: posts big blind 1,400
*** HOLE CARDS ***
Dealt to b7a6bca0
Dealt to Hero [As Kc]
Dealt to 4c0987f2
b7a6bca0: folds
Hero: raises 3,500 to 4,900
4c0987f2: calls 3,500
*** FLOP *** [9s 4s Tc]
Hero: bets 3,469.62
4c0987f2: calls 3,469.62
*** TURN *** [9s 4s Tc] [5s]
Hero: checks
4c0987f2: bets 16,520
Hero: calls 16,520
*** RIVER *** [9s 4s Tc 5s] [4c]
Hero: checks
4c0987f2: ALLIN 49,872.38
Hero: folds
4c0987f2: RETURN 49,872.38
*** SHOWDOWN ***
4c0987f2 collected 50,493.24 from pot
*** SUMMARY ***
Total pot 50,493.24
Board [ 9s 4s Tc 5s 4c ]
Game ended: 2026/05/03 19:06:43 EEST
Seat 1: b7a6bca0 folded before Flop (didn't bet)
Seat 2: Hero folded on the River
Seat 3: 4c0987f2 won (50,493.24)
";
    let raw = parse_hand_auto(nlh).expect("parse native CoinPoker NLH MTT");
    assert_eq!(raw.room, Room::CoinPoker);
    assert_eq!(raw.game_type, GameType::Nlh);
    assert_eq!(raw.format, GameFormat::Mtt);
    assert_eq!(raw.tournament_id.as_deref(), Some("52001"));
    let ch = canonicalize_and_verify(raw, 1, 1).expect("canonicalize native CoinPoker NLH MTT");
    assert_eq!(ch.accounting.imbalance_units, 0);

    let plo = "\
Hand #3999300032: PLO 4 (300/600/90) 2026/05/03 21:38:26 EDT
Tournament '₮2.20 PLO' '53309' 7-max Seat #1 is the button
Seat 1: 3198e993 (10,000 in chips)
Seat 2: 0c10fa40 (27,334 in chips)
Seat 3: 65dc9aae (69,091.61 in chips)
Seat 4: 777eba4c (19,875.04 in chips)
Seat 5: Hero (10,000 in chips)
Seat 7: 24f989e6 (45,904.40 in chips)
3198e993: posts ante 90
0c10fa40: posts ante 90
65dc9aae: posts ante 90
777eba4c: posts ante 90
Hero: posts ante 90
24f989e6: posts ante 90
0c10fa40: posts small blind 300
65dc9aae: posts big blind 600
*** HOLE CARDS ***
Dealt to Hero [Ad Qd 6d 7h]
777eba4c: folds
Hero: raises 1,500 to 2,100
24f989e6: calls 2,100
3198e993: folds
0c10fa40: folds
65dc9aae: folds
*** FLOP *** [8h 5d Kc]
Hero: bets 5,640
24f989e6: raises 6,240 to 11,880
Hero: ALLIN 2,170
24f989e6: RETURN 4,070
*** TURN *** [8h 5d Kc] [9d]
*** RIVER *** [8h 5d Kc 9d] [7d]
*** SHOWDOWN ***
Hero: shows [Ad Qd 6d 7h] (Flush)
Hero collected 21,260 from pot
24f989e6: shows [9s 7s 8c 4h] (Two Pair)
*** SUMMARY ***
Total pot 21,260
Board [ 8h 5d Kc 9d 7d ]
Game ended: 2026/05/03 21:39:05 EDT
";
    let raw_p = parse_hand_auto(plo).expect("parse native CoinPoker PLO4 MTT");
    assert_eq!(raw_p.room, Room::CoinPoker);
    assert_eq!(raw_p.game_type, GameType::Plo4);
    let ch_p = canonicalize_and_verify(raw_p, 1, 2).expect("canonicalize native CoinPoker PLO4 MTT");
    assert_eq!(ch_p.accounting.imbalance_units, 0);
}

#[test]
fn fix2_winamax_escape_to_pot() {
    let wmx = "\
Winamax Poker - ESCAPE \"Nevada\" - HandId: #22845965-20238-1787855184 - Holdem no limit (0.25€/0.50€) - 2026/08/27 18:26:24 UTC
Table: 'Nevada' 6-max (real money) Seat #6 is the button
Seat 1: EL SETA (14.50€)
Seat 2: XpezZiaL (50€)
Seat 3: Nodonk (46.10€)
Seat 4: SayonaraPO (61.75€)
Seat 5: 1259871126 (64.41€)
Seat 6: alvaro0309 (24.68€)
Escape to Pot: total 2.50€
*** ANTE/BLINDS ***
EL SETA posts small blind 0.25€
XpezZiaL posts big blind 0.50€
Dealt to SayonaraPO [5c Ts]
*** PRE-FLOP ***
Nodonk folds
SayonaraPO folds
1259871126 raises 3.75€ to 4.25€
alvaro0309 folds
EL SETA folds
XpezZiaL folds
1259871126 collected 7.50€ from pot
*** SUMMARY ***
Total pot 7.50€ | No rake
Seat 5: 1259871126 won 7.50€
";
    let raw = parse_hand_auto(wmx).expect("parse Winamax Escape");
    assert_eq!(raw.room, Room::Winamax);
    assert_eq!(raw.format, GameFormat::SnapZoom);
    assert_eq!(raw.splash_dropped_units, 25_000);
    let ch = canonicalize_and_verify(raw, 1, 1).expect("canonicalize Winamax Escape");
    assert_eq!(ch.accounting.imbalance_units, 0);
}

#[test]
fn fix3_coinpoker_summary_fallback_and_negative_split_doubling_quarantines() {
    let col0_hand = "\
PokerStars Hand #1948030188: Tournament #43889, 15 Seats to $109 CoinMasters Hold'em No Limit - Level - Level II (800/1600 - Ante 200) - 2026/04/03 15:05:45 UTC
Table 'CPR_43889 194803' 7-max Seat #1 is the button
Seat 1: Foke24 (52091.34 in chips)
Seat 2: xHussyD (46677.15 in chips)
Seat 3: Rowan1 (130770.47 in chips)
Seat 4: Guinnes (56593.28 in chips)
Seat 5: Kreditas (71492.92 in chips)
Seat 6: Ludo (43051.55 in chips)
Seat 7: Outcast444 (116659.91 in chips)
Foke24: posts the ante 200
xHussyD: posts the ante 200
Rowan1: posts the ante 200
Guinnes: posts the ante 200
Kreditas: posts the ante 200
Ludo: posts the ante 200
Outcast444: posts the ante 200
xHussyD: posts small blind 800
Rowan1: posts big blind 1600
*** HOLE CARDS ***
Guinnes: folds
Kreditas: folds
Ludo: folds
Outcast444: folds
Foke24: folds
xHussyD: folds
Uncalled bet (800) returned to Rowan1
Rowan1: mucks hand
Rowan1 collected 0
*** SUMMARY ***
Total pot 3000 | Rake 0
Seat 1: Foke24 folded before the flop
Seat 2: xHussyD (small blind) folded before the flop
Seat 3: Rowan1 (small blind) collected (3000)
Seat 4: Guinnes folded before the flop
Seat 5: Kreditas folded before the flop
Seat 6: Ludo folded before the flop
Seat 7: Outcast444 folded before the flop
";
    let raw = parse_hand_auto(col0_hand).expect("parse CoinPoker col0 + summary");
    let ch = canonicalize_and_verify(raw, 1, 1).expect("canonicalize CoinPoker col0 + summary");
    assert_eq!(ch.accounting.imbalance_units, 0);
    assert_eq!(ch.accounting.total_collected, 3000 * UNIT_SCALE);

    // Negative test: doubled split pot MUST remain quarantined!
    let doubled_split = "\
CoinPoker Hand #1954900132: Tournament #43889, 15 Seats to ₮109 CoinMasters Hold'em No Limit - Level I (400/800 - Ante 100) - 2026/04/03 16:34:50 GMT
Table '195490' 7-max Seat #2 is the button
Seat 1: UpToY0u (10993.75 in chips)
Seat 2: akarosa (38244.62 in chips)
Seat 3: Elephas (17490.95 in chips)
Seat 4: Steviem2025 (103442.10 in chips)
UpToY0u: posts the ante 100
akarosa: posts the ante 100
Elephas: posts the ante 100
Steviem2025: posts the ante 100
Elephas: posts small blind 400
Steviem2025: posts big blind 800
*** HOLE CARDS ***
UpToY0u: folds
akarosa: folds
Elephas: calls 400
Steviem2025: checks
*** FLOP *** [3c 9c As]
Elephas: checks
Steviem2025: checks
*** TURN *** [3c 9c As] [9h]
Elephas: checks
Steviem2025: checks
*** RIVER *** [3c 9c As 9h] [3d]
Elephas: checks
Steviem2025: checks
Elephas collected 2000
Steviem2025 collected 2000
*** SUMMARY ***
Total pot 2000 | CC 0
Board [ 3c 9c As 9h 3d ]
Seat 3: Elephas (small blind) collected (2000)
Seat 4: Steviem2025 (big blind) collected (2000)
";
    let err = match parse_hand_auto(doubled_split) {
        Err(e) => e,
        Ok(raw_bad) => canonicalize_and_verify(raw_bad, 1, 2).unwrap_err(),
    };
    assert!(
        matches!(err, QuarantineReason::ChipImbalance { .. }),
        "doubled split must still quarantine, got: {err:?}"
    );
}

#[test]
fn fix4_coinpoker_sitout_ante_no_unacted_and_no_false_saw_flop() {
    let sitout_ante = "\
PokerStars Hand #2042660132: Tournament #44222, $109 Americas Special Deepstack Hold'em No Limit - Level - Level III (3500/7000 - Ante 875) - 2026/04/05 01:18:47 UTC
Table 'CPR_44222 204266' 7-max Seat #5 is the button
Seat 1: TimThompson (530796.32 in chips)
Seat 2: Trapt (231462.90 in chips) is sitting out
Seat 3: SMHThisGuy (76156 in chips)
Seat 4: Novelle (77221 in chips)
Seat 5: Muggy (57215.46 in chips)
Seat 7: churlz (407145.26 in chips)
TimThompson: posts the ante 875
Trapt: posts the ante 875
SMHThisGuy: posts the ante 875
Novelle: posts the ante 875
Muggy: posts the ante 875
churlz: posts the ante 875
churlz: posts small blind 3500
TimThompson: posts big blind 7000
*** HOLE CARDS ***
SMHThisGuy: folds
Novelle: folds
Muggy: raises 49340.46 to 56340.46 and is all-in
churlz: calls 52840.46
TimThompson: folds
*** FLOP *** [9c 6d 9d]
*** TURN *** [9c 6d 9d] [2h]
*** RIVER *** [9c 6d 9d 2h] [9s]
churlz: shows [Kh Qc] (Three of a kind: Triplet of 9)
Muggy: shows [Qh Jh] ()
churlz collected 124930.92
*** SUMMARY ***
Total pot 124930.92 | Rake 0
Board [9c 6d 9d 2h 9s]
Seat 1: TimThompson (small blind) folded before the flop
Seat 2: Trapt mucked
Seat 3: SMHThisGuy folded before the flop
Seat 4: Novelle folded before the flop
Seat 5: Muggy showed [ Qh Jh ] and lost with 
Seat 7: churlz (small blind) showed [ Kh Qc ] and won (124930.92) with Three of a kind: Triplet of 9
";
    let raw = parse_hand_auto(sitout_ante).expect("parse CoinPoker sitout ante");
    let trapt_seat = raw.seats.iter().find(|s| s.player_name == "Trapt").unwrap();
    assert!(trapt_seat.is_sitting_out);
    let ch = canonicalize_and_verify(raw, 1, 1).expect("canonicalize CoinPoker sitout ante");
    assert_eq!(ch.accounting.imbalance_units, 0);

    let trapt = ch.players.iter().find(|p| p.player_name == "Trapt").unwrap();
    assert_eq!(trapt.rec.preflop_flags & pf_flags::SAW_FLOP, 0, "sitout must NOT get SAW_FLOP");
    assert_eq!(trapt.rec.net_units, -875 * UNIT_SCALE);

    // Every preflop decision event must exclude sitting-out Trapt from `players_in_pot`
    let trapt_seat_idx = trapt.rec.seat_idx;
    let first_decision = ch.events.iter().find(|e| e.actor_seat != trapt_seat_idx && e.street == 0 && e.action >= 1 && e.action <= 5).unwrap();
    // 6 posted ante -> 1 sitting out -> max 5 active non-folded players in pot
    assert!(first_decision.players_in_pot <= 5, "players_in_pot must exclude sitout Trapt");
}

#[test]
fn fix5_p888_hu_mtt_ante_allin_returns_uncalled_ante() {
    let hu_ante = "\
#Game No : 830804335
***** 888poker Hand History for Game 830804335 *****
300/600 Blinds No Limit Holdem - *** 10 04 2026 01:15:35
Tournament #289187189 $55 + $5 - Table #2 6 Max (Real Money)
Seat 6 is the button
Total number of players : 2
Seat 2: bowladay ( 21 )
Seat 6: Helicobacter ( 74979 )
Helicobacter posts ante [70]
bowladay posts ante [21]
** Dealing down cards **
** Dealing flop ** [ 6d, 8c, 3d ]
** Dealing turn ** [ 2h ]
** Dealing river ** [ 4h ]
** Summary **
bowladay shows [ Qd, 9c ]
Helicobacter shows [ Jc, 7h ]
bowladay collected [ 42 ]
";
    let raw = parse_hand_auto(hu_ante).expect("parse 888 HU ante all-in");
    let ch = canonicalize_and_verify(raw, 1, 1).expect("canonicalize 888 HU ante all-in");
    assert_eq!(ch.accounting.imbalance_units, 0);
    assert_eq!(ch.accounting.total_returned, 49 * UNIT_SCALE);
    assert_eq!(ch.accounting.total_collected, 42 * UNIT_SCALE);
    let b = ch.players.iter().find(|p| p.player_name == "bowladay").unwrap();
    assert_eq!(b.rec.net_units, 21 * UNIT_SCALE);
    let h = ch.players.iter().find(|p| p.player_name == "Helicobacter").unwrap();
    assert_eq!(h.rec.net_units, -21 * UNIT_SCALE);
}
