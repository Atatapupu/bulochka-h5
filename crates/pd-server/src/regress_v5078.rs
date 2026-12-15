use crate::dto::SubjectSpec;
use crate::handlers_bulochka::{
    get_hand_badges, get_hand_bulochka_state, raw_text_looks_like_cash, BadgesRequest,
    HandBulochkaQuery,
};
use crate::handlers_hands::build_export_hh;
use crate::handlers_players::{
    create_cohort, player_graph, CohortConditionDto, CohortRuleDto, CreateCohortRequest,
    PlayerGraphRequest,
};
use crate::handlers_stats::{inspect_stat, InspectStatRequest};
use crate::{AppState, ServerConfig};
use axum::extract::{Path as AxumPath, Query, State};
use axum::Json;
use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, Card, Currency, GameFormat, GameType, HoleCards,
    RawEvent, RawParsedHand, RawSeat, Room, Street,
};
use pd_parsers::parse_hand_auto;
use pd_storage::{BulochkaGlobalEvalRecord, Database};
use std::path::PathBuf;
use std::sync::Arc;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn new_state_with_db(tag: &str, db: Database, db_dir: &PathBuf) -> Arc<AppState> {
    drop(db);
    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, db_dir.with_file_name(format!("cfg_{tag}.sqlite"))).unwrap();
    state.set_active_db(db_dir).unwrap();
    state
}

fn mk_cash_hand(
    hid: &str,
    cur: Currency,
    hero_cards: &str,
    sb: i64,
    bb: i64,
    straddle: i64,
    hero_win: i64,
) -> pd_model::CanonicalHand {
    let mut events = vec![
        RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, sb),
        RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
    ];
    let tot;
    if straddle > 0 {
        events.push(RawEvent::simple(3, Street::Preflop, ActionKind::PostStraddle, straddle));
        tot = sb + bb + bb;
        events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0));
        events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0));
        events.push(RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, straddle - bb));
        events.push(RawEvent::simple(3, Street::Showdown, ActionKind::Collect, tot));
    } else {
        events.push(RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0));
        events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb - sb));
        events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0));
        tot = bb * 2;
        if hero_win >= 0 {
            events.push(RawEvent::simple(1, Street::Flop, ActionKind::Bet, bb));
            events.push(RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0));
            events.push(RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, bb));
            events.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, tot - 5_000));
        } else {
            events.push(RawEvent::simple(1, Street::Flop, ActionKind::Check, 0));
            events.push(RawEvent::simple(2, Street::Flop, ActionKind::Bet, bb));
            events.push(RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0));
            events.push(RawEvent::simple(2, Street::Flop, ActionKind::UncalledReturn, bb));
            events.push(RawEvent::simple(2, Street::Showdown, ActionKind::Collect, tot));
        }
    }
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: hid.into(),
        tournament_id: None,
        table_name: "T1".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: cur,
        table_max: 6,
        button_seat: 3,
        timestamp_utc: 1_700_000_000,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: straddle,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Chips,
        buyin_known: false,
        tournament_level: 0,
        rake_units: if straddle == 0 && hero_win >= 0 { 5_000 } else { 0 },
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(tot),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: "VillainKnown".into(),
                starting_stack: 100 * bb,
                bounty: 0,
                is_hero: false,
                is_sitting_out: false,
                hole_cards: HoleCards::parse_tokens("2c 7d"),
                showed_hand: true,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "HeroSeat".into(),
                starting_stack: 100 * bb,
                bounty: 0,
                is_hero: true,
                is_sitting_out: false,
                hole_cards: HoleCards::parse_tokens(hero_cards),
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 3,
                player_name: "Straddler".into(),
                starting_stack: 100 * bb,
                bounty: 0,
                is_hero: false,
                is_sitting_out: false,
                hole_cards: HoleCards::EMPTY,
                showed_hand: false,
                mucked_hand: false,
            },
        ],
        events,
        boards: if straddle > 0 {
            BoardSet::EMPTY
        } else {
            let mut b = BoardSet::EMPTY;
            b.set_board(0, &[Card::parse("Ah").unwrap(), Card::parse("Kd").unwrap(), Card::parse("9c").unwrap()]);
            b
        },
        raw_text: String::new(),
    };
    canonicalize_and_verify(raw, 1, 1).unwrap()
}

#[tokio::test]
async fn v5078_k24_every_decision_inspect_stat_uses_hand_count() {
    let dir = std::env::temp_dir().join(format!("pd_v5078_k24_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _g = Dir(dir.clone());
    let db_dir = dir.join("test.pddb");
    let mut db = Database::open_or_create(&db_dir).unwrap();

    // 1 hand where Hero faces 2 Turn decisions for "Call Turn" (call bet, then fold to raise on Turn -> 2 opps in 1 hand)
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "ed1".into(),
        tournament_id: None,
        table_name: "T".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 2,
        button_seat: 1,
        timestamp_utc: 1_700_000_000,
        sb_units: 5_000,
        bb_units: 10_000,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Chips,
        buyin_known: false,
        tournament_level: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(40_000),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: "HeroEd".into(),
                starting_stack: 1_000_000,
                bounty: 0,
                is_hero: true,
                is_sitting_out: false,
                hole_cards: HoleCards::parse_tokens("As Ks"),
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "VEd".into(),
                starting_stack: 1_000_000,
                bounty: 0,
                is_hero: false,
                is_sitting_out: false,
                hole_cards: HoleCards::EMPTY,
                showed_hand: false,
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
            RawEvent::simple(1, Street::Preflop, ActionKind::Call, 5_000),
            RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Turn, ActionKind::Bet, 10_000),
            RawEvent::simple(1, Street::Turn, ActionKind::Call, 10_000),
            // Wait: simulate check-raise -> call -> wait on Turn BB bet, SB raise, BB reraise? Let's make VEd bet 10k, HeroEd raise 30k, no: VEd bet -> HeroEd call doesn't allow second bet.
            // To give HeroEd 2 turn opps for Call Turn: HeroEd check, VEd bet 10k, HeroEd raise 30k, VEd 3bet 70k, HeroEd fold!
        ],
        boards: {
            let mut b = BoardSet::EMPTY;
            b.set_board(
                0,
                &[
                    Card::parse("2c").unwrap(),
                    Card::parse("5d").unwrap(),
                    Card::parse("9h").unwrap(),
                    Card::parse("Tc").unwrap(),
                ],
            );
            b
        },
        raw_text: String::new(),
    };
    let mut raw = raw;
    raw.events.truncate(8); // up to Flop Check/Check
    raw.events.push(RawEvent::simple(2, Street::Turn, ActionKind::Check, 0));
    raw.events.push(RawEvent::simple(1, Street::Turn, ActionKind::Bet, 10_000));
    raw.events.push(RawEvent { actor_seat: 2, street: Street::Turn, action: ActionKind::Raise, amount: 30_000, is_raise_to: true, is_allin_marked: false, board_idx: 0, time_ms: 0, synthesized: false });
    raw.events.push(RawEvent::simple(1, Street::Turn, ActionKind::Call, 20_000));
    // River check-check wait still 1 opp on Turn. To get 2 Call Turn opps: check -> bet -> raise -> 3bet -> call -> 4bet? Not needed if Turn has 2 calls? In Turn: if VEd bets (Hero raises -> Opp 3bets -> Hero calls or folds!): Wait on Bet+Raise by Opp -> Opp1: VEd Bet, HeroEd Raise, VEd 3bet, HeroEd Call? Hero acted ONCE facing VEd's 3bet. What gives HeroEd 2 Call Turn opps? Hero Check, VEd Bet (opp #1 for Hero -> Raise), VEd 3bet (opp #2 for Hero -> Call/Fold)! NO wait Hero only sees Opp's Bet once (first is Raise facing Bet, which IS facing bet/raise!). Let's do: VEd Bet 10k -> HeroEd Raise 30k? No facing Bet IS Call Turn opp #1! If VEd 3bets 70k, HeroEd folds -> that's 2 Call Turn opps (`opps = 2`) in ONE hand!
    let mut raw2 = raw.clone();
    raw2.events.truncate(6); // preflop+flop check/check
    raw2.events.push(RawEvent::simple(2, Street::Turn, ActionKind::Bet, 10_000));
    raw2.events.push(RawEvent { actor_seat: 1, street: Street::Turn, action: ActionKind::Raise, amount: 30_000, is_raise_to: true, is_allin_marked: false, board_idx: 0, time_ms: 0, synthesized: false });
    raw2.events.push(RawEvent { actor_seat: 2, street: Street::Turn, action: ActionKind::Raise, amount: 70_000, is_raise_to: true, is_allin_marked: false, board_idx: 0, time_ms: 0, synthesized: false });
    raw2.events.push(RawEvent::simple(1, Street::Turn, ActionKind::Fold, 0));
    raw2.events.push(RawEvent::simple(2, Street::Turn, ActionKind::UncalledReturn, 40_000));
    raw2.events.push(RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 80_000));
    raw2.total_pot_reported = Some(80_000);

    db.ingest_hands("ed.txt", vec![canonicalize_and_verify(raw2, 1, 1).unwrap()], vec![]).unwrap();
    let hero_pid = db.resolve_player_id(Room::PokerStars, "HeroEd").unwrap().unwrap();
    let state = new_state_with_db("k24", db, &db_dir);

    let Json(resp) = inspect_stat(
        State(state),
        Json(InspectStatRequest {
            popup_id: None,
            stat_id: "Call Turn".into(),
            subject: SubjectSpec::Player { player_id: hero_pid },
            filter: None,
            hand_set: Some("opp".into()),
            minus_stat_id: None,
            minus_hand_set: None,
            sizing_basis: None,
            bucket_index: None,
            bucket_indices: None,
            combo_169: None,
            combo_label: None,
            combo_169s: None,
            combo_labels: None,
            postflop_category: None,
            hand_class_slot: None,
            hand_class_slots: None,
            limit: Some(50),
            offset: Some(0),
            only_with_hole_cards: false,
            is_facing_bet: None,
            hands_only: false,
        }),
    )
    .await
    .unwrap();

    assert_eq!(resp.stat.opps, 2, "stat opps counts both turn decisions");
    assert_eq!(resp.hands.items.len(), 1);
    assert_eq!(resp.hands.total_count, 1, "K24: opportunity hand list total_count must equal 1 hand, not 2 decisions");
}

#[tokio::test]
async fn v5078_k25_and_k25b_cohort_op_guard_and_legacy_tourney_chips() {
    let dir = std::env::temp_dir().join(format!("pd_v5078_k25_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _g = Dir(dir.clone());
    let db_dir = dir.join("test.pddb");
    let mut db = Database::open_or_create(&db_dir).unwrap();

    // Cash hand (+$100 = +1_000_000 units = +100.0 cash) + legacy tournament hand with NO tournament_id (hash=0, format=Mtt, +1_500 chips -> +0.15 units/scale? 100k = $10 / 10 units)
    let cash_h = mk_cash_hand("cash1", Currency::Usd, "As Qh", 5_000, 10_000, 0, 1);
    let legacy_tourn = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "lt1".into(),
        tournament_id: None, // hash == 0 (legacy segment)
        table_name: "T".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Mtt,
        currency: Currency::Chips,
        table_max: 2,
        button_seat: 1,
        timestamp_utc: 1_700_000_100,
        sb_units: 50_000,
        bb_units: 100_000,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 1000,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: true,
        tournament_level: 1,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(150_000),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat { seat_no: 1, player_name: "HeroSeat".into(), starting_stack: 1_000_000, bounty: 0, is_hero: true, is_sitting_out: false, hole_cards: HoleCards::EMPTY, showed_hand: false, mucked_hand: false },
            RawSeat { seat_no: 2, player_name: "VillainKnown".into(), starting_stack: 1_000_000, bounty: 0, is_hero: false, is_sitting_out: false, hole_cards: HoleCards::EMPTY, showed_hand: false, mucked_hand: false },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 50_000),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 100_000),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 50_000),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 100_000),
        ],
        boards: BoardSet::EMPTY,
        raw_text: String::new(),
    };
    let lt = canonicalize_and_verify(legacy_tourn, 1, 1).unwrap();

    db.ingest_hands("mix.txt", vec![cash_h, lt], vec![]).unwrap();
    let hero_pid = db.resolve_player_id(Room::PokerStars, "HeroSeat").unwrap().unwrap();
    let state = new_state_with_db("k25", db, &db_dir);

    // K25: unknown cohort op returns BadRequest instead of saving empty cohort
    let bad = create_cohort(
        State(state.clone()),
        Json(CreateCohortRequest {
            name: "BadOpCohort".into(),
            mode: "dynamic".into(),
            player_ids: vec![],
            rule: Some(CohortRuleDto {
                min_hands: 0,
                conditions: vec![CohortConditionDto {
                    stat_id: "VPIP".into(),
                    op: "~~".into(),
                    value: 10.0,
                }],
                filter: None,
            }),
            folder: None,
        }),
    )
    .await;
    assert!(bad.is_err());

    // K25b hardened: single-player AND AllPlayers graph keep cash out of chips even when tourney has hash=0
    let Json(g_player) = player_graph(
        State(state.clone()),
        Json(PlayerGraphRequest {
            subject: SubjectSpec::Player { player_id: hero_pid },
            filter: None,
            max_points: Some(200),
        }),
    )
    .await
    .unwrap();
    let Json(g_all) = player_graph(
        State(state),
        Json(PlayerGraphRequest {
            subject: SubjectSpec::All,
            filter: None,
            max_points: Some(200),
        }),
    )
    .await
    .unwrap();
    assert!((g_player.net_chips - (-5.0)).abs() < 1e-6, "player chips={}", g_player.net_chips);
    assert!((g_all.net_cash - (-0.5)).abs() < 1e-6, "all cash={}", g_all.net_cash);
    assert!((g_all.net_chips - 0.0).abs() < 1e-6, "all net_chips={}", g_all.net_chips);
}

#[test]
fn v5078_k26_k26b_and_k32_export_roundtrips_and_vychitka_cash_guard() {
    let dir = std::env::temp_dir().join(format!("pd_v5078_k26_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _g = Dir(dir.clone());
    let db_dir = dir.join("test.pddb");
    let mut db = Database::open_or_create(&db_dir).unwrap();

    // K26: Play-money (Currency::Chips) cash hand + Hero seat preference + Straddle (K26b) + PKO $0.50 buyin (K26b)
    let chips_straddle = mk_cash_hand("c_chips", Currency::Chips, "Ah Ad", 5_000, 10_000, 20_000, 1);
    let pko_raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "t_pko".into(),
        tournament_id: Some("888001".into()),
        table_name: "T".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Pko,
        currency: Currency::Chips,
        table_max: 2,
        button_seat: 1,
        timestamp_utc: 1_700_000_200,
        sb_units: 50_000,
        bb_units: 100_000,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 50,
        bounty_pool_cents: 22,
        buyin_currency: Currency::Usd,
        buyin_known: true,
        tournament_level: 1,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(150_000),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat { seat_no: 1, player_name: "Villain".into(), starting_stack: 1_000_000, bounty: 0, is_hero: false, is_sitting_out: false, hole_cards: HoleCards::parse_tokens("Kc Qd"), showed_hand: true, mucked_hand: false },
            RawSeat { seat_no: 2, player_name: "HeroPko".into(), starting_stack: 1_000_000, bounty: 0, is_hero: true, is_sitting_out: false, hole_cards: HoleCards::parse_tokens("As Ac"), showed_hand: false, mucked_hand: false },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 50_000),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 100_000),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 50_000),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 100_000),
        ],
        boards: BoardSet::EMPTY,
        raw_text: String::new(),
    };
    let pko_h = canonicalize_and_verify(pko_raw, 1, 1).unwrap();
    db.ingest_hands("exp.txt", vec![chips_straddle, pko_h], vec![]).unwrap();

    let s1 = db.get_hand_by_uid(1).unwrap().unwrap();
    let exported_cash = build_export_hh(&db, &s1, None);
    assert!(!exported_cash.contains("USD"), "play-money cash export must not carry USD: {exported_cash}");
    assert!(exported_cash.contains("Dealt to HeroSeat [Ah Ad]"), "must pick Hero over VillainKnown: {exported_cash}");
    assert!(exported_cash.contains("posts straddle"), "must export straddle explicitly: {exported_cash}");
    let reparsed_cash = parse_hand_auto(&exported_cash).expect("re-parse exported cash");
    assert_eq!(reparsed_cash.currency, Currency::Chips);
    assert!(reparsed_cash.events.iter().any(|e| e.action == ActionKind::PostStraddle));

    let s2 = db.get_hand_by_uid(2).unwrap().unwrap();
    let exported_pko = build_export_hh(&db, &s2, None);
    let reparsed_pko = parse_hand_auto(&exported_pko).expect("re-parse exported PKO");
    assert_eq!(reparsed_pko.buyin_cents, 50, "0.50 PKO export must roundtrip to exactly 50 cents: {exported_pko}");

    // K32 zero-I/O root fix: tournament title containing "Cash Game" must NOT trigger raw_text_looks_like_cash
    assert!(
        !raw_text_looks_like_cash("PokerStars Hand #910001: Tournament #910001, $20 Cash Game Qualifier Hold'em No Limit (50/100) - 2026/05/01 12:00:00 UTC"),
        "tournament with Cash Game in title must remain eligible for BOTH preview and export"
    );
    assert!(raw_text_looks_like_cash("Winamax Poker - CashGame - HandId: #1 - Holdem no limit (0.50€/1€)"));
    assert!(raw_text_looks_like_cash("PokerStars Hand #2: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 UTC"));
}

#[tokio::test]
async fn v5078_k36_hand_state_and_badges_share_exact_ranking_and_nick_guard() {
    let dir = std::env::temp_dir().join(format!("pd_v5078_k36_s_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _g = Dir(dir.clone());
    let db_dir = dir.join("test.pddb");
    let mut db = Database::open_or_create(&db_dir).unwrap();
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "dk1".into(),
        tournament_id: Some("7001".into()),
        table_name: "T".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Mtt,
        currency: Currency::Chips,
        table_max: 2,
        button_seat: 1,
        timestamp_utc: 1_700_000_000,
        sb_units: 50_000,
        bb_units: 100_000,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 1000,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: true,
        tournament_level: 1,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(150_000),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat { seat_no: 1, player_name: "VillainA".into(), starting_stack: 1_000_000, bounty: 0, is_hero: false, is_sitting_out: false, hole_cards: HoleCards::EMPTY, showed_hand: false, mucked_hand: false },
            RawSeat { seat_no: 2, player_name: "ExactHero".into(), starting_stack: 1_000_000, bounty: 0, is_hero: true, is_sitting_out: false, hole_cards: HoleCards::parse_tokens("As Ah"), showed_hand: false, mucked_hand: false },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 50_000),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 100_000),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 50_000),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 100_000),
        ],
        boards: BoardSet::EMPTY,
        raw_text: String::new(),
    };
    let ch = canonicalize_and_verify(raw, 1, 1).unwrap();
    let dk = ch.hand_rec.dedup_key;
    db.ingest_hands("b.txt", vec![ch], vec![]).unwrap();
    let hero_pid = db.resolve_player_id(Room::PokerStars, "ExactHero").unwrap().unwrap();
    let vill_pid = db.resolve_player_id(Room::PokerStars, "VillainA").unwrap().unwrap();
    let state = new_state_with_db("k36", db, &db_dir);

    {
        let store = state.bulochka_cabinet.lock().unwrap();
        // Put newer vychitka row, older evaluate row, and empty-nick evaluate row
        let base_rec = |key: &str, nick: &str, src: &str, zone: &str, ts: i64| BulochkaGlobalEvalRecord {
            eval_key: key.into(),
            dedup_key: dk,
            room_hand_id: "dk1".into(),
            room: "pokerstars".into(),
            hero_nick: nick.into(),
            position: "BB".into(),
            hole_cards: "AsAh".into(),
            board_cards: String::new(),
            timestamp_utc: 1_700_000_000,
            net_bb: 0.5,
            source: src.into(),
            worst_zone: zone.into(),
            primary_topic: "BB Defense".into(),
            primary_street: "Preflop".into(),
            hero_dec_index: 0,
            min_hero_prob: 0.05,
            reviewed: false,
            starred: false,
            payload_json: "{}".into(),
            raw_text: String::new(),
            source_db_path: String::new(),
            source_hand_uid: 1,
            source_hero_pid: hero_pid,
            updated_at: ts,
        };
        store.upsert_global_hand_eval(&base_rec("v1", "ExactHero", "vychitka", "10-20%", 500)).unwrap();
        store.upsert_global_hand_eval(&base_rec("e_empty", "", "evaluate", "<10%", 400)).unwrap();
        store.upsert_global_hand_eval(&base_rec("e_hero", "ExactHero", "evaluate", "<10%", 300)).unwrap();
    }

    let Json(hero_state) = get_hand_bulochka_state(
        State(state.clone()),
        AxumPath(1),
        Query(HandBulochkaQuery { target_player_id: Some(hero_pid), alias_id: None, expected_db_uuid: None }),
    )
    .await
    .unwrap();
    let Json(hero_badges) = get_hand_badges(
        State(state.clone()),
        Json(BadgesRequest { hand_uids: vec![1], hero_player_id: Some(hero_pid), alias_id: None }),
    )
    .await
    .unwrap();
    assert_eq!(hero_state.eval_meta.as_ref().map(|m| m.worst_zone.as_str()), Some("<10%"));
    assert_eq!(hero_badges.badges.get(&1).map(|b| b.worst_zone.as_str()), Some("<10%"));

    // Villain must get NEITHER state nor badge from Hero or empty-nick global eval
    let Json(vill_state) = get_hand_bulochka_state(
        State(state.clone()),
        AxumPath(1),
        Query(HandBulochkaQuery { target_player_id: Some(vill_pid), alias_id: None, expected_db_uuid: None }),
    )
    .await
    .unwrap();
    let Json(vill_badges) = get_hand_badges(
        State(state),
        Json(BadgesRequest { hand_uids: vec![1], hero_player_id: Some(vill_pid), alias_id: None }),
    )
    .await
    .unwrap();
    assert!(vill_state.eval_meta.is_none());
    assert!(vill_badges.badges.is_empty());
}
