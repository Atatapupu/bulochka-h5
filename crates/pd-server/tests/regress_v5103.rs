#![cfg(feature = "cloud")]
//! Wave v5.0.103 server regression tests (`A4`, `S01`, `S02`, `S04`, `D-01`, `S08`, `S11`, `S12`, `S14`, `S15`, `S16`, `S17`, `S19`).

use axum::routing::{get, post};
use axum::{Json, Router};
use pd_equity::classify::enrich_hand;
use pd_model::{canonicalize_and_verify, Room};
use pd_parsers::parse_hand_auto;
use pd_server::build_router;
use pd_server::handlers_auto_import::run_auto_import_cycle;
use pd_server::state::{AppState, ServerConfig};
use pd_storage::{
    IngestOptions, MetaStore, SETTING_AUTO_IMPORT_CONFIG, SETTING_BULOCHKA_API_KEY,
    SETTING_BULOCHKA_BASE_URL,
};
use reqwest::Client;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::net::TcpListener;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn new_state(tag: &str, token: &str) -> (Arc<AppState>, PathBuf, TempDir) {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "pd_srv_v5103_{tag}_{}_{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    state.set_api_token(Some(token.to_string()));
    (state, dir.clone(), TempDir(dir))
}

async fn spawn_server(state: Arc<AppState>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn sample_ps_cash(hand_id: u64, table: &str, hero: &str, villain: &str, bet_to: &str) -> String {
    format!(
        "PokerStars Hand #{hand_id}: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:{:02} UTC\n\
         Table '{table}' 6-max Seat #1 is the button\n\
         Seat 1: {hero} ($100.00 in chips)\n\
         Seat 2: {villain} ($100.00 in chips)\n\
         {hero}: posts small blind $0.50\n\
         {villain}: posts big blind $1.00\n\
         *** HOLE CARDS ***\n\
         Dealt to {hero} [As Ks]\n\
         {hero}: raises ${} to ${bet_to}\n\
         {villain}: folds\n\
         Uncalled bet (${}) returned to {hero}\n\
         {hero} collected $2.00 from pot\n\
         *** SUMMARY ***\n\
         Total pot $2.00 | Rake $0\n",
        (hand_id % 50) + 1,
        "2.00",
        "1.50"
    )
}

fn ingest_raws(db_path: &Path, state: &Arc<AppState>, tag: &str, raws: &[&str]) {
    let (_p, db_arc) = state.open_or_create_db(db_path, true, true).unwrap();
    let hands: Vec<_> = raws
        .iter()
        .enumerate()
        .map(|(i, raw)| {
            let mut ch = canonicalize_and_verify(parse_hand_auto(raw).unwrap(), (i + 1) as u64, 1).unwrap();
            enrich_hand(&mut ch);
            ch
        })
        .collect();
    let mut db = db_arc.write().unwrap();
    let _ = db.ingest_hands(tag, hands, vec![]).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r9_domain3_server_regressions() {
    use pd_model::{
        hand_flags, ActionKind, BoardSet, Card, Currency, GameFormat, GameType, HoleCards,
        RawEvent, RawParsedHand, RawSeat, Street, UNIT_SCALE,
    };

    let tok = "tok_r9_d3";
    let (state, dir, _guard) = new_state("r9_d3", tok);
    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // 1. R9-P1-13: dirty /api/stats/by-player enforces min_hands across every branch.
    {
        let p13 = dir.join("r9_p1_13.pddb");
        let h1 = sample_ps_cash(940_001, "MinH1", "Hero13", "Villain13", "2.50");
        let h2 = sample_ps_cash(940_002, "MinH2", "Hero13", "Villain13", "2.50");
        ingest_raws(&p13, &state, "p13.txt", &[&h1, &h2]);
        {
            let (_p, db_arc) = state.active_db().unwrap();
            let mut db = db_arc.write().unwrap();
            let hero_pid = db
                .resolve_player_id(Room::PokerStars, "Hero13")
                .unwrap()
                .unwrap();
            db.debug_force_summary_dirty_delta(hero_pid, 10).unwrap();
        }
        let filtered_out: Value = client
            .post(format!("{base}/api/stats/by-player"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "stat_ids": ["HANDS", "BB_PER_100"], "min_hands": 3 }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(filtered_out["total_players"].as_u64(), Some(0));
        assert_eq!(filtered_out["players"].as_array().map(|a| a.len()), Some(0));

        let included: Value = client
            .post(format!("{base}/api/stats/by-player"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "stat_ids": ["HANDS", "BB_PER_100"], "min_hands": 2 }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(included["total_players"].as_u64(), Some(2));
        let rows = included["players"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row["hands"].as_u64(), Some(2));
        }
    }

    // 2. R9-P2-01: /api/hands/{uid} exposes allin_ev_unavailable_reason for conflicting_main_pot & too_many_players.
    {
        let p201 = dir.join("r9_p2_01.pddb");
        let (_p, db_arc) = state.open_or_create_db(&p201, true, true).unwrap();
        let mut h_norm = canonicalize_and_verify(
            parse_hand_auto(&sample_ps_cash(940_101, "NormT", "EvNormH", "EvNormV", "2.50"))
                .unwrap(),
            1,
            1,
        )
        .unwrap();
        enrich_hand(&mut h_norm);

        let u = UNIT_SCALE;
        let mut bs_conf = BoardSet::EMPTY;
        bs_conf.set_board(
            0,
            &["Ad", "2s", "2h", "7s", "9c"]
                .iter()
                .map(|c| Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let mut h_conf = canonicalize_and_verify(
            RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: "940102".into(),
                tournament_id: None,
                table_name: "ConfT".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 3,
                button_seat: 3,
                timestamp_utc: 1_797_200_100,
                sb_units: u,
                bb_units: 2 * u,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 0,
                bounty_pool_cents: 0,
                buyin_currency: Currency::Usd,
                buyin_known: false,
                tournament_level: 0,
                rake_units: 0,
                splash_fee_units: 0,
                splash_dropped_units: 0,
                jackpot_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: Some(120 * u),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Conf1".into(),
                        starting_stack: 20 * u,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ah Kh"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Conf2".into(),
                        starting_stack: 200 * u,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Qs Qd"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 3,
                        player_name: "Conf3".into(),
                        starting_stack: 50 * u,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Jh Jc"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, u),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 2 * u),
                    RawEvent {
                        actor_seat: 3,
                        street: Street::Preflop,
                        action: ActionKind::AllIn,
                        amount: 50 * u,
                        is_raise_to: true,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::AllIn,
                        amount: 19 * u,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 48 * u),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 60 * u),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 60 * u),
                ],
                boards: bs_conf,
                raw_text: String::new(),
            },
            940_102,
            1,
        )
        .unwrap();
        h_conf.raw_text = "*** SUMMARY ***\nTotal pot $120.00 | Main pot $60.00 | Side pot 1 $30.00 Side pot 2 $30.00\n".into();
        let _ = pd_equity::compute_allin_ev_in_place(&mut h_conf);
        assert_ne!(h_conf.hand_rec.flags & hand_flags::ALLIN_EV_CONFLICTING_POT, 0);

        let hole_strs = [
            "Ah Ad", "Kh Kd", "Qh Qd", "Jh Jd", "Th Td", "9h 9d", "7h 7d", "6h 6d", "5h 5d",
            "8c 8s", "As Ac",
        ];
        let mut bs_11 = BoardSet::EMPTY;
        bs_11.set_board(
            0,
            &["2c", "3c", "4c", "Kc", "Qc"]
                .iter()
                .map(|c| Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let mut seats11 = Vec::with_capacity(11);
        let mut events11 = Vec::new();
        for (i, hc) in hole_strs.iter().enumerate() {
            let s = (i + 1) as u8;
            let st_stack = if i == 10 { 5 * u } else { 100 * u };
            seats11.push(RawSeat {
                seat_no: s,
                player_name: format!("ManyP{s}"),
                starting_stack: st_stack,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(hc),
                is_hero: i == 0,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            });
        }
        events11.push(RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5 * u));
        events11.push(RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10 * u));
        for i in 2..11 {
            let s = (i + 1) as u8;
            if i == 10 {
                events11.push(RawEvent {
                    actor_seat: s,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: 5 * u,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                });
            } else {
                events11.push(RawEvent::simple(s, Street::Preflop, ActionKind::Call, 10 * u));
            }
        }
        events11.push(RawEvent::simple(1, Street::Preflop, ActionKind::Call, 5 * u));
        events11.push(RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0));
        for st in [Street::Flop, Street::Turn, Street::River] {
            for i in 0..10 {
                events11.push(RawEvent::simple((i + 1) as u8, st, ActionKind::Check, 0));
            }
        }
        events11.push(RawEvent::simple(11, Street::Showdown, ActionKind::Collect, 55 * u));
        events11.push(RawEvent::simple(10, Street::Showdown, ActionKind::Collect, 50 * u));
        let mut h_many = canonicalize_and_verify(
            RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: "940103".into(),
                tournament_id: None,
                table_name: "ManyT".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 11,
                button_seat: 11,
                timestamp_utc: 1_797_200_200,
                sb_units: 5 * u,
                bb_units: 10 * u,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 0,
                bounty_pool_cents: 0,
                buyin_currency: Currency::Usd,
                buyin_known: false,
                tournament_level: 0,
                rake_units: 0,
                splash_fee_units: 0,
                splash_dropped_units: 0,
                jackpot_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: Some(105 * u),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                seats: seats11,
                events: events11,
                boards: bs_11,
                raw_text: String::new(),
            },
            940_103,
            1,
        )
        .unwrap();
        let _ = pd_equity::compute_allin_ev_in_place(&mut h_many);
        assert_ne!(h_many.hand_rec.flags & hand_flags::ALLIN_EV_TOO_MANY_PLAYERS, 0);

        {
            let mut db = db_arc.write().unwrap();
            db.ingest_hands("p201.txt", vec![h_norm, h_conf, h_many], vec![])
                .unwrap();
        }
        let hd1: Value = client
            .get(format!("{base}/api/hands/1"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(hd1.get("allin_ev_unavailable_reason").is_none_or(Value::is_null));

        let hd2: Value = client
            .get(format!("{base}/api/hands/2"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            hd2["allin_ev_unavailable_reason"].as_str(),
            Some("conflicting_main_pot")
        );

        let hd3: Value = client
            .get(format!("{base}/api/hands/3"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            hd3["allin_ev_unavailable_reason"].as_str(),
            Some("too_many_players")
        );
    }

    // 3. R9-P2-02: QuickStats budget_exceeded (>96 dirty segments) + corrupt segment error propagation (5xx, never 499).
    {
        let p_budget = dir.join("r9_p2_02_budget.pddb");
        let (_p, db_arc) = state.open_or_create_db(&p_budget, true, true).unwrap();
        let hero_pid = {
            let mut db = db_arc.write().unwrap();
            for i in 1..=98u64 {
                let raw = sample_ps_cash(941_000 + i, "BudgetT", "BudgetHero", "BudgetVil", "2.50");
                let mut ch = canonicalize_and_verify(
                    parse_hand_auto(&raw).unwrap(),
                    i,
                    i as u32,
                )
                .unwrap();
                enrich_hand(&mut ch);
                db.ingest_hands(format!("b_{i}.txt"), vec![ch], vec![])
                    .unwrap();
            }
            let pid = db
                .resolve_player_id(Room::PokerStars, "BudgetHero")
                .unwrap()
                .unwrap();
            db.debug_force_summary_dirty_delta(pid, 50).unwrap();
            let res = pd_server::handlers_players::quick_stats_for_player_game_cancellable(
                &db,
                pid,
                GameType::Nlh,
                &|| false,
            )
            .unwrap();
            assert!(res.stats_unavailable);
            assert_eq!(res.stats_status, Some("budget_exceeded"));
            assert_eq!(res.stats.hands, 98);
            assert!(res.stats.vpip_pct().is_none());
            pid
        };
        let hd98: Value = client
            .get(format!("{base}/api/hands/98"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let seat = hd98["seats"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["player_id"].as_u64() == Some(hero_pid))
            .unwrap();
        assert_eq!(seat["live_stats"]["hands"].as_u64(), Some(98));
        assert_eq!(seat["live_stats"]["stats_unavailable"].as_bool(), Some(true));
        assert_eq!(
            seat["live_stats"]["stats_status"].as_str(),
            Some("budget_exceeded")
        );

        // Part B: corrupt segment under dirty summary -> Err (5xx), NOT 499 Cancelled.
        let p_cor = dir.join("r9_p2_02_corrupt.pddb");
        {
            let mut db = pd_storage::Database::open_or_create(&p_cor).unwrap();
            for i in 1..=2u64 {
                let raw = sample_ps_cash(942_000 + i, "CorQsT", "CorQsHero", "CorQsVil", "2.50");
                let mut ch = canonicalize_and_verify(
                    parse_hand_auto(&raw).unwrap(),
                    i,
                    i as u32,
                )
                .unwrap();
                enrich_hand(&mut ch);
                db.ingest_hands(format!("c_{i}.txt"), vec![ch], vec![])
                    .unwrap();
            }
        }
        let mut seg_dirs: Vec<_> = fs::read_dir(p_cor.join("segments"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.is_dir())
            .collect();
        seg_dirs.sort();
        fs::write(seg_dirs[0].join("player_hands.zst"), vec![0xFFu8; 32]).unwrap();
        let (_p, cor_arc) = state.open_or_create_db(&p_cor, true, true).unwrap();
        {
            let mut db = cor_arc.write().unwrap();
            let pid = db
                .resolve_player_id(Room::PokerStars, "CorQsHero")
                .unwrap()
                .unwrap();
            db.debug_force_summary_dirty_delta(pid, 20).unwrap();
            let err = pd_server::handlers_players::quick_stats_for_player_game_cancellable(
                &db,
                pid,
                GameType::Nlh,
                &|| false,
            )
            .expect_err("corrupt dirty segment must return Err, not 0/None");
            assert!(
                err.status.is_server_error() && err.status.as_u16() != 499,
                "expected 5xx storage error, got {}",
                err.status
            );
        }
        let hd_cor = client
            .get(format!("{base}/api/hands/2"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap();
        assert!(
            hd_cor.status().is_server_error(),
            "corrupt quick_stats segment must fail HTTP /api/hands/2 with 5xx, got {}",
            hd_cor.status()
        );
    }

    // 4. R9-P2-03: clean-summary SQLite error propagates as 5xx on /api/stats/by-player & /api/antifraud/run.
    {
        let p_sql = dir.join("r9_p2_03_sql.pddb");
        let h1 = sample_ps_cash(943_001, "SqlT1", "SqlHero", "SqlVil", "2.50");
        let h2 = sample_ps_cash(943_002, "SqlT2", "SqlHero", "SqlVil", "2.50");
        ingest_raws(&p_sql, &state, "sql.txt", &[&h1, &h2]);
        {
            let (_p, sql_arc) = state.active_db().unwrap();
            let mut db = sql_arc.write().unwrap();
            db.debug_drop_player_summary_table().unwrap();
        }
        let fast_err = client
            .post(format!("{base}/api/stats/by-player"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "stat_ids": ["HANDS", "BB_PER_100"] }))
            .send()
            .await
            .unwrap();
        assert!(
            fast_err.status().is_server_error(),
            "missing player_summary must return 5xx on stats/by-player fast path, got {}",
            fast_err.status()
        );
        let vm_err = client
            .post(format!("{base}/api/stats/by-player"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "stat_ids": ["HANDS", "VPIP"], "min_hands": 1 }))
            .send()
            .await
            .unwrap();
        assert!(
            vm_err.status().is_server_error(),
            "missing player_summary must return 5xx on stats/by-player VM path, got {}",
            vm_err.status()
        );
        let custom_prof = json!({
            "id": "r9-p2-03",
            "label": "R9-P2-03",
            "room": "pokerstars",
            "minHands": 1,
            "statKeys": ["VPIP"],
            "values": { "vpip": { "statKey": "VPIP", "label": "VPIP" } },
            "layers": {
                "reduce": [{ "id": "r1", "valueKey": "vpip", "op": ">=", "value": 0.0 }],
                "prove": [],
                "veto": []
            }
        });
        let af_err = client
            .post(format!("{base}/api/antifraud/run"))
            .header("X-H2N5-Token", tok)
            .json(&json!({
                "custom_profile_json": custom_prof,
                "min_hands": 1,
                "save": false
            }))
            .send()
            .await
            .unwrap();
        assert!(
            af_err.status().is_server_error(),
            "missing player_summary must return 5xx on antifraud/run, got {}",
            af_err.status()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a4_batch_raw_export_matches_legacy_get_hand_by_uid_parity() {
    let tok = "tok_a4";
    let (state, dir, _guard) = new_state("a4", tok);
    let db_path = dir.join("a4.pddb");
    let h1 = sample_ps_cash(10001, "ExportA", "Hero", "Villain1", "2.50");
    let h2 = sample_ps_cash(10002, "ExportB", "Hero", "Villain1", "2.50");
    ingest_raws(&db_path, &state, "a4.txt", &[&h1, &h2]);

    {
        let (_, db_arc) = state.active_db().unwrap();
        let db = db_arc.read().unwrap();
        let batch = db.read_raw_hands_batch_for_export(&[2, 1, 999]).unwrap();
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[2], None, "non-existent UID must map to None");
        let legacy1 = db.get_hand_by_uid(1).unwrap().unwrap().raw_text;
        let legacy2 = db.get_hand_by_uid(2).unwrap().unwrap().raw_text;
        assert_eq!(batch[0].as_ref().and_then(|o| o.as_deref()), Some(legacy2.as_str()));
        assert_eq!(batch[1].as_ref().and_then(|o| o.as_deref()), Some(legacy1.as_str()));
    }

    let base = spawn_server(state).await;
    let client = Client::new();
    let dl = client
        .post(format!("{base}/api/hands/export/download"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "source_mode": "db",
            "format": "original",
            "output_mode": "single_txt"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dl.status(), 200);
    let text = dl.text().await.unwrap();
    assert!(text.contains("PokerStars Hand #10001"));
    assert!(text.contains("PokerStars Hand #10002"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s01_s14_db_uuid_conflicts_on_rollback_and_research_runs() {
    let tok = "tok_s01_s14";
    let (state, dir, _guard) = new_state("s01_s14", tok);
    let db_a = dir.join("db_a.pddb");
    let db_b = dir.join("db_b.pddb");

    let a1 = sample_ps_cash(20001, "TabA", "HeroA", "VilA", "2.50");
    let b1 = sample_ps_cash(20002, "TabB1", "HeroB", "VilB", "2.50");
    let b2 = sample_ps_cash(20003, "TabB2", "HeroB", "VilB", "2.50");

    ingest_raws(&db_a, &state, "a.txt", &[&a1]);
    let uuid_a = {
        let (_, arc) = state.active_db().unwrap();
        let db = arc.read().unwrap();
        let rec = db
            .create_research_run_in_folder("RunFromA", "table", "", "native", "{}", "{\"v\":\"A\"}", "")
            .unwrap();
        assert_eq!(rec.run_id, 1);
        db.db_uuid().to_string()
    };

    ingest_raws(&db_b, &state, "b.txt", &[&b1, &b2]);
    let uuid_b = {
        let (_, arc) = state.active_db().unwrap();
        let db = arc.read().unwrap();
        let rec = db
            .create_research_run_in_folder("RunFromB", "table", "", "native", "{}", "{\"v\":\"B\"}", "")
            .unwrap();
        assert_eq!(rec.run_id, 1);
        db.db_uuid().to_string()
    };
    assert_ne!(uuid_a, uuid_b);

    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // Active DB is B. Stale `GET /api/uploads` from A had `uuid_a`.
    let up_b: Value = client
        .get(format!("{base}/api/uploads"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(up_b["db_uuid"].as_str(), Some(uuid_b.as_str()));
    assert!(up_b["manifest_generation"].is_u64());

    // S01: Rollback WITHOUT `expected_db_uuid` or WITH stale `uuid_a` must 409 Conflict!
    for bad_body in [json!({}), json!({ "expected_db_uuid": uuid_a })] {
        let res = client
            .post(format!("{base}/api/uploads/1/rollback"))
            .header("X-H2N5-Token", tok)
            .json(&bad_body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 409, "stale/missing expected_db_uuid rollback must return 409: {bad_body}");
    }
    assert_eq!(state.active_db().unwrap().1.read().unwrap().fast_live_hand_count(), 2);

    // S14: Fetching or exporting run_id=1 while sending `expected_db_uuid = uuid_a` MUST 409 Conflict!
    let get_stale = client
        .get(format!("{base}/api/research/1?expected_db_uuid={uuid_a}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert_eq!(get_stale.status(), 409, "stale get_research_run must return 409");

    let exp_stale = client
        .get(format!("{base}/api/research/1/export?expected_db_uuid={uuid_a}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert_eq!(exp_stale.status(), 409, "stale export_research_run must return 409");

    let get_ok = client
        .get(format!("{base}/api/research/1?expected_db_uuid={uuid_b}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert_eq!(get_ok.status(), 200);
    assert_eq!(get_ok.json::<Value>().await.unwrap()["title"], "RunFromB");

    // Matching expected_db_uuid rolls back B upload 1 cleanly.
    let ok_rb = client
        .post(format!("{base}/api/uploads/1/rollback"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "expected_db_uuid": uuid_b }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_rb.status(), 200);
    assert_eq!(ok_rb.json::<Value>().await.unwrap()["rolled_back"], true);
    assert_eq!(state.active_db().unwrap().1.read().unwrap().fast_live_hand_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s02_s15_s16_auto_import_cancel_db_recreate_and_upload_cleanup() {
    let tok = "tok_s02_s16";
    let (state, dir, _guard) = new_state("s02_s16", tok);
    let watch_dir = dir.join("watch");
    fs::create_dir_all(&watch_dir).unwrap();
    let hh_file = watch_dir.join("auto_hand.txt");
    fs::write(&hh_file, sample_ps_cash(30001, "AutoT", "AutoHero", "AutoVil", "2.50")).unwrap();
    if let Ok(f) = fs::OpenOptions::new().write(true).open(&hh_file) {
        let _ = f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(10));
    }

    let db_path = dir.join("recreate.pddb");
    let (_, db_arc_1) = state.open_or_create_db(&db_path, true, true).unwrap();
    let uuid_1 = db_arc_1.read().unwrap().db_uuid().to_string();

    {
        let mut g = state.global_config.lock().unwrap();
        let cfg_json = json!({
            "enabled": true,
            "poll_interval_secs": 15,
            "folders": [{
                "id": "f1",
                "label": "Watch1",
                "path": watch_dir.display().to_string(),
                "enabled": true,
                "store_raw_text": false,
                "target_db_path": null
            }]
        })
        .to_string();
        g.set_setting(SETTING_AUTO_IMPORT_CONFIG, &cfg_json).unwrap();
    }

    // S02: Shutting down before read returns skipped/cancelled AND must NEVER mark file as `seen`.
    state.auto_import.shutdown.store(true, Ordering::Release);
    let cancelled = run_auto_import_cycle(&state, true);
    assert_eq!(cancelled.hands_inserted, 0);
    state.auto_import.shutdown.store(false, Ordering::Release);

    let after_cancel = run_auto_import_cycle(&state, true);
    assert_eq!(
        after_cancel.hands_inserted, 1,
        "cancelled cycle must leave file unmarked so retry imports it (inserted={})",
        after_cancel.hands_inserted
    );

    // S16: Recreate a brand-new empty DB at the EXACT same path -> new `db_uuid` -> MUST re-import same file!
    drop(db_arc_1);
    let db_b_tmp = dir.join("temp_other.pddb");
    let _ = state.open_or_create_db(&db_b_tmp, true, true).unwrap();
    state.delete_database(&db_path).unwrap();

    let (_, db_arc_2) = state.open_or_create_db(&db_path, true, true).unwrap();
    let uuid_2 = db_arc_2.read().unwrap().db_uuid().to_string();
    assert_ne!(uuid_1, uuid_2);

    let after_recreate = run_auto_import_cycle(&state, true);
    assert_eq!(
        after_recreate.hands_inserted, 1,
        "recreated DB at same path with new db_uuid must NOT inherit old `seen` (inserted={})",
        after_recreate.hands_inserted
    );

    // S15: Cancelling a streaming upload on finalize error frees `active_uploads` cleanly so rollback/compact aren't stuck Busy.
    {
        let mut db = db_arc_2.write().unwrap();
        let uid_bad = db.begin_streaming_upload("bad.txt", IngestOptions::default()).unwrap();
        db.cancel_streaming_upload(uid_bad, false).unwrap();
        assert!(db.compact_segments().is_ok(), "compaction must not hit Busy after cancelled streaming upload");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s04_d01_sync_cabinet_never_uploads_hh_and_ask_checks_expected_db_uuid() {
    let eval_calls = Arc::new(AtomicUsize::new(0));
    let eval_calls_srv = Arc::clone(&eval_calls);
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_base = format!("http://{}", mock_listener.local_addr().unwrap());

    let mock_app = Router::new()
        .route(
            "/api/v1/me",
            get(|| async {
                Json(json!({
                    "ok": true,
                    "auth_kind": "api_key",
                    "key_last4": "0401",
                    "hands_left": 50000,
                    "hands_held": 0,
                    "credits_balance": 20,
                    "credits_held": 0,
                    "plan": { "kind": "pro", "name": "Pro", "expires_at": "2026-12-31T00:00:00Z", "renews": true },
                    "coach_mode": false
                }))
            }),
        )
        .route(
            "/api/v1/cabinet",
            get(|| async {
                Json(json!({
                    "ok": true,
                    "role": "street",
                    "target": "hero_s04",
                    "label": "HeroS04",
                    "school_auto_upload": false,
                    "total_hands": 1,
                    "first_day": "2026-12-01",
                    "last_day": "2026-12-01",
                    "last_hand_at": 1796000000000i64,
                    "days": {},
                    "months": []
                }))
            }),
        )
        .route(
            "/api/v1/cabinet/mistakes",
            get(|| async {
                Json(json!({
                    "ok": true,
                    "month": "2026-12",
                    "threshold": "20",
                    "total": 1,
                    "offset": 0,
                    "returned": 1,
                    "has_more": false,
                    "next_offset": Value::Null,
                    "size_lo": [0.0, 0.3, 0.5, 0.8, 1.2],
                    "size_hi": [0.3, 0.5, 0.8, 1.2, 9.9],
                    "mistakes": [{
                        "hand_id": "40001",
                        "room": "PokerStars",
                        "nick": "HeroS04",
                        "flag_key": "fk_s04",
                        "done": false,
                        "starred": false,
                        "zone": "<10%",
                        "hero_action": "check",
                        "models_consensus": "raise",
                        "hero_action_prob_avg": 0.05,
                        "hero_dec_index": 1,
                        "topic": "RvBB",
                        "decision": "cbet_ip",
                        "spot": { "street": "flop", "pot_bb": 4.5, "to_call_bb": 0.0 },
                        "models": [{ "model": "Glum", "fold": 0.0, "check": 0.05, "call": 0.0, "raise": 0.95, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.1,0.8,0.1,0.0,0.0] }]
                    }]
                }))
            }),
        )
        .route(
            "/api/v1/hands/evaluate",
            post(move || {
                let c = Arc::clone(&eval_calls_srv);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Json(json!({ "ok": true }))
                }
            }),
        );
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });

    let tok = "tok_s04";
    let (state, dir, _guard) = new_state("s04_d01", tok);
    let db_path = dir.join("s04.pddb");
    let raw_hh = sample_ps_cash(40001, "CabinetT", "HeroS04", "VillainS04", "2.50");
    ingest_raws(&db_path, &state, "s04.txt", &[&raw_hh]);
    let db_uuid = state.active_db().unwrap().1.read().unwrap().db_uuid().to_string();

    {
        let mut g = state.global_config.lock().unwrap();
        g.set_setting(SETTING_BULOCHKA_API_KEY, "vyk_s04_test_0123456789abcdef").unwrap();
        g.set_setting(SETTING_BULOCHKA_BASE_URL, &mock_base).unwrap();
    }

    let base = spawn_server(state).await;
    let client = Client::new();

    let sync_res = client
        .post(format!("{base}/api/bulochka/vychitka/sync-cabinet"))
        .header("X-H2N5-Token", tok)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(sync_res.status(), 200);
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert_eq!(
        eval_calls.load(Ordering::SeqCst),
        0,
        "S04: sync-cabinet must NEVER trigger outbound POST /api/v1/hands/evaluate HH uploads"
    );

    // D-01 & P1#12: Hand detail + Hand state expose db_uuid; switching DB or omitting/mismatching expected_db_uuid must 409!
    let hd: Value = client
        .get(format!("{base}/api/hands/1"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hd["db_uuid"].as_str(), Some(db_uuid.as_str()));

    let hs: Value = client
        .get(format!("{base}/api/bulochka/hands/1?expected_db_uuid={db_uuid}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hs["db_uuid"].as_str(), Some(db_uuid.as_str()));

    let stale_state = client
        .get(format!("{base}/api/bulochka/hands/1?expected_db_uuid=00000000-0000-0000-0000-000000000000"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert_eq!(stale_state.status(), 409, "stale expected_db_uuid on hand state must fail 409");

    for bad_ask in [
        json!({ "question": "Check line", "expected_db_uuid": "00000000-0000-0000-0000-000000000000" }),
        json!({ "question": "Check line", "expected_db_uuid": null }),
        json!({ "question": "Check line" }),
    ] {
        let stale_ask = client
            .post(format!("{base}/api/bulochka/hands/1/ask"))
            .header("X-H2N5-Token", tok)
            .json(&bad_ask)
            .send()
            .await
            .unwrap();
        assert_eq!(stale_ask.status(), 409, "P1#12 Ask with missing/stale expected_db_uuid must fail 409: {bad_ask}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s08_s11_s12_s19_compare_validation_dirty_af_and_stale_pots_save() {
    let tok = "tok_s08_s19";
    let (state, dir, _guard) = new_state("s08_s19", tok);
    let db_path = dir.join("s08_s19.pddb");

    // 2 hands: Alpha opens SB in hand 1 and folds SB in hand 2 -> 2 hands, VPIP=50%.
    let hh1 = "\
PokerStars Hand #50001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:01 UTC
Table 'R1' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Ks]
Alpha: raises $2.00 to $2.50
Bravo: folds
Uncalled bet ($1.50) returned to Alpha
Alpha collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
    let hh2 = "\
PokerStars Hand #50002: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:02 UTC
Table 'R1' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Alpha: folds
Uncalled bet ($0.50) returned to Bravo
Bravo collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0
";
    ingest_raws(&db_path, &state, "s08_seed.txt", &[hh1, hh2]);
    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // S08: Reject blank subject id, duplicate subject id, and unknown reference_subject_id with 400 (0 rows saved).
    for bad_req in [
        json!({
            "subjects": [{ "id": "   ", "spec": { "kind": "all" } }],
            "stats": [{ "stat_id": "VPIP" }],
            "save": true
        }),
        json!({
            "subjects": [
                { "id": "x", "spec": { "kind": "all" } },
                { "id": "x", "spec": { "kind": "all" } }
            ],
            "stats": [{ "stat_id": "VPIP" }],
            "save": true
        }),
        json!({
            "subjects": [{ "id": "a", "spec": { "kind": "all" } }],
            "stats": [{ "stat_id": "VPIP" }],
            "reference_subject_id": "missing_id",
            "save": true
        }),
    ] {
        let r = client
            .post(format!("{base}/api/research/compare"))
            .header("X-H2N5-Token", tok)
            .json(&bad_req)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "S08 invalid compare request must fail 400: {bad_req}");
    }
    assert!(
        state
            .active_db()
            .unwrap()
            .1
            .read()
            .unwrap()
            .list_research_run_summaries(Some("subjects_compare"), 10, 0)
            .unwrap()
            .is_empty()
    );

    // S11 & S12: Force dirty player_summary delta (+99 bogus hands on Alpha -> is_summary_dirty() == true),
    // then run custom profile (`minHands: 2`) with `min_hands: null, save: true`.
    let alpha_pid = state
        .active_db()
        .unwrap()
        .1
        .read()
        .unwrap()
        .resolve_player_id(Room::PokerStars, "Alpha")
        .unwrap()
        .unwrap();
    state
        .active_db()
        .unwrap()
        .1
        .write()
        .unwrap()
        .debug_force_summary_dirty_delta(alpha_pid, 99)
        .unwrap();

    let custom_prof = json!({
        "id": "s12-custom",
        "label": "S12 Screen",
        "room": "pokerstars",
        "minHands": 2,
        "statKeys": ["VPIP"],
        "values": { "vpip": { "statKey": "VPIP", "label": "VPIP" } },
        "layers": {
            "reduce": [{ "id": "r1", "valueKey": "vpip", "op": ">=", "value": 0.0 }],
            "prove": [],
            "veto": []
        }
    });
    // P2#4: Non-saved /api/antifraud/run MUST still return profile_sha256, profile_json, effective_rooms, profile_room_tag.
    let af_unsaved: Value = client
        .post(format!("{base}/api/antifraud/run"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "custom_profile_json": custom_prof,
            "min_hands": 2,
            "save": false
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        af_unsaved["profile_sha256"].as_str().is_some_and(|s| s.len() == 64),
        "P2#4 unsaved antifraud response must include profile_sha256: {af_unsaved}"
    );
    assert!(af_unsaved["profile_json"].is_object());
    assert_eq!(af_unsaved["profile_room_tag"].as_str(), Some("pokerstars"));

    let af_res: Value = client
        .post(format!("{base}/api/antifraud/run"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "custom_profile_json": custom_prof,
            "min_hands": null,
            "save": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let alpha_row = af_res["roster"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["player_name"] == "Alpha")
        .unwrap();
    // 1/2 VPIP = 50% (NOT poisoned by dirty 99-hand delta!).
    assert_eq!(alpha_row["hands"].as_u64(), Some(2), "S11 dirty summary must report exact hands=2: {alpha_row}");
    assert_eq!(alpha_row["total_db_hands"].as_u64(), Some(2), "S11 dirty summary must report total_db_hands=2: {alpha_row}");
    assert!(
        (alpha_row["vpip_pct"].as_f64().unwrap() - 50.0).abs() < 0.01,
        "S11 dirty summary must fall back to exact segment scan even with <=2000 rows: {alpha_row}"
    );
    let saved_id = af_res["saved_run_id"].as_i64().unwrap();
    let run_detail: Value = client
        .get(format!("{base}/api/research/{saved_id}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        run_detail["title"].as_str().unwrap().contains("≥2 рук"),
        "S12 default title must use effective report.min_hands=2: {}",
        run_detail["title"]
    );
    assert_eq!(run_detail["params"]["min_hands"].as_u64(), Some(2));
    assert!(run_detail["params"]["profile_sha256"].as_str().is_some_and(|s| s.len() == 64));
    assert!(run_detail["params"]["profile_json"].is_object());
    assert_eq!(run_detail["params"]["profile_room_tag"].as_str(), Some("pokerstars"));

    // S19: Compute pots on snapshot A, import new hand to advance to snapshot B and warm index on B,
    // then save old snapshot A report with empty top lists -> must NOT enrich from snapshot B!
    let pots_a: Value = client
        .post(format!("{base}/api/research/pots-report"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "all" } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sig_a = pots_a["db_snapshot_sig"].as_str().unwrap().to_string();
    let uuid_cur = pots_a["db_uuid"].as_str().unwrap().to_string();

    let hh3_big = "\
PokerStars Hand #50099: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:03 UTC
Table 'BigPotB' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Ah]
Alpha: raises $2.00 to $2.50
Bravo: calls $1.50
*** FLOP *** [Kc 7d 2s]
Bravo: checks
Alpha: bets $5.00
Bravo: folds
Uncalled bet ($5.00) returned to Alpha
Alpha collected $5.00 from pot
*** SUMMARY ***
Total pot $5.00 | Rake $0
";
    ingest_raws(&db_path, &state, "s19_b.txt", &[&hh3_big]);

    // Warm B's pots index cache.
    let pots_b: Value = client
        .post(format!("{base}/api/research/pots-report"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "all" } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(sig_a, pots_b["db_snapshot_sig"].as_str().unwrap());

    // Submit old snapshot A with empty top_won/top_lost/largest_pots
    let mut old_report = pots_a["report"].clone();
    old_report["top_won"] = json!([]);
    old_report["top_lost"] = json!([]);
    old_report["largest_pots"] = json!([]);
    let saved_a: Value = client
        .post(format!("{base}/api/research/runs"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "title": "OldSnapshotA",
            "kind": "pots_report",
            "expected_db_uuid": uuid_cur,
            "params": {
                "db_uuid": uuid_cur,
                "db_snapshot_sig": sig_a
            },
            "pot_report": old_report,
            "pots_request": { "subject": { "kind": "all" } }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let saved_a_id = saved_a["run_id"].as_i64().unwrap();
    let detail_a: Value = client
        .get(format!("{base}/api/research/{saved_a_id}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for list_key in ["top_won", "top_lost", "largest_pots"] {
        let len = detail_a["payload"]["pot_report"][list_key]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0);
        assert_eq!(
            len, 0,
            "S19: stale snapshot A save must NOT inject live snapshot B hands into {list_key}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s17_per_consumer_popup_scopes_and_db_switch_eviction() {
    let tok = "tok_s17";
    let (state, dir, _guard) = new_state("s17", tok);
    let db_a = dir.join("s17_a.pddb");
    let db_b = dir.join("s17_b.pddb");
    let h1 = sample_ps_cash(60001, "PopA", "Alpha", "Bravo", "2.50");
    let h2 = sample_ps_cash(60002, "PopB", "Charlie", "Delta", "2.50");
    ingest_raws(&db_a, &state, "a.txt", &[&h1]);

    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    let add_pop: Value = client
        .post(format!("{base}/api/popups/add-stat"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "new_popup_name": "S17Popup",
            "new_page_title": "Main",
            "stat_id": "VPIP"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pid = add_pop["popup_id"].as_i64().unwrap();

    // Two concurrent unscoped requests (no X-H2N5-Client-Id) AND two different X-H2N5-Client-Id windows
    // evaluating the SAME `popup_id` for different subjects must ALL succeed (never cancel each other!).
    let (r1, r2) = tokio::join!(
        client
            .post(format!("{base}/api/popups/{pid}/evaluate"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": { "kind": "all" } }))
            .send(),
        client
            .post(format!("{base}/api/popups/{pid}/evaluate"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": { "kind": "room", "rooms": ["pokerstars"] } }))
            .send()
    );
    assert_eq!(r1.unwrap().status(), 200);
    assert_eq!(r2.unwrap().status(), 200);

    let (w1, w2) = tokio::join!(
        client
            .post(format!("{base}/api/popups/{pid}/evaluate"))
            .header("X-H2N5-Token", tok)
            .header("X-H2N5-Client-Id", "win-alpha")
            .json(&json!({ "subject": { "kind": "room", "rooms": ["ggpoker"] } }))
            .send(),
        client
            .post(format!("{base}/api/popups/{pid}/evaluate"))
            .header("X-H2N5-Token", tok)
            .header("X-H2N5-Client-Id", "win-beta")
            .json(&json!({ "subject": { "kind": "room", "rooms": ["888poker"] } }))
            .send()
    );
    assert_eq!(w1.unwrap().status(), 200);
    assert_eq!(w2.unwrap().status(), 200);

    // Switching active DB bumps `active_db_epoch` and evicts idle handle for `db_a`.
    let (_, _, locked_epoch) = state.active_db_with_epoch().unwrap();
    let epoch_before = state.active_db_epoch.load(Ordering::Acquire);
    assert_eq!(locked_epoch, epoch_before);
    ingest_raws(&db_b, &state, "b.txt", &[&h2]);
    let (_, _, epoch_after_atomic) = state.active_db_with_epoch().unwrap();
    let epoch_after = state.active_db_epoch.load(Ordering::Acquire);
    assert_eq!(epoch_after_atomic, epoch_after);
    assert!(epoch_after > epoch_before, "switching active DB must bump active_db_epoch");
    let (_, dbs) = state.list_registered_dbs().unwrap();
    assert_eq!(
        dbs.len(),
        1,
        "idle db_a must be evicted once active DB switches to db_b (registered={})",
        dbs.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_r1_p1_10_marks_allow_ci_fallback_false_on_case_collision() {
    let tok = "tok_p1_10";
    let (state, dir, _guard) = new_state("p1_10", tok);
    let db_path = dir.join("p1_10.pddb");
    let h1 = sample_ps_cash(70001, "CaseT", "Ace", "ace", "2.50");
    ingest_raws(&db_path, &state, "p1_10.txt", &[&h1]);

    let base = spawn_server(state).await;
    let client = Client::new();

    // Mark only `Ace` while `ace` also exists in same room -> `allow_ci_fallback` MUST be false!
    let up = client
        .post(format!("{base}/api/marks"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "room": "pokerstars",
            "player_name": "Ace",
            "mark": "review",
            "note": "Exact Ace note"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(up.status(), 200);

    // Also add an orphan mark for `SoloMissing` (no collision in players table) -> `allow_ci_fallback` MUST be true!
    let up2 = client
        .post(format!("{base}/api/marks"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "room": "pokerstars",
            "player_name": "SoloMissing",
            "mark": "flagged",
            "note": "No collision"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(up2.status(), 200);

    let list: Value = client
        .get(format!("{base}/api/marks"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let marks = list["marks"].as_array().unwrap();
    let ace_mark = marks.iter().find(|m| m["player_name"] == "Ace").unwrap();
    assert_eq!(
        ace_mark["allow_ci_fallback"].as_bool(),
        Some(false),
        "P1#10 existing case-colliding Ace/ace must forbid CI fallback: {ace_mark}"
    );
    let solo_mark = marks.iter().find(|m| m["player_name"] == "SoloMissing").unwrap();
    assert_eq!(
        solo_mark["allow_ci_fallback"].as_bool(),
        Some(true),
        "P1#10 non-colliding mark should keep allow_ci_fallback=true: {solo_mark}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_r2_new_p2_05_unsaved_pots_report_aborts_on_active_db_switch() {
    let tok = "tok_new_p2_05";
    let (state, dir, _guard) = new_state("new_p2_05", tok);
    let db_a = dir.join("a.pddb");
    let db_b = dir.join("b.pddb");
    let h1 = sample_ps_cash(80001, "EpochA", "HeroA", "VillainA", "2.50");
    let h2 = sample_ps_cash(80002, "EpochB", "HeroB", "VillainB", "2.50");
    ingest_raws(&db_a, &state, "a.txt", &[&h1]);
    ingest_raws(&db_b, &state, "b.txt", &[&h2]);

    // Switch back to db_a as active DB, then hold its write lock while POST /api/research/pots-report (save: false) starts.
    let (_pa, db_a_arc) = state.open_or_create_db(&db_a, false, true).unwrap();
    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    let write_guard = db_a_arc.write().unwrap();
    let req_task = tokio::spawn({
        let client = client.clone();
        let url = format!("{base}/api/research/pots-report");
        async move {
            client
                .post(url)
                .header("X-H2N5-Token", tok)
                .json(&json!({
                    "subject": { "kind": "room", "rooms": ["pokerstars"] },
                    "save": false
                }))
                .send()
                .await
                .unwrap()
        }
    });

    // Give the handler time to enter spawn_blocking and block on db_a_arc.read().
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    // Switch active DB to db_b -> bumps active_db_epoch without locking db_a_arc.
    state.open_or_create_db(&db_b, false, true).unwrap();
    drop(write_guard);

    let resp = req_task.await.unwrap();
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    assert!(
        !status.is_success(),
        "NEW-P2-05 unsaved pots-report must abort cleanly on mid-flight DB switch instead of returning 200 stale db_a data (status={status}, body={body})"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r4_p1_02_compact_start_and_p1_10_players_graph_ev_overlay_parity() {
    let tok = "tok_r4_srv";
    let (state, dir, _guard) = new_state("r4_srv", tok);
    let db_path = dir.join("r4.pddb");
    let hidden_ps = "\
PokerStars Hand #910001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:01 UTC
Table 'R4Exp' 6-max Seat #1 is the button
Seat 1: HeroR4 ($20.00 in chips)
Seat 2: VillainR4 ($20.00 in chips)
HeroR4: posts small blind $0.50
VillainR4: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroR4 [Ah Ad]
HeroR4: calls $0.50
VillainR4: checks
*** FLOP *** [As 7d 2c]
VillainR4: checks
HeroR4: checks
*** TURN *** [As 7d 2c] [Ks]
VillainR4: bets $19.00 and is all-in
HeroR4: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
HeroR4: shows [Ah Ad] (three of a kind, Aces)
HeroR4 collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
    let full_ps = "\
PokerStars Hand #910001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:01 UTC
Table 'R4Exp' 6-max Seat #1 is the button
Seat 1: HeroR4 ($20.00 in chips)
Seat 2: VillainR4 ($20.00 in chips)
HeroR4: posts small blind $0.50
VillainR4: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroR4 [Ah Ad]
HeroR4: calls $0.50
VillainR4: checks
*** FLOP *** [As 7d 2c]
VillainR4: checks
HeroR4: checks
*** TURN *** [As 7d 2c] [Ks]
VillainR4: bets $19.00 and is all-in
HeroR4: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
HeroR4: shows [Ah Ad] (three of a kind, Aces)
VillainR4: shows [Kh Kd] (three of a kind, Kings)
HeroR4 collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
    ingest_raws(&db_path, &state, "u1.txt", &[hidden_ps]);
    ingest_raws(&db_path, &state, "u2.txt", &[full_ps]);
    let hero_pid = state
        .active_db()
        .unwrap()
        .1
        .read()
        .unwrap()
        .resolve_player_id(Room::PokerStars, "HeroR4")
        .unwrap()
        .unwrap();

    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // P1-10: POST /api/players/graph without hole-card filter (`only_with_hole_cards: false`) must return
    // overlaid ~19.0909 bb EV for both single-player and pool subjects.
    for subj in [json!({ "kind": "player", "player_id": hero_pid }), json!({ "kind": "all" })] {
        let gr: Value = client
            .post(format!("{base}/api/players/graph"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": subj }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ev_bb = gr["ev_bb"].as_f64().unwrap();
        assert!(
            (ev_bb - 19.0909).abs() < 0.05 || (subj["kind"] == "all" && ev_bb.abs() < 0.05),
            "graph ev_bb mismatch for subject={subj}: {ev_bb}"
        );
        if subj["kind"] == "player" {
            assert!(
                (ev_bb - 19.0909).abs() < 0.05,
                "Hero graph without hole-card filter must return overlaid ~19.0909 bb EV, got {ev_bb}"
            );
        }
    }

    // P1-02: Simulate deferred EV backfill pending (> 5,000 live overlays) on active DB (`ev_overlay_backfill_pending=true`),
    // verify GET /api/databases surfaces summary_dirty=true & ev_overlay_backfill_pending=true,
    // and verify POST /api/compact/start runs EV backfill before repacking cleanly.
    drop(client);
    {
        let (_, db_arc) = state.active_db().unwrap();
        let tmpl_h_raw = "\
PokerStars Hand #910500: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'R4Fill' 6-max Seat #1 is the button
Seat 1: FillA ($100.00 in chips)
Seat 2: FillB ($100.00 in chips)
FillA: posts small blind $0.50
FillB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to FillA [As Ks]
FillA: raises $1.50 to $2.00
FillB: folds
Uncalled bet ($1.00) returned to FillA
FillA collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
        let tmpl_r_raw = "\
PokerStars Hand #910500: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'R4Fill' 6-max Seat #1 is the button
Seat 1: FillA ($100.00 in chips)
Seat 2: FillB ($100.00 in chips)
FillA: posts small blind $0.50
FillB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to FillA [As Ks]
FillA: raises $1.50 to $2.00
FillB: folds
Uncalled bet ($1.00) returned to FillA
FillA collected $2.00 from pot
*** SHOW DOWN ***
FillB: shows [7c 7d]
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
        let mut ch_h = canonicalize_and_verify(parse_hand_auto(tmpl_h_raw).unwrap(), 10, 1).unwrap();
        enrich_hand(&mut ch_h);
        let mut ch_r = canonicalize_and_verify(parse_hand_auto(tmpl_r_raw).unwrap(), 10, 1).unwrap();
        enrich_hand(&mut ch_r);
        let mut batch_h = Vec::with_capacity(5_001);
        let mut batch_r = Vec::with_capacity(5_001);
        for i in 0..5_001usize {
            let dk = 920_000 + i as u64;
            let mut a = ch_h.clone();
            a.hand_rec.dedup_key = dk;
            a.room_hand_id = dk.to_string();
            batch_h.push(a);
            let mut b = ch_r.clone();
            b.hand_rec.dedup_key = dk;
            b.room_hand_id = dk.to_string();
            batch_r.push(b);
        }
        let mut db = db_arc.write().unwrap();
        db.ingest_hands("fill_h.txt", batch_h, vec![]).unwrap();
        db.ingest_hands("fill_r.txt", batch_r, vec![]).unwrap();
    }
    // Close active DB via sibling DB, strip ev_overlay.log & rebuild summary with EV=20.0 via public Database API,
    // then mark ev_overlay_backfill_pending=true (> 5,000 overlays keeps it deferred on open!).
    let sibling_p = dir.join("sib.pddb");
    ingest_raws(&sibling_p, &state, "sib.txt", &[&sample_ps_cash(910009, "Sib", "SA", "SB", "2.50")]);
    let _ = fs::remove_file(db_path.join("ev_overlay.log"));
    let mut mf: serde_json::Value =
        serde_json::from_slice(&fs::read(db_path.join("manifest.json")).unwrap()).unwrap();
    if let Some(obj) = mf.as_object_mut() {
        obj.insert("ev_overlay_committed_count".into(), json!(0));
        obj.insert("ev_overlay_backfill_pending".into(), json!(false));
    }
    fs::write(db_path.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
    {
        let mut raw_db = pd_storage::Database::open_or_create(&db_path).unwrap();
        raw_db.rebuild_player_summary().unwrap();
        let sum_pre = raw_db.get_player_summary(hero_pid).unwrap().unwrap();
        assert!((sum_pre.ev_bb_sum - 20.0).abs() < 0.002);
    }
    let mut mf2: serde_json::Value =
        serde_json::from_slice(&fs::read(db_path.join("manifest.json")).unwrap()).unwrap();
    if let Some(obj) = mf2.as_object_mut() {
        obj.insert("ev_overlay_committed_count".into(), json!(0));
        obj.insert("ev_overlay_backfill_pending".into(), json!(true));
    }
    fs::write(db_path.join("manifest.json"), serde_json::to_vec_pretty(&mf2).unwrap()).unwrap();
    let _ = state.open_or_create_db(&db_path, false, true).unwrap();
    let client = Client::new();
    let dbs: Value = client
        .get(format!("{base}/api/databases"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let active_entry = dbs["databases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["is_active"] == true)
        .unwrap();
    assert_eq!(active_entry["summary_dirty"].as_bool(), Some(false));
    assert_eq!(active_entry["ev_overlay_backfill_pending"].as_bool(), Some(true));

    // R12-P2-03: While ev_overlay_backfill_pending=true, keep O(1) hands/vpip/pfr/net_bb/bb_per_100
    // on /api/players, withhold stale ev_bb/ev_bb_per_100 with ev_backfill_pending=true, and skip
    // stale summary fast path on POST /api/stats/by-player when EV_BB_PER_100 is requested.
    let pl_pending: Value = client
        .get(format!("{base}/api/players?sort=hands&limit=10"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let hero_row = pl_pending["players"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["player_id"].as_u64() == Some(hero_pid))
        .unwrap();
    assert_eq!(hero_row["ev_backfill_pending"].as_bool(), Some(true));
    assert!(hero_row["ev_bb"].is_null());
    assert!(hero_row["ev_bb_per_100"].is_null());
    assert_eq!(hero_row["hands"].as_u64(), Some(1));
    assert!(hero_row["vpip_pct"].is_f64());
    assert!(hero_row["net_bb"].is_f64());
    assert!(hero_row["bb_per_100"].is_f64());

    let fill_a_row = pl_pending["players"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"].as_str() == Some("FillA"))
        .unwrap();
    assert_eq!(fill_a_row["hands"].as_u64(), Some(5_001));
    assert_eq!(fill_a_row["ev_backfill_pending"].as_bool(), Some(true));
    assert!(fill_a_row["ev_bb"].is_null());
    assert!(fill_a_row["ev_bb_per_100"].is_null());
    assert!(fill_a_row["bb_per_100"].is_f64());

    let pl_by_id: Value = client
        .get(format!("{base}/api/players?player_id={hero_pid}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let hero_id_row = &pl_by_id["players"][0];
    assert_eq!(hero_id_row["ev_backfill_pending"].as_bool(), Some(true));
    assert!(hero_id_row["ev_bb"].is_null());
    assert!(hero_id_row["ev_bb_per_100"].is_null());
    assert!(hero_id_row["bb_per_100"].is_f64());

    state
        .global_config
        .lock()
        .unwrap()
        .upsert_custom_stat(
            "CUST_EV_NODE",
            "Custom EV Node",
            "EV",
            &json!({ "kind": "expression", "expression": { "formula": "EVFromNodeBB(VPIP)" } }).to_string(),
        )
        .unwrap();
    let ev_popup_res: Value = client
        .post(format!("{base}/api/popups/add-stat"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "new_popup_name": "R14PendingEvPopup",
            "new_page_title": "Main",
            "stat_id": "EV_BB_PER_100"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ev_popup_id = ev_popup_res["popup_id"].as_i64().unwrap();
    let vpip_popup_res: Value = client
        .post(format!("{base}/api/popups/add-stat"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "new_popup_name": "R14PendingCustomEvPopup",
            "new_page_title": "Main",
            "stat_id": "CUST_EV_NODE"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let cust_ev_popup_id = vpip_popup_res["popup_id"].as_i64().unwrap();

    let sbp_pending: Value = client
        .post(format!("{base}/api/stats/by-player"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "stat_ids": ["HANDS", "BB_PER_100", "EV_BB_PER_100", "EV_BB_PER_100_NO_WALK", "CUST_EV_NODE"],
            "player_ids": [hero_pid],
            "min_hands": 1,
            "limit": 10
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sbp_pending["ev_backfill_pending"].as_bool(), Some(true));
    let sbp_row = sbp_pending["players"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["player_id"].as_u64() == Some(hero_pid))
        .unwrap();
    assert_eq!(sbp_row["stats"]["HANDS"]["value"].as_f64(), Some(1.0));
    assert!(sbp_row["stats"]["HANDS"]["ev_from_node_bb_total"].is_null());
    assert!(sbp_row["stats"]["BB_PER_100"]["value"].is_f64());
    assert!(sbp_row["stats"]["BB_PER_100"]["ev_from_node_bb_total"].is_null());
    for ev_sid in ["EV_BB_PER_100", "EV_BB_PER_100_NO_WALK", "CUST_EV_NODE"] {
        assert!(
            sbp_row["stats"][ev_sid]["value"].is_null(),
            "R14 pending {ev_sid} must withhold stale value: {sbp_row}"
        );
        assert!(
            sbp_row["stats"][ev_sid]["ev_from_node_bb_total"].is_null(),
            "R14 pending {ev_sid} must withhold ev_from_node_bb_total: {sbp_row}"
        );
    }

    // Verify /api/players/graph (both player non-streaming and pool streaming) withholds EV series while pending.
    for subj_json in [
        json!({ "kind": "player", "player_id": hero_pid }),
        json!({ "kind": "all" }),
    ] {
        let gp: Value = client
            .post(format!("{base}/api/players/graph"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": subj_json, "max_points": 500 }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(gp["ev_backfill_pending"].as_bool(), Some(true), "graph pending: {gp}");
        assert!(gp["net_bb"].is_f64());
        for fld in ["ev_bb", "ev_cash", "ev_chips", "ev_bb_per_100", "ev_chips_per_100", "cev_per_game"] {
            assert!(gp[fld].is_null(), "graph {fld} must be null while pending: {gp}");
        }
        let pts = gp["points"].as_array().unwrap();
        assert!(!pts.is_empty());
        for pt in pts {
            assert!(pt["ev_bb"].is_null(), "point ev_bb must be null while pending: {pt}");
            assert!(pt["ev_cash"].is_null(), "point ev_cash must be null while pending: {pt}");
            assert!(pt["ev_chips"].is_null(), "point ev_chips must be null while pending: {pt}");
        }
    }

    // Verify /api/stats/preview and /api/popups/{id}/evaluate redact EV while pending.
    let prev_pend: Value = client
        .post(format!("{base}/api/stats/preview"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "subject": { "kind": "player", "player_id": hero_pid },
            "mode": "expression",
            "expression": { "formula": "EVFromNodeBB(VPIP)" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prev_pend["stat"]["ev_pending"].as_bool(), Some(true), "{prev_pend}");
    assert!(prev_pend["stat"]["value"].is_null(), "{prev_pend}");
    assert!(prev_pend["stat"]["ev_net_bb_total"].is_null(), "{prev_pend}");
    assert!(prev_pend["stat"]["ev_from_node_bb_total"].is_null(), "{prev_pend}");
    assert!(prev_pend["stat"]["ev_bb_per_100"].is_null(), "{prev_pend}");

    for (pid_ev, expected_sid) in [(ev_popup_id, "EV_BB_PER_100"), (cust_ev_popup_id, "CUST_EV_NODE")] {
        let pe: Value = client
            .post(format!("{base}/api/popups/{pid_ev}/evaluate"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(pe["ev_backfill_pending"].as_bool(), Some(true), "{pe}");
        let cell = pe["cells"]
            .as_object()
            .unwrap()
            .values()
            .find(|c| c["stat_id"].as_str() == Some(expected_sid))
            .unwrap();
        assert_eq!(cell["no_data"], true, "{cell}");
        assert_eq!(cell["display"], "--", "{cell}");
        assert!(cell["ev_net_bb_total"].is_null(), "{cell}");
        assert!(cell["ev_from_node_bb_total"].is_null(), "{cell}");
        assert!(cell["ev_bb_per_100"].is_null(), "{cell}");
    }

    // Verify GET /api/hands/1 retains O(1) populated live_stats for all seats even while ev_overlay_backfill_pending=true.
    let hand_res: Value = client
        .get(format!("{base}/api/hands/1"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let seats_arr = hand_res["seats"].as_array().unwrap();
    assert!(!seats_arr.is_empty());
    for seat in seats_arr {
        let h_cnt = seat["live_stats"]["hands"].as_u64().unwrap_or(0);
        assert!(
            h_cnt >= 1,
            "deferred ev_overlay_backfill_pending must not blank seat live_stats: {seat}"
        );
    }

    let cmp_start: Value = client
        .post(format!("{base}/api/compact/start"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job_id = cmp_start["job_id"].as_str().unwrap().to_string();
    let mut done_status = Value::Null;
    for _ in 0..100 {
        let st: Value = client
            .get(format!("{base}/api/compact/jobs/{job_id}"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if st["status"].as_str() != Some("running") {
            done_status = st;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
    assert_eq!(done_status["status"].as_str(), Some("done"), "compact job must finish cleanly: {done_status}");
    let sum = state
        .active_db()
        .unwrap()
        .1
        .read()
        .unwrap()
        .get_player_summary(hero_pid)
        .unwrap()
        .unwrap();
    assert!(
        (sum.ev_bb_sum - 19.0909).abs() < 0.002,
        "UI /api/compact/start must run EV backfill so player_summary.ev_bb_sum becomes ~19.0909, got {}",
        sum.ev_bb_sum
    );
    assert!(!state.active_db().unwrap().1.read().unwrap().has_ev_overlay_backfill_pending());

    let pl_clean: Value = client
        .get(format!("{base}/api/players?player_id={hero_pid}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let clean_row = &pl_clean["players"][0];
    assert_ne!(clean_row["ev_backfill_pending"].as_bool(), Some(true));
    assert!((clean_row["ev_bb"].as_f64().unwrap() - 19.0909).abs() < 0.01);
    assert!(clean_row["ev_bb_per_100"].is_f64());

    let sbp_clean: Value = client
        .post(format!("{base}/api/stats/by-player"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "stat_ids": ["HANDS", "BB_PER_100", "EV_BB_PER_100", "EV_BB_PER_100_NO_WALK", "CUST_EV_NODE"],
            "player_ids": [hero_pid],
            "min_hands": 1,
            "limit": 10
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(sbp_clean["ev_backfill_pending"].as_bool(), Some(true));
    let sbp_clean_row = sbp_clean["players"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["player_id"].as_u64() == Some(hero_pid))
        .unwrap();
    for ev_sid in ["EV_BB_PER_100", "EV_BB_PER_100_NO_WALK", "CUST_EV_NODE"] {
        assert!(
            sbp_clean_row["stats"][ev_sid]["value"].is_f64(),
            "post-compact {ev_sid} must expose numeric value: {sbp_clean_row}"
        );
    }
    let sbp_clean_ev_tot = sbp_clean_row["stats"]["EV_BB_PER_100"]["ev_from_node_bb_total"]
        .as_f64()
        .unwrap();
    assert!(
        (sbp_clean_ev_tot - 19.0909).abs() < 0.01,
        "post-compact /api/stats/by-player must expose backfilled EV (~19.0909), got {sbp_clean_ev_tot}"
    );

    // Post-compact graph, preview, and popups restore exact ~19.0909 EV.
    for subj_json in [
        json!({ "kind": "player", "player_id": hero_pid }),
        json!({ "kind": "all" }),
    ] {
        let gc: Value = client
            .post(format!("{base}/api/players/graph"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": subj_json, "max_points": 500 }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_ne!(gc["ev_backfill_pending"].as_bool(), Some(true), "{gc}");
        assert!(gc["ev_bb"].is_f64(), "{gc}");
        assert!(gc["ev_cash"].is_f64(), "{gc}");
        assert!(gc["ev_bb_per_100"].is_f64(), "{gc}");
    }
    let gp_player: Value = client
        .post(format!("{base}/api/players/graph"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid }, "max_points": 500 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!((gp_player["ev_bb"].as_f64().unwrap() - 19.0909).abs() < 0.02);

    let prev_clean: Value = client
        .post(format!("{base}/api/stats/preview"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "subject": { "kind": "player", "player_id": hero_pid },
            "mode": "expression",
            "expression": { "formula": "EVFromNodeBB(VPIP)" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(prev_clean["stat"].get("ev_pending").is_none(), "{prev_clean}");
    assert!((prev_clean["stat"]["value"].as_f64().unwrap() - 19.0909).abs() < 0.02);

    let pe_clean: Value = client
        .post(format!("{base}/api/popups/{ev_popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(pe_clean["ev_backfill_pending"].as_bool(), Some(true), "{pe_clean}");
    let clean_cell = pe_clean["cells"]
        .as_object()
        .unwrap()
        .values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap();
    assert!((clean_cell["ev_net_bb_total"].as_f64().unwrap() - 19.0909).abs() < 0.02);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r5_p1_02_compact_cancel_invalidates_popup_cache_and_new_p1_02_dirty_list_players() {
    let tok = "tok_r5_p1_02";
    let (state, dir, _guard) = new_state("r5_p1_02", tok);
    let db_path = dir.join("r5_p1_02.pddb");

    let hidden_ps = "\
PokerStars Hand #920001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC
Table 'R5Pop' 6-max Seat #1 is the button
Seat 1: HeroR5 ($20.00 in chips)
Seat 2: VillainR5 ($20.00 in chips)
HeroR5: posts small blind $0.50
VillainR5: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroR5 [Ah Ad]
HeroR5: calls $0.50
VillainR5: checks
*** FLOP *** [As 7d 2c]
VillainR5: checks
HeroR5: checks
*** TURN *** [As 7d 2c] [Ks]
VillainR5: bets $19.00 and is all-in
HeroR5: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
HeroR5: shows [Ah Ad] (three of a kind, Aces)
HeroR5 collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
    let full_ps = "\
PokerStars Hand #920001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:01 UTC
Table 'R5Pop' 6-max Seat #1 is the button
Seat 1: HeroR5 ($20.00 in chips)
Seat 2: VillainR5 ($20.00 in chips)
HeroR5: posts small blind $0.50
VillainR5: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroR5 [Ah Ad]
HeroR5: calls $0.50
VillainR5: checks
*** FLOP *** [As 7d 2c]
VillainR5: checks
HeroR5: checks
*** TURN *** [As 7d 2c] [Ks]
VillainR5: bets $19.00 and is all-in
HeroR5: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
HeroR5: shows [Ah Ad] (three of a kind, Aces)
VillainR5: shows [Kh Kd] (three of a kind, Kings)
HeroR5 collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
    ingest_raws(&db_path, &state, "u1.txt", &[hidden_ps]);
    ingest_raws(&db_path, &state, "u2.txt", &[full_ps]);
    let (hero_pid, villain_pid) = {
        let (_, db_arc) = state.active_db().unwrap();
        let g = db_arc.read().unwrap();
        (
            g.resolve_player_id(Room::PokerStars, "HeroR5").unwrap().unwrap(),
            g.resolve_player_id(Room::PokerStars, "VillainR5").unwrap().unwrap(),
        )
    };

    // Seed 70 multi-segment chunks totaling 5,040 revealed hands (`> SYNC_EV_BACKFILL_MAX_OVERLAYS`)
    // so /api/compact/start repacking spans dozens of segments cleanly cancellable after backfill.
    {
        let (_, db_arc) = state.active_db().unwrap();
        let tmpl_h_raw = "\
PokerStars Hand #920500: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'R5Fill' 6-max Seat #1 is the button
Seat 1: FillR5A ($100.00 in chips)
Seat 2: FillR5B ($100.00 in chips)
FillR5A: posts small blind $0.50
FillR5B: posts big blind $1.00
*** HOLE CARDS ***
Dealt to FillR5A [As Ks]
FillR5A: raises $1.50 to $2.00
FillR5B: folds
Uncalled bet ($1.00) returned to FillR5A
FillR5A collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
        let tmpl_r_raw = "\
PokerStars Hand #920500: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'R5Fill' 6-max Seat #1 is the button
Seat 1: FillR5A ($100.00 in chips)
Seat 2: FillR5B ($100.00 in chips)
FillR5A: posts small blind $0.50
FillR5B: posts big blind $1.00
*** HOLE CARDS ***
Dealt to FillR5A [As Ks]
FillR5A: raises $1.50 to $2.00
FillR5B: folds
Uncalled bet ($1.00) returned to FillR5A
FillR5A collected $2.00 from pot
*** SHOW DOWN ***
FillR5B: shows [7c 7d]
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
        let mut ch_h = canonicalize_and_verify(parse_hand_auto(tmpl_h_raw).unwrap(), 10, 1).unwrap();
        enrich_hand(&mut ch_h);
        let mut ch_r = canonicalize_and_verify(parse_hand_auto(tmpl_r_raw).unwrap(), 10, 1).unwrap();
        enrich_hand(&mut ch_r);
        let mut db = db_arc.write().unwrap();
        for seg_idx in 0..70usize {
            let mut batch_h = Vec::with_capacity(72);
            let mut batch_r = Vec::with_capacity(72);
            for j in 0..72usize {
                let dk = 930_000 + (seg_idx * 72 + j) as u64;
                let mut a = ch_h.clone();
                a.hand_rec.dedup_key = dk;
                a.room_hand_id = dk.to_string();
                batch_h.push(a);
                let mut b = ch_r.clone();
                b.hand_rec.dedup_key = dk;
                b.room_hand_id = dk.to_string();
                batch_r.push(b);
            }
            db.ingest_hands(&format!("fh_{seg_idx}.txt"), batch_h, vec![]).unwrap();
            db.ingest_hands(&format!("fr_{seg_idx}.txt"), batch_r, vec![]).unwrap();
        }
    }

    // Close DB cleanly, reset BOTH HeroR5 (+20.0) & VillainR5 (-20.0) pre-backfill SQLite EVs,
    // strip ev_overlay.log, delete ev_overlay_committed_for_gen & mark ev_overlay_backfill_pending=true.
    let sibling_p = dir.join("sib_r5.pddb");
    ingest_raws(&sibling_p, &state, "sib.txt", &[&sample_ps_cash(920009, "SibR5", "SA", "SB", "2.50")]);
    {
        let mut meta = pd_storage::MetaStore::open_or_create(&db_path.join("meta.sqlite"), false).unwrap();
        let cur_h = meta.get_player_summary(hero_pid).unwrap().unwrap();
        let cur_v = meta.get_player_summary(villain_pid).unwrap().unwrap();
        let mut dh = pd_storage::PlayerSummaryDelta::default();
        dh.ev_bb_sum = 20.0 - cur_h.ev_bb_sum;
        let mut dv = pd_storage::PlayerSummaryDelta::default();
        dv.ev_bb_sum = -20.0 - cur_v.ev_bb_sum;
        meta.apply_player_summary_deltas(&[(hero_pid, dh), (villain_pid, dv)]).unwrap();
        meta.set_db_setting("ev_overlay_committed_for_gen", "0:0").unwrap();
    }
    let _ = fs::remove_file(db_path.join("ev_overlay.log"));
    let mut mf: serde_json::Value =
        serde_json::from_slice(&fs::read(db_path.join("manifest.json")).unwrap()).unwrap();
    if let Some(obj) = mf.as_object_mut() {
        obj.insert("ev_overlay_committed_count".into(), json!(0));
        obj.insert("ev_overlay_backfill_pending".into(), json!(true));
    }
    fs::write(db_path.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
    let _ = state.open_or_create_db(&db_path, false, true).unwrap();

    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // Warm popup cache BEFORE backfill (obsolete ~20.0 bb total EV).
    let add_pop: Value = client
        .post(format!("{base}/api/popups/add-stat"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "new_popup_name": "R5CachePopup",
            "new_page_title": "Main",
            "stat_id": "EV_BB_PER_100"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let popup_id = add_pop["popup_id"].as_i64().unwrap();
    let pre_eval: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pre_eval["ev_backfill_pending"], true, "{pre_eval}");
    let pre_cell = pre_eval["cells"]
        .as_object()
        .unwrap()
        .values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap();
    assert!(pre_cell["value"].is_null(), "{pre_cell}");
    assert!(pre_cell["ev_net_bb_total"].is_null(), "{pre_cell}");
    assert!(state.popup_eval_cache.lock().unwrap().len() >= 1);

    // Start compaction and cancel immediately after backfill enters repacking.
    let cmp_start: Value = client
        .post(format!("{base}/api/compact/start"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job_id = cmp_start["job_id"].as_str().unwrap().to_string();
    let mut sent_cancel = false;
    let mut final_st = Value::Null;
    for _ in 0..2_000 {
        let st: Value = client
            .get(format!("{base}/api/compact/jobs/{job_id}"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let phase = st["phase"].as_str().unwrap_or("");
        let status = st["status"].as_str().unwrap_or("");
        if !sent_cancel && status == "running" && phase == "repacking" {
            let _ = client
                .post(format!("{base}/api/compact/jobs/{job_id}/cancel"))
                .header("X-H2N5-Token", tok)
                .send()
                .await
                .unwrap();
            sent_cancel = true;
        }
        if status != "running" {
            final_st = st;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(final_st["status"].as_str(), Some("cancelled"), "expected cancellation during repacking: {final_st}");
    assert!(!state.active_db().unwrap().1.read().unwrap().has_ev_overlay_backfill_pending());

    // Popup cache MUST have been invalidated right after EV backfill so evaluate sees ~19.0909 bb immediately!
    let post_eval: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let post_ev_total = post_eval["cells"]
        .as_object()
        .unwrap()
        .values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap()["ev_net_bb_total"]
        .as_f64()
        .unwrap();
    assert!(
        (post_ev_total - 19.0909).abs() < 0.05,
        "P1-02 popup cache after cancelled compaction must reflect backfilled ~19.0909 (not stale 20.0), got {post_ev_total}"
    );

    // R5-P2-01: Assert clean SQLite summary via GET /api/players reflects BOTH Hero (+19.0909)
    // and Villain (-19.0909) + zero-sum BEFORE forcing dirty fallback.
    assert!(!state.active_db().unwrap().1.read().unwrap().is_summary_dirty());
    let clean_pl: Value = client
        .get(format!("{base}/api/players?limit=50&offset=0&sort=hands"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let clean_h = clean_pl["players"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["player_id"].as_u64() == Some(hero_pid))
        .unwrap()["ev_bb"]
        .as_f64()
        .unwrap();
    let clean_v = clean_pl["players"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["player_id"].as_u64() == Some(villain_pid))
        .unwrap()["ev_bb"]
        .as_f64()
        .unwrap();
    assert!((clean_h - 19.0909).abs() < 0.05, "expected clean SQLite Hero EV ~19.0909, got {clean_h}");
    assert!((clean_v + 19.0909).abs() < 0.05, "expected clean SQLite Villain EV ~-19.0909, got {clean_v}");
    assert!((clean_h + clean_v).abs() < 0.002);

    // NEW-P1-02: Mark summary structurally dirty and verify GET /api/players scan fallback applies EV overlays (~19.0909 bb).
    state
        .active_db()
        .unwrap()
        .1
        .write()
        .unwrap()
        .debug_force_summary_dirty_delta(hero_pid, 0)
        .unwrap();
    assert!(state.active_db().unwrap().1.read().unwrap().is_summary_dirty());
    let pl_res: Value = client
        .get(format!("{base}/api/players?limit=50&offset=0&sort=hands"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let hero_row = pl_res["players"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["player_id"].as_u64() == Some(hero_pid))
        .unwrap();
    let list_ev_bb = hero_row["ev_bb"].as_f64().unwrap();
    assert!(
        (list_ev_bb - 19.0909).abs() < 0.05,
        "NEW-P1-02 dirty GET /api/players fallback must apply EV overlays (~19.0909), got {list_ev_bb}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r6_p1_03_post_commit_manifest_error_invalidates_popup_cache() {
    let tok = "tok_r6_p103";
    let (state, dir, _tmp) = new_state("r6_p103", tok);
    let db_path = dir.join("p103_main.pddb");

    let hidden_ps = "\
PokerStars Hand #925001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC
Table 'R6Cache' 6-max Seat #1 is the button
Seat 1: HeroR6 ($20.00 in chips)
Seat 2: VillainR6 ($20.00 in chips)
HeroR6: posts small blind $0.50
VillainR6: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroR6 [Ah Ad]
HeroR6: calls $0.50
VillainR6: checks
*** FLOP *** [As 7d 2c]
VillainR6: checks
HeroR6: checks
*** TURN *** [As 7d 2c] [Ks]
VillainR6: bets $19.00 and is all-in
HeroR6: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
HeroR6: shows [Ah Ad] (three of a kind, Aces)
VillainR6: mucks hand
HeroR6 collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
    let full_ps = "\
PokerStars Hand #925001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC
Table 'R6Cache' 6-max Seat #1 is the button
Seat 1: HeroR6 ($20.00 in chips)
Seat 2: VillainR6 ($20.00 in chips)
HeroR6: posts small blind $0.50
VillainR6: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroR6 [Ah Ad]
HeroR6: calls $0.50
VillainR6: checks
*** FLOP *** [As 7d 2c]
VillainR6: checks
HeroR6: checks
*** TURN *** [As 7d 2c] [Ks]
VillainR6: bets $19.00 and is all-in
HeroR6: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
HeroR6: shows [Ah Ad] (three of a kind, Aces)
VillainR6: shows [Kh Kd] (three of a kind, Kings)
HeroR6 collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
    ingest_raws(&db_path, &state, "u1.txt", &[hidden_ps]);
    ingest_raws(&db_path, &state, "u2.txt", &[full_ps]);
    let (hero_pid, villain_pid) = {
        let (_, db_arc) = state.active_db().unwrap();
        let g = db_arc.read().unwrap();
        (
            g.resolve_player_id(Room::PokerStars, "HeroR6").unwrap().unwrap(),
            g.resolve_player_id(Room::PokerStars, "VillainR6").unwrap().unwrap(),
        )
    };

    // Seed > 5,000 filler overlays so RW reopen leaves ev_overlay_backfill_pending=true.
    {
        let tmpl_h_raw = "\
PokerStars Hand #925500: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'R6Fill' 6-max Seat #1 is the button
Seat 1: FillR6A ($100.00 in chips)
Seat 2: FillR6B ($100.00 in chips)
FillR6A: posts small blind $0.50
FillR6B: posts big blind $1.00
*** HOLE CARDS ***
Dealt to FillR6A [As Ks]
FillR6A: raises $1.50 to $2.00
FillR6B: folds
Uncalled bet ($1.00) returned to FillR6A
FillR6A collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
        let tmpl_r_raw = "\
PokerStars Hand #925500: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'R6Fill' 6-max Seat #1 is the button
Seat 1: FillR6A ($100.00 in chips)
Seat 2: FillR6B ($100.00 in chips)
FillR6A: posts small blind $0.50
FillR6B: posts big blind $1.00
*** HOLE CARDS ***
Dealt to FillR6A [As Ks]
FillR6A: raises $1.50 to $2.00
FillR6B: folds
Uncalled bet ($1.00) returned to FillR6A
FillR6A collected $2.00 from pot
*** SHOW DOWN ***
FillR6B: shows [7c 7d]
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
        let mut ch_h = canonicalize_and_verify(parse_hand_auto(tmpl_h_raw).unwrap(), 10, 1).unwrap();
        enrich_hand(&mut ch_h);
        let mut ch_r = canonicalize_and_verify(parse_hand_auto(tmpl_r_raw).unwrap(), 10, 1).unwrap();
        enrich_hand(&mut ch_r);
        let (_, db_arc) = state.active_db().unwrap();
        let mut db = db_arc.write().unwrap();
        let mut batch_h = Vec::with_capacity(5_040);
        let mut batch_r = Vec::with_capacity(5_040);
        for j in 0..5_040usize {
            let dk = 940_000 + j as u64;
            let mut a = ch_h.clone();
            a.hand_rec.dedup_key = dk;
            a.room_hand_id = dk.to_string();
            batch_h.push(a);
            let mut b = ch_r.clone();
            b.hand_rec.dedup_key = dk;
            b.room_hand_id = dk.to_string();
            batch_r.push(b);
        }
        db.ingest_hands("fh.txt", batch_h, vec![]).unwrap();
        db.ingest_hands("fr.txt", batch_r, vec![]).unwrap();
    }

    let sibling_p = dir.join("sib_r6.pddb");
    ingest_raws(&sibling_p, &state, "sib.txt", &[&sample_ps_cash(925009, "SibR6", "SA", "SB", "2.50")]);
    {
        let mut meta = pd_storage::MetaStore::open_or_create(&db_path.join("meta.sqlite"), false).unwrap();
        let cur_h = meta.get_player_summary(hero_pid).unwrap().unwrap();
        let cur_v = meta.get_player_summary(villain_pid).unwrap().unwrap();
        let mut dh = pd_storage::PlayerSummaryDelta::default();
        dh.ev_bb_sum = 20.0 - cur_h.ev_bb_sum;
        let mut dv = pd_storage::PlayerSummaryDelta::default();
        dv.ev_bb_sum = -20.0 - cur_v.ev_bb_sum;
        meta.apply_player_summary_deltas(&[(hero_pid, dh), (villain_pid, dv)]).unwrap();
        meta.set_db_setting("ev_overlay_committed_for_gen", "0:0").unwrap();
    }
    let _ = fs::remove_file(db_path.join("ev_overlay.log"));
    let mut mf: serde_json::Value =
        serde_json::from_slice(&fs::read(db_path.join("manifest.json")).unwrap()).unwrap();
    if let Some(obj) = mf.as_object_mut() {
        obj.insert("ev_overlay_committed_count".into(), json!(0));
        obj.insert("ev_overlay_backfill_pending".into(), json!(true));
    }
    fs::write(db_path.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
    let _ = state.open_or_create_db(&db_path, false, true).unwrap();

    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // Warm popup cache BEFORE post-commit backfill failure (~20.0 bb).
    let add_pop: Value = client
        .post(format!("{base}/api/popups/add-stat"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "new_popup_name": "R6CachePopup",
            "new_page_title": "Main",
            "stat_id": "EV_BB_PER_100"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let popup_id = add_pop["popup_id"].as_i64().unwrap();
    let pre_eval: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pre_eval["ev_backfill_pending"], true, "{pre_eval}");
    let pre_cell = pre_eval["cells"]
        .as_object()
        .unwrap()
        .values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap();
    assert!(pre_cell["value"].is_null(), "{pre_cell}");
    assert!(pre_cell["ev_net_bb_total"].is_null(), "{pre_cell}");
    assert!(state.popup_eval_cache.lock().unwrap().len() >= 1);

    // 1. Trigger post-commit failure in `start_compact_job` by blocking `manifest.json.tmp` with a dir:
    //    `commit_ev_overlays_append` commits EV log + SQLite count, then `write_manifest_snapshot` fails!
    let blocker = db_path.join("manifest.json.tmp");
    fs::create_dir_all(&blocker).unwrap();
    let cmp_start: Value = client
        .post(format!("{base}/api/compact/start"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job_id = cmp_start["job_id"].as_str().unwrap().to_string();
    let mut final_st = Value::Null;
    for _ in 0..2_000 {
        let st: Value = client
            .get(format!("{base}/api/compact/jobs/{job_id}"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if st["status"].as_str() != Some("running") {
            final_st = st;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert_eq!(final_st["status"].as_str(), Some("error"), "blocked manifest.json.tmp must error job: {final_st}");

    // Even WHILE manifest write failed after EV commit, popup cache MUST have been invalidated and SQLite committed!
    assert_eq!(
        state.popup_eval_cache.lock().unwrap().len(),
        0,
        "R5-P1-03 post-commit backfill manifest error must immediately invalidate popup cache"
    );
    let sum_err = state
        .active_db()
        .unwrap()
        .1
        .read()
        .unwrap()
        .get_player_summary(hero_pid)
        .unwrap()
        .unwrap();
    assert!(
        (sum_err.ev_bb_sum - 19.0909).abs() < 0.05,
        "R5-P1-03 backfill must have committed ~19.0909 to SQLite before manifest write failure, got {}",
        sum_err.ev_bb_sum
    );
    let post_err_eval: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(post_err_eval["ev_backfill_pending"], true, "{post_err_eval}");
    let post_err_cell = post_err_eval["cells"]
        .as_object()
        .unwrap()
        .values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap();
    assert!(post_err_cell["ev_net_bb_total"].is_null(), "{post_err_cell}");
    assert_eq!(state.popup_eval_cache.lock().unwrap().len(), 1);

    // 2. Same post-commit manifest failure during `/api/uploads/2/rollback` (`u2` revealed VillainR6 cards):
    //    SQLite tombstone + replacement EV log commit, then `write_manifest_snapshot` fails (`500`),
    //    yet popup cache MUST invalidate immediately and revert HeroR6 EV to ~20.0 bb!
    let db_uuid = state.active_db().unwrap().1.read().unwrap().db_uuid().to_string();
    let mf_gen = state.active_db().unwrap().1.read().unwrap().manifest_generation();
    let rb_resp = client
        .post(format!("{base}/api/uploads/2/rollback"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "expected_db_uuid": db_uuid,
            "expected_generation": mf_gen
        }))
        .send()
        .await
        .unwrap();
    assert!(
        !rb_resp.status().is_success(),
        "rollback with blocked manifest.json.tmp must fail HTTP status"
    );
    assert_eq!(
        state.popup_eval_cache.lock().unwrap().len(),
        0,
        "R5-P1-03 post-commit rollback manifest error must immediately invalidate popup cache"
    );
    let sum_rb = state
        .active_db()
        .unwrap()
        .1
        .read()
        .unwrap()
        .get_player_summary(hero_pid)
        .unwrap()
        .unwrap();
    assert!(
        (sum_rb.ev_bb_sum - 20.0).abs() < 0.05,
        "R5-P1-03 rollback must have reverted SQLite EV to ~20.0 before manifest write failure, got {}",
        sum_rb.ev_bb_sum
    );
    let _ = fs::remove_dir_all(&blocker);
    let clean_cmp = client
        .post(format!("{base}/api/compact"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert!(clean_cmp.status().is_success());
    let post_rb_eval: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let post_rb_ev = post_rb_eval["cells"].as_object().unwrap().values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap()["ev_net_bb_total"].as_f64().unwrap();
    assert!(
        (post_rb_ev - 20.0).abs() < 0.05,
        "R5-P1-03 post-commit rollback manifest error must STILL invalidate popup cache (~20.0), got {post_rb_ev}"
    );

    // 3. R6-P1-05: Synchronous `POST /api/compact` post-commit failure (both post-backfill manifest error
    //    AND Windows post-commit segment dir deletion error) MUST invalidate popup cache immediately!
    let sync_db_p = dir.join("p105_sync_compact.pddb");
    ingest_raws(&sync_db_p, &state, "u1.txt", &[hidden_ps]);
    ingest_raws(&sync_db_p, &state, "u2.txt", &[full_ps]);
    let (hero_s, vil_s) = {
        let (_, db_arc) = state.active_db().unwrap();
        let g = db_arc.read().unwrap();
        (
            g.resolve_player_id(Room::PokerStars, "HeroR6").unwrap().unwrap(),
            g.resolve_player_id(Room::PokerStars, "VillainR6").unwrap().unwrap(),
        )
    };
    {
        let mut ch_h = canonicalize_and_verify(
            parse_hand_auto(
                "PokerStars Hand #925600: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC\n\
                 Table 'R7Fill' 6-max Seat #1 is the button\n\
                 Seat 1: FillR7A ($100.00 in chips)\n\
                 Seat 2: FillR7B ($100.00 in chips)\n\
                 FillR7A: posts small blind $0.50\n\
                 FillR7B: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to FillR7A [As Ks]\n\
                 FillR7A: raises $1.50 to $2.00\n\
                 FillR7B: folds\n\
                 Uncalled bet ($1.00) returned to FillR7A\n\
                 FillR7A collected $2.00 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $2.00 | Rake $0\n",
            )
            .unwrap(),
            10,
            1,
        )
        .unwrap();
        enrich_hand(&mut ch_h);
        let mut ch_r = canonicalize_and_verify(
            parse_hand_auto(
                "PokerStars Hand #925600: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC\n\
                 Table 'R7Fill' 6-max Seat #1 is the button\n\
                 Seat 1: FillR7A ($100.00 in chips)\n\
                 Seat 2: FillR7B ($100.00 in chips)\n\
                 FillR7A: posts small blind $0.50\n\
                 FillR7B: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to FillR7A [As Ks]\n\
                 FillR7A: raises $1.50 to $2.00\n\
                 FillR7B: folds\n\
                 Uncalled bet ($1.00) returned to FillR7A\n\
                 FillR7A collected $2.00 from pot\n\
                 *** SHOW DOWN ***\n\
                 FillR7B: shows [7c 7d]\n\
                 *** SUMMARY ***\n\
                 Total pot $2.00 | Rake $0\n",
            )
            .unwrap(),
            10,
            1,
        )
        .unwrap();
        enrich_hand(&mut ch_r);
        let (_, db_arc) = state.active_db().unwrap();
        let mut db = db_arc.write().unwrap();
        let mut batch_h = Vec::with_capacity(5_040);
        let mut batch_r = Vec::with_capacity(5_040);
        for j in 0..5_040usize {
            let dk = 945_000 + j as u64;
            let mut a = ch_h.clone();
            a.hand_rec.dedup_key = dk;
            a.room_hand_id = dk.to_string();
            batch_h.push(a);
            let mut b = ch_r.clone();
            b.hand_rec.dedup_key = dk;
            b.room_hand_id = dk.to_string();
            batch_r.push(b);
        }
        db.ingest_hands("fh.txt", batch_h, vec![]).unwrap();
        db.ingest_hands("fr.txt", batch_r, vec![]).unwrap();
    }
    // Switch active DB to sibling briefly so sync_db_p closes cleanly on disk, then reseed stale EV.
    let _ = state.open_or_create_db(&sibling_p, false, true).unwrap();
    {
        let mut meta = pd_storage::MetaStore::open_or_create(&sync_db_p.join("meta.sqlite"), false).unwrap();
        let cur_h = meta.get_player_summary(hero_s).unwrap().unwrap();
        let cur_v = meta.get_player_summary(vil_s).unwrap().unwrap();
        let mut dh = pd_storage::PlayerSummaryDelta::default();
        dh.ev_bb_sum = 20.0 - cur_h.ev_bb_sum;
        let mut dv = pd_storage::PlayerSummaryDelta::default();
        dv.ev_bb_sum = -20.0 - cur_v.ev_bb_sum;
        meta.apply_player_summary_deltas(&[(hero_s, dh), (vil_s, dv)]).unwrap();
        meta.set_db_setting("ev_overlay_committed_for_gen", "0:0").unwrap();
    }
    let _ = fs::remove_file(sync_db_p.join("ev_overlay.log"));
    let mut mf_sync: serde_json::Value =
        serde_json::from_slice(&fs::read(sync_db_p.join("manifest.json")).unwrap()).unwrap();
    if let Some(obj) = mf_sync.as_object_mut() {
        obj.insert("ev_overlay_committed_count".into(), json!(0));
        obj.insert("ev_overlay_backfill_pending".into(), json!(true));
    }
    fs::write(sync_db_p.join("manifest.json"), serde_json::to_vec_pretty(&mf_sync).unwrap()).unwrap();
    let _ = state.open_or_create_db(&sync_db_p, false, true).unwrap();
    state.popup_eval_cache.lock().unwrap().clear();

    let warm_sync: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_s } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(warm_sync["ev_backfill_pending"], true, "{warm_sync}");
    let warm_cell = warm_sync["cells"]
        .as_object()
        .unwrap()
        .values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap();
    assert!(warm_cell["value"].is_null(), "{warm_cell}");
    assert!(warm_cell["ev_net_bb_total"].is_null(), "{warm_cell}");
    assert!(state.popup_eval_cache.lock().unwrap().len() >= 1);

    let sync_blocker = sync_db_p.join("manifest.json.tmp");
    fs::create_dir_all(&sync_blocker).unwrap();
    let sync_err_resp = client
        .post(format!("{base}/api/compact"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert!(!sync_err_resp.status().is_success());
    let _ = fs::remove_dir_all(&sync_blocker);
    assert_eq!(
        state.popup_eval_cache.lock().unwrap().len(),
        0,
        "R6-P1-05 sync POST /api/compact post-commit error must invalidate popup cache directly"
    );
    let sum_sync = state
        .active_db()
        .unwrap()
        .1
        .read()
        .unwrap()
        .get_player_summary(hero_s)
        .unwrap()
        .unwrap();
    assert!(
        (sum_sync.ev_bb_sum - 19.0909).abs() < 0.05,
        "R6-P1-05 sync compact must commit ~19.0909 to SQLite before manifest failure, got {}",
        sum_sync.ev_bb_sum
    );

    let post_sync_err: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_s } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(post_sync_err["ev_backfill_pending"], true, "{post_sync_err}");
    let post_sync_cell = post_sync_err["cells"]
        .as_object()
        .unwrap()
        .values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap();
    assert!(post_sync_cell["ev_net_bb_total"].is_null(), "{post_sync_cell}");

    // Also verify post-commit segment dir cleanup failure in `POST /api/compact` invalidates cache after `commit_compaction`!
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        let sig_before_seg = state
            .get_cached_db_sig(&sync_db_p)
            .expect("R7-P2-04 cached db sig before");
        assert!(
            state.popup_eval_cache.lock().unwrap().len() >= 1,
            "R7-P2-04 popup_eval_cache must contain evaluated entry before cleanup error"
        );
        let old_seg_hands = sync_db_p.join("segments").join("seg_000001").join("hands.bin");
        let seg_lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3) // FILE_SHARE_READ | FILE_SHARE_WRITE (no DELETE)
            .open(&old_seg_hands)
            .unwrap();
        let sync_cmp_err = client
            .post(format!("{base}/api/compact"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap();
        drop(seg_lock);
        assert!(!sync_cmp_err.status().is_success());
        assert_eq!(state.active_db().unwrap().1.read().unwrap().segments().len(), 1);
        assert_eq!(
            state.popup_eval_cache.lock().unwrap().len(),
            0,
            "R7-P2-04 post-commit segment cleanup failure must invalidate popup_eval_cache immediately"
        );
        let sig_after_seg = state
            .get_cached_db_sig(&sync_db_p)
            .expect("R7-P2-04 cached db sig after");
        assert_ne!(
            sig_before_seg, sig_after_seg,
            "R7-P2-04 post-commit segment cleanup failure must update cached_db_sig immediately"
        );
        let post_seg_eval: Value = client
            .post(format!("{base}/api/popups/{popup_id}/evaluate"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": { "kind": "player", "player_id": hero_s } }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let post_seg_ev = post_seg_eval["cells"]
            .as_object()
            .unwrap()
            .values()
            .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
            .unwrap()["ev_net_bb_total"]
            .as_f64()
            .unwrap();
        assert!((post_seg_ev - 19.0909).abs() < 0.05);
        assert_eq!(state.popup_eval_cache.lock().unwrap().len(), 1);
    }

    // 4. R6-P1-09: `/api/compact/start` self-heals a live DB stuck with `compaction_dedup_pending = true`.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        let heal_db_p = dir.join("p109_srv_heal.pddb");
        ingest_raws(&heal_db_p, &state, "h1.txt", &[hidden_ps]);
        ingest_raws(&heal_db_p, &state, "h2.txt", &[full_ps]);
        {
            let (_, db_arc) = state.active_db().unwrap();
            let mut db = db_arc.write().unwrap();
            let lock_f = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(heal_db_p.join("dedup.idx"))
                .unwrap();
            let err = db.compact_segments();
            drop(lock_f);
            assert!(err.is_err());
            assert!(db.has_compaction_dedup_pending());
        }
        let heal_start: Value = client
            .post(format!("{base}/api/compact/start"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let heal_job_id = heal_start["job_id"].as_str().unwrap().to_string();
        let mut heal_st = Value::Null;
        for _ in 0..2_000 {
            let st: Value = client
                .get(format!("{base}/api/compact/jobs/{heal_job_id}"))
                .header("X-H2N5-Token", tok)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if st["status"].as_str() != Some("running") {
                heal_st = st;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert_eq!(heal_st["status"].as_str(), Some("done"), "pending compaction must self-heal: {heal_st}");
        assert!(!state.active_db().unwrap().1.read().unwrap().has_compaction_dedup_pending());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r8_p1_15_and_r8_p1_16_dirty_player_lookup_and_unbounded_list_fallback() {
    let tok = "tok_r8_p1_15_16";
    let (state, dir, _tmp) = new_state("r8_p1_15_16", tok);
    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // 1. R8-P1-15 (>50k player under dirty summary): never return stale SQLite summary or fabricated 0.0.
    {
        let db50_p = dir.join("big50k.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db50_p, true, true).unwrap();
        let tmpl = canonicalize_and_verify(
            parse_hand_auto(&sample_ps_cash(1, "Big50k", "BigPlayer50k", "Spar50k", "2.50")).unwrap(),
            1,
            1,
        )
        .unwrap();
        let mut batch = Vec::with_capacity(50_001);
        for i in 0..50_001u64 {
            let mut ch = tmpl.clone();
            let uid_key = 90_000_000 + i;
            ch.hand_rec.dedup_key = uid_key;
            ch.room_hand_id = uid_key.to_string();
            batch.push(ch);
        }
        let big_pid = {
            let mut db = db_arc.write().unwrap();
            db.ingest_hands("big50k.txt", batch, vec![]).unwrap();
            let pid = db
                .resolve_player_id(Room::PokerStars, "BigPlayer50k")
                .unwrap()
                .unwrap();
            db.debug_force_summary_dirty_delta(pid, -50_000).unwrap();
            assert!(db.is_summary_dirty());
            pid
        };

        let resp = client
            .get(format!("{base}/api/players?player_id={big_pid}"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["total"].as_u64(), Some(1));
        let row = &body["players"][0];
        assert_eq!(row["hands"].as_u64(), Some(50_001), "must preserve exact >50k CSR count");
        assert_eq!(row["stats_unavailable"].as_bool(), Some(true));
        assert_eq!(row["stats_status"].as_str(), Some("rebuilding"));
        for k in [
            "vpip_pct",
            "pfr_pct",
            "net_bb",
            "ev_bb",
            "bb_per_100",
            "ev_bb_per_100",
        ] {
            assert!(
                row[k].is_null(),
                "R8-P1-15 expected {k} to be null when >50k stats unavailable, got {}",
                row[k]
            );
        }
    }

    // 2. R8-P1-15 (<=50k player under dirty summary with EV overlay): computes live checked stats, not stale SQLite.
    let small_pid = {
        let small_p = dir.join("small_dirty_ev.pddb");
        let hidden_ps = "\
PokerStars Hand #935001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC
Table 'R8P115Small' 6-max Seat #1 is the button
Seat 1: SmallPlayerEv ($20.00 in chips)
Seat 2: VilSmallEv ($20.00 in chips)
SmallPlayerEv: posts small blind $0.50
VilSmallEv: posts big blind $1.00
*** HOLE CARDS ***
Dealt to SmallPlayerEv [Ah Ad]
SmallPlayerEv: calls $0.50
VilSmallEv: checks
*** FLOP *** [As 7d 2c]
VilSmallEv: checks
SmallPlayerEv: checks
*** TURN *** [As 7d 2c] [Ks]
VilSmallEv: bets $19.00 and is all-in
SmallPlayerEv: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
SmallPlayerEv: shows [Ah Ad] (three of a kind, Aces)
VilSmallEv: mucks hand
SmallPlayerEv collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
        let full_ps = "\
PokerStars Hand #935001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC
Table 'R8P115Small' 6-max Seat #1 is the button
Seat 1: SmallPlayerEv ($20.00 in chips)
Seat 2: VilSmallEv ($20.00 in chips)
SmallPlayerEv: posts small blind $0.50
VilSmallEv: posts big blind $1.00
*** HOLE CARDS ***
Dealt to SmallPlayerEv [Ah Ad]
SmallPlayerEv: calls $0.50
VilSmallEv: checks
*** FLOP *** [As 7d 2c]
VilSmallEv: checks
SmallPlayerEv: checks
*** TURN *** [As 7d 2c] [Ks]
VilSmallEv: bets $19.00 and is all-in
SmallPlayerEv: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
SmallPlayerEv: shows [Ah Ad] (three of a kind, Aces)
VilSmallEv: shows [Kh Kd] (three of a kind, Kings)
SmallPlayerEv collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
        ingest_raws(&small_p, &state, "u1.txt", &[hidden_ps]);
        ingest_raws(&small_p, &state, "u2.txt", &[full_ps]);
        let pid = {
            let (_p, db_arc) = state.active_db().unwrap();
            let mut db = db_arc.write().unwrap();
            let pid = db
                .resolve_player_id(Room::PokerStars, "SmallPlayerEv")
                .unwrap()
                .unwrap();
            db.debug_force_summary_dirty_delta(pid, 999).unwrap();
            pid
        };
        let body: Value = client
            .get(format!("{base}/api/players?player_id={pid}"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let row = &body["players"][0];
        assert_eq!(row["hands"].as_u64(), Some(1), "must recompute exact live hand count, not poisoned 1000");
        assert!(
            !row.get("stats_unavailable").and_then(Value::as_bool).unwrap_or(false),
            "<=50k player must not be stats_unavailable: {row}"
        );
        assert!(row.get("stats_status").is_none_or(Value::is_null));
        let ev_bb = row["ev_bb"].as_f64().unwrap();
        assert!((ev_bb - 19.0909).abs() < 0.05, "expected live EV overlay ~19.0909, got {ev_bb}");
        pid
    };
    let _ = small_pid;

    // 3. R8-P1-16 (>250,000 players under dirty summary): unbounded filtered listing keeps matching players & exact total.
    {
        let p250 = dir.join("over250k.pddb");
        {
            let _seed = pd_storage::Database::open_or_create(&p250).unwrap();
        }
        {
            let mut meta = MetaStore::open_or_create(&p250.join("meta.sqlite"), false).unwrap();
            let bulk: Vec<(u8, String)> = (1..=250_004usize)
                .map(|i| (Room::PokerStars as u8, format!("BulkSyn_{i:06}")))
                .collect();
            let inserted = meta.ensure_players_batch(&bulk).unwrap();
            assert_eq!(inserted.len(), 250_004);
        }
        ingest_raws(
            &p250,
            &state,
            "beyond250k.txt",
            &[&sample_ps_cash(935_100, "T250k", "Beyond250kHero", "Beyond250kVil", "2.50")],
        );
        let beyond_pid = {
            let (_p, db_arc) = state.active_db().unwrap();
            let mut db = db_arc.write().unwrap();
            let pid = db
                .resolve_player_id(Room::PokerStars, "Beyond250kHero")
                .unwrap()
                .unwrap();
            assert!(
                pid >= 250_005,
                "expected Beyond250kHero player_id >= 250005, got {pid}"
            );
            db.debug_force_summary_dirty_delta(pid, 100).unwrap();
            pid
        };

        let search_body: Value = client
            .get(format!("{base}/api/players?q=Beyond250kHero"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(search_body["total"].as_u64(), Some(1));
        assert_eq!(
            search_body["players"][0]["player_id"].as_u64(),
            Some(beyond_pid)
        );
        assert_eq!(search_body["players"][0]["hands"].as_u64(), Some(1));

        let top_body: Value = client
            .get(format!("{base}/api/players?limit=5&offset=0&sort=hands"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            top_body["total"].as_u64().unwrap_or(0) >= 250_006,
            "dirty fallback must include all >250k players in total, got {}",
            top_body["total"]
        );
        assert_eq!(top_body["players"][0]["name"].as_str(), Some("Beyond250kHero"));
        assert_eq!(top_body["players"][0]["hands"].as_u64(), Some(1));
    }

    // 4. R8-P1-15 & R8-P1-16: corrupt `events.zst` under dirty summary MUST fail loudly (5xx), never return zeroed 200 OK.
    {
        let p_corrupt = dir.join("corrupt_dirty.pddb");
        {
            let mut db = pd_storage::Database::open_or_create(&p_corrupt).unwrap();
            let h = canonicalize_and_verify(
                parse_hand_auto(&sample_ps_cash(935_200, "CorruptT", "CorruptHero", "CorruptVil", "2.50"))
                    .unwrap(),
                1,
                1,
            )
            .unwrap();
            db.ingest_hands("c.txt", vec![h], vec![]).unwrap();
        }
        fs::write(
            p_corrupt.join("segments").join("seg_000001").join("events.zst"),
            vec![0xFFu8; 32],
        )
        .unwrap();
        let (_p, db_arc) = state.open_or_create_db(&p_corrupt, true, true).unwrap();
        let corrupt_pid = {
            let mut db = db_arc.write().unwrap();
            let pid = db
                .resolve_player_id(Room::PokerStars, "CorruptHero")
                .unwrap()
                .unwrap();
            db.debug_force_summary_dirty_delta(pid, 50).unwrap();
            pid
        };

        let list_err = client
            .get(format!("{base}/api/players?limit=50&offset=0&sort=hands"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap();
        assert!(
            list_err.status().is_server_error(),
            "dirty list fallback on corrupt events must return 5xx, got {}",
            list_err.status()
        );

        let pt_err = client
            .get(format!("{base}/api/players?player_id={corrupt_pid}"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap();
        assert!(
            pt_err.status().is_server_error(),
            "dirty point lookup on corrupt events must return 5xx, got {}",
            pt_err.status()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r10_p2_01_02_csr_and_sqlite_errors_propagate_5xx() {
    let tok = "tok_r10_p2";
    let (state, dir, _guard) = new_state("r10_p2", tok);
    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // 1. R10-P2-01: Corrupt zero-count `player_csr.idx` entry in BOTH clean-summary Strategy A
    //    (other-discipline segment) and dirty-summary Strategy B (target segment) must fail HTTP
    //    `/api/hands/{uid}` with 5xx instead of silent 200 OK zeroed quick stats or cache poisoning.
    let plo4_hand = "\
PokerStars Hand #999502: Omaha Pot Limit ($1/$2 USD) - 2026/01/01 12:00:00 ET
Table 'PloT' 6-max Seat #1 is the button
Seat 1: CsrHero ($200 in chips)
Seat 2: CsrVil ($200 in chips)
CsrHero: posts small blind $1
CsrVil: posts big blind $2
*** HOLE CARDS ***
Dealt to CsrHero [As Ks Qd Jd]
CsrHero: raises $4 to $6
CsrVil: folds
Uncalled bet ($4) returned to CsrHero
CsrHero collected $4 from pot
*** SUMMARY ***
Total pot $4 | Rake $0
Seat 1: CsrHero (button) (small blind) collected ($4)
Seat 2: CsrVil (big blind) folded before Flop
";

    for dirty_mode in [false, true] {
        let p_csr = dir.join(if dirty_mode { "r10_p2_01_dirty.pddb" } else { "r10_p2_01_clean.pddb" });
        let nlh_raw = sample_ps_cash(999_501, "NlhT", "CsrHero", "CsrVil", "2.50");
        let hero_pid = {
            let mut db = pd_storage::Database::open_or_create(&p_csr).unwrap();
            let ch_nlh = canonicalize_and_verify(parse_hand_auto(&nlh_raw).unwrap(), 1, 1).unwrap();
            db.ingest_hands("nlh.txt", vec![ch_nlh], vec![]).unwrap();
            let ch_plo = canonicalize_and_verify(parse_hand_auto(plo4_hand).unwrap(), 2, 2).unwrap();
            db.ingest_hands("plo.txt", vec![ch_plo], vec![]).unwrap();
            db.resolve_player_id(Room::PokerStars, "CsrHero").unwrap().unwrap()
        };

        let mut seg_dirs: Vec<_> = fs::read_dir(p_csr.join("segments"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.is_dir())
            .collect();
        seg_dirs.sort();
        // Clean mode corrupts seg 2 (PLO4 -> `other_segs` Strategy A); dirty mode corrupts seg 1 (NLH -> `target_segs` Strategy B).
        let idx_path = seg_dirs[if dirty_mode { 0 } else { 1 }].join("player_csr.idx");
        let mut bytes = fs::read(&idx_path).unwrap();
        let sz = std::mem::size_of::<pd_model::PlayerCsrEntry>();
        let mut patched = false;
        for chunk in bytes.chunks_exact_mut(sz) {
            let mut entry: pd_model::PlayerCsrEntry = *bytemuck::from_bytes(chunk);
            if entry.player_id == hero_pid {
                entry.count = 0;
                chunk.copy_from_slice(bytemuck::bytes_of(&entry));
                patched = true;
                break;
            }
        }
        assert!(patched, "expected CsrHero in player_csr.idx (dirty={dirty_mode})");
        fs::write(&idx_path, bytes).unwrap();

        let (_p, csr_arc) = state.open_or_create_db(&p_csr, true, true).unwrap();
        if dirty_mode {
            let mut db = csr_arc.write().unwrap();
            db.debug_force_summary_dirty_delta(hero_pid, 10).unwrap();
        }
        state.quick_stats_game_cache.lock().unwrap().clear();

        for attempt in 1..=2 {
            let resp = client
                .get(format!("{base}/api/hands/1"))
                .header("X-H2N5-Token", tok)
                .send()
                .await
                .unwrap();
            assert!(
                resp.status().is_server_error(),
                "zero-count CSR entry must return 5xx on attempt {attempt} (dirty={dirty_mode}), got {}",
                resp.status()
            );
        }
    }

    // 2. R10-P2-02: Missing/failed `player_summary` SQLite table must propagate 5xx (never zeroed
    //    hands 200 OK) through `/api/aliases` AND `/api/popups/{id}/evaluate` (player + alias).
    {
        let p_sql = dir.join("r10_p2_02_sql.pddb");
        let h1 = sample_ps_cash(999_601, "P2SqlT1", "SqlP2Hero", "SqlP2Vil", "2.50");
        let h2 = sample_ps_cash(999_602, "P2SqlT2", "SqlP2Hero", "SqlP2Vil", "2.50");
        ingest_raws(&p_sql, &state, "p2_sql.txt", &[&h1, &h2]);

        let hero_pid = {
            let (_, arc) = state.active_db().unwrap();
            let db = arc.read().unwrap();
            db.resolve_player_id(Room::PokerStars, "SqlP2Hero").unwrap().unwrap()
        };

        let alias_dto: Value = client
            .post(format!("{base}/api/aliases"))
            .header("X-H2N5-Token", tok)
            .json(&json!({
                "name": "R10SqlAlias",
                "members": [{ "room": "pokerstars", "player_name": "SqlP2Hero" }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let alias_id = alias_dto["alias_id"].as_i64().unwrap();
        assert_eq!(alias_dto["total_hands"].as_u64(), Some(2));

        let add_pop: Value = client
            .post(format!("{base}/api/popups/add-stat"))
            .header("X-H2N5-Token", tok)
            .json(&json!({
                "new_popup_name": "R10SqlPop",
                "new_page_title": "Main",
                "stat_id": "VPIP"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let popup_id = add_pop["popup_id"].as_i64().unwrap();

        let warm_ok: Value = client
            .post(format!("{base}/api/popups/{popup_id}/evaluate"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(warm_ok["total_hands"].as_u64(), Some(2));

        state.popup_eval_cache.lock().unwrap().clear();
        {
            let (_, arc) = state.active_db().unwrap();
            let mut db = arc.write().unwrap();
            db.debug_drop_player_summary_table().unwrap();
        }

        let aliases_err = client
            .get(format!("{base}/api/aliases"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap();
        assert!(
            aliases_err.status().is_server_error(),
            "missing player_summary must return 5xx on GET /api/aliases, got {}",
            aliases_err.status()
        );

        let pop_player_err = client
            .post(format!("{base}/api/popups/{popup_id}/evaluate"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
            .send()
            .await
            .unwrap();
        assert!(
            pop_player_err.status().is_server_error(),
            "missing player_summary must return 5xx on popup player evaluate, got {}",
            pop_player_err.status()
        );

        let pop_alias_err = client
            .post(format!("{base}/api/popups/{popup_id}/evaluate"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": { "kind": "alias", "alias_id": alias_id } }))
            .send()
            .await
            .unwrap();
        assert!(
            pop_alias_err.status().is_server_error(),
            "missing player_summary must return 5xx on popup alias evaluate, got {}",
            pop_alias_err.status()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r11_p2_01_alias_player_lookup_sqlite_errors_propagate_5xx() {
    let tok = "tok_r11_p2_01";
    let client = Client::new();

    for mode in ["numeric_pid", "object_id_only"] {
        let (state, dir, _guard) = new_state(&format!("r11_p2_01_{mode}"), tok);
        let base = spawn_server(state.clone()).await;

        let db_p = dir.join(format!("{mode}.pddb"));
        let h1 = sample_ps_cash(999_701, "AliasSqlT1", "AliasSqlHero", "AliasSqlVil", "2.50");
        ingest_raws(&db_p, &state, "alias_sql.txt", &[&h1]);

        let hero_pid = {
            let (_, arc) = state.active_db().unwrap();
            let db = arc.read().unwrap();
            db.resolve_player_id(Room::PokerStars, "AliasSqlHero")
                .unwrap()
                .unwrap()
        };

        let members_json = match mode {
            "numeric_pid" => format!("[{hero_pid}]"),
            "object_id_only" => format!("[{{\"player_id\":{hero_pid}}}]"),
            _ => unreachable!(),
        };
        {
            let mut cfg = state.global_config.lock().unwrap();
            cfg.upsert_alias(&format!("Alias_{mode}"), &members_json)
                .unwrap();
        }

        // Control: resolves cleanly when `players` table is intact.
        let ok_resp = client
            .get(format!("{base}/api/aliases"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);

        // Drop `players` table (clears in-memory player lookup caches inside `debug_drop_players_table`).
        {
            let (_, arc) = state.active_db().unwrap();
            let mut db = arc.write().unwrap();
            db.debug_drop_players_table().unwrap();
        }

        let get_err = client
            .get(format!("{base}/api/aliases"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap();
        assert!(
            get_err.status().is_server_error(),
            "mode={mode}: GET /api/aliases with dropped players table must return 5xx, got {}",
            get_err.status()
        );

        let post_err = client
            .post(format!("{base}/api/aliases"))
            .header("X-H2N5-Token", tok)
            .json(&json!({
                "name": format!("Post_{mode}"),
                "members": [{ "player_id": hero_pid }],
            }))
            .send()
            .await
            .unwrap();
        assert!(
            post_err.status().is_server_error(),
            "mode={mode}: POST /api/aliases with ID-only member and dropped players table must return 5xx, got {}",
            post_err.status()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r12_p2_01_legacy_alias_migration_propagates_sqlite_errors() {
    let tok = "tok_r12_p2_01";
    let (state1, dir, _guard) = new_state("r12_p2_01", tok);
    let db_p = dir.join("legacy_mig.pddb");
    let h1 = sample_ps_cash(999_801, "LegMigT1", "LegMigHero", "LegMigVil", "2.50");
    ingest_raws(&db_p, &state1, "leg_mig.txt", &[&h1]);

    let hero_pid = {
        let (_, arc) = state1.active_db().unwrap();
        let db = arc.read().unwrap();
        db.resolve_player_id(Room::PokerStars, "LegMigHero")
            .unwrap()
            .unwrap()
    };

    // Seed an ID-only alias in legacy `meta.sqlite::aliases` while global `config.sqlite` has none,
    // and open a fresh `AppState` whose config DB has not recorded migration for `db_p`.
    {
        let (_, arc) = state1.active_db().unwrap();
        let mut db = arc.write().unwrap();
        db.create_alias("LegIdAlias", &format!("[{hero_pid}]"))
            .unwrap();
    }
    drop(state1);
    let cfg_path2 = dir.join("config2.sqlite");
    let cfg2 = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state2 = AppState::new_with_config_path(cfg2, cfg_path2).unwrap();
    state2.set_api_token(Some(tok.to_string()));
    let _ = state2.open_or_create_db(&db_p, false, true).unwrap();

    // Clear migration flag on `config2.sqlite` + drop `players` table so both paths encounter SQLite failure.
    {
        let mut cfg = state2.global_config.lock().unwrap();
        cfg.set_setting(pd_server::state::SETTING_LEGACY_ALIASES_MIGRATED_DBS, "[]")
            .unwrap();
        let aliases = cfg.list_aliases().unwrap();
        assert_eq!(aliases.len(), 1);
        cfg.delete_alias(aliases[0].alias_id).unwrap();
    }
    {
        let (_, arc) = state2.active_db().unwrap();
        let mut db = arc.write().unwrap();
        db.debug_drop_players_table().unwrap();
    }

    let base2 = spawn_server(state2.clone()).await;
    let client = Client::new();
    let get_err = client
        .get(format!("{base2}/api/aliases"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert!(
        get_err.status().is_server_error(),
        "R12-P2-01 GET /api/aliases with dropped players during legacy alias migration must return 5xx, got {}",
        get_err.status()
    );
    assert!(
        state2
            .global_config
            .lock()
            .unwrap()
            .list_aliases()
            .unwrap()
            .is_empty(),
        "failed GET /api/aliases legacy migration must not persist aliases"
    );

    // Evict `db_p` from `state2`, then verify `migrate_legacy_db_aliases_if_needed` (called by `open_or_create_db` at `state.rs:1150`)
    // propagates SQLite lookup errors on a read-only handle without schema re-creation masking them.
    let sib_p = dir.join("sib_mig.pddb");
    ingest_raws(
        &sib_p,
        &state2,
        "sib_mig.txt",
        &[&sample_ps_cash(999_802, "SibMig", "SM1", "SM2", "2.50")],
    );
    let cfg_path3 = dir.join("config3.sqlite");
    let cfg3 = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state3 = AppState::new_with_config_path(cfg3, cfg_path3).unwrap();
    let ro_db = pd_storage::Database::open_read_only(&db_p).unwrap();
    let mig_err = state3
        .migrate_legacy_db_aliases_if_needed(&ro_db, &db_p)
        .unwrap_err();
    assert!(
        mig_err.status.is_server_error(),
        "R12-P2-01 migrate_legacy_db_aliases_if_needed must propagate SQLite lookup error, got {mig_err:?}"
    );
    assert!(
        state3
            .global_config
            .lock()
            .unwrap()
            .list_aliases()
            .unwrap()
            .is_empty(),
        "failed legacy migration must not persist aliases"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r12_p2_02_upsert_alias_failed_dto_never_persists_global_config() {
    let tok = "tok_r12_p2_02";
    let (state, dir, _guard) = new_state("r12_p2_02", tok);
    let db_p = dir.join("upsert_rb.pddb");
    let h1 = sample_ps_cash(999_901, "UpsertRbT1", "UpsertHero", "UpsertVil", "2.50");
    ingest_raws(&db_p, &state, "upsert_rb.txt", &[&h1]);

    let hero_pid = {
        let (_, arc) = state.active_db().unwrap();
        let db = arc.read().unwrap();
        db.resolve_player_id(Room::PokerStars, "UpsertHero")
            .unwrap()
            .unwrap()
    };

    // Switch away to close `db_p`, patch `player_csr.idx` count=0 without marking `summary_dirty=true`
    // so reopen succeeds cleanly, then verify both time-window and dirty-summary CSR failures return
    // 5xx without persisting any alias mutation into `config.sqlite`.
    let sib_p = dir.join("sib_rb.pddb");
    ingest_raws(
        &sib_p,
        &state,
        "sib_rb.txt",
        &[&sample_ps_cash(999_902, "SibRb", "SibA", "SibB", "2.50")],
    );

    let mut seg_dirs: Vec<_> = fs::read_dir(db_p.join("segments"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("hands.bin").is_file())
        .collect();
    seg_dirs.sort();
    let idx_path = seg_dirs[0].join("player_csr.idx");
    let mut bytes = fs::read(&idx_path).unwrap();
    let pid_le = hero_pid.to_le_bytes();
    for chunk in bytes.chunks_exact_mut(24) {
        if chunk[..8] == pid_le {
            chunk[16..20].fill(0);
        }
    }
    fs::write(&idx_path, bytes).unwrap();
    let (_, db_arc) = state.open_or_create_db(&db_p, false, true).unwrap();

    let base = spawn_server(state.clone()).await;
    let client = Client::new();
    let resp_win = client
        .post(format!("{base}/api/aliases"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "name": "MustNotPersistWin",
            "members": [{ "player_id": hero_pid, "min_timestamp_utc": 1 }],
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp_win.status().is_server_error(),
        "R12-P2-02 POST /api/aliases time-window with corrupted CSR must return 5xx, got {}",
        resp_win.status()
    );
    assert!(
        state
            .global_config
            .lock()
            .unwrap()
            .list_aliases()
            .unwrap()
            .is_empty(),
        "R12-P2-02 failed time-window POST /api/aliases must NOT persist `MustNotPersistWin`"
    );

    db_arc
        .write()
        .unwrap()
        .debug_force_summary_dirty_delta(hero_pid, 10)
        .unwrap();
    let resp_dirty = client
        .post(format!("{base}/api/aliases"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "name": "MustNotPersistDirty",
            "members": [{ "player_id": hero_pid }],
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp_dirty.status().is_server_error(),
        "R12-P2-02 POST /api/aliases dirty summary with corrupted CSR must return 5xx, got {}",
        resp_dirty.status()
    );
    assert!(
        state
            .global_config
            .lock()
            .unwrap()
            .list_aliases()
            .unwrap()
            .is_empty(),
        "R12-P2-02 failed dirty POST /api/aliases must NOT leave `MustNotPersistDirty` in config.sqlite"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v5109_legacy_csr_sorted_pid_corruption_aliases_fail_closed() {
    let tok = "tok_v5109_legacy_csr";
    let (state, dir, _guard) = new_state("v5109_legacy_csr", tok);
    let db_p = dir.join("legacy_csr_rb.pddb");
    let h1 = sample_ps_cash(999_911, "LegCsrT1", "LegHero", "LegVil", "2.50");
    ingest_raws(&db_p, &state, "legacy_csr.txt", &[&h1]);

    let (hero_pid, vil_pid) = {
        let (_, arc) = state.active_db().unwrap();
        let db = arc.read().unwrap();
        (
            db.resolve_player_id(Room::PokerStars, "LegHero").unwrap().unwrap(),
            db.resolve_player_id(Room::PokerStars, "LegVil").unwrap().unwrap(),
        )
    };
    assert!(hero_pid < vil_pid);

    // Switch away to release file handles, strip modern binding hashes to simulate a legacy
    // segment, then shift CSR `player_id`s while preserving strict ascending order + total count.
    let sib_p = dir.join("sib_leg.pddb");
    ingest_raws(
        &sib_p,
        &state,
        "sib_leg.txt",
        &[&sample_ps_cash(999_912, "SibLeg", "SibL1", "SibL2", "2.50")],
    );

    let mut seg_dirs: Vec<_> = fs::read_dir(db_p.join("segments"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("hands.bin").is_file())
        .collect();
    seg_dirs.sort();
    let _ = fs::remove_file(seg_dirs[0].join("segment_binding.bin"));
    let _ = fs::remove_file(seg_dirs[0].join("csr_integrity.bin"));
    let man_path = db_p.join("manifest.json");
    let man_txt = fs::read_to_string(&man_path).unwrap();
    let mut man_val: serde_json::Value = serde_json::from_str(&man_txt).unwrap();
    if let Some(obj) = man_val.as_object_mut() {
        obj.remove("segment_bindings");
    }
    fs::write(&man_path, serde_json::to_vec_pretty(&man_val).unwrap()).unwrap();

    let idx_path = seg_dirs[0].join("player_csr.idx");
    let mut bytes = fs::read(&idx_path).unwrap();
    let hero_le = hero_pid.to_le_bytes();
    let vil_le = vil_pid.to_le_bytes();
    let third_le = (vil_pid + 1).to_le_bytes();
    for chunk in bytes.chunks_exact_mut(24) {
        if chunk[..8] == hero_le {
            chunk[..8].copy_from_slice(&vil_le);
        } else if chunk[..8] == vil_le {
            chunk[..8].copy_from_slice(&third_le);
        }
    }
    fs::write(&idx_path, bytes).unwrap();
    let _ = state.open_or_create_db(&db_p, false, true).unwrap();

    let base = spawn_server(state.clone()).await;
    let client = Client::new();
    let resp = client
        .post(format!("{base}/api/aliases"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "name": "MustNotPersistLegacyTamper",
            "members": [{ "player_id": vil_pid, "min_timestamp_utc": 1 }],
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_server_error(),
        "v5109 legacy segment with sorted-PID CSR mismatch must fail closed with 5xx, got {}",
        resp.status()
    );
    assert!(
        state
            .global_config
            .lock()
            .unwrap()
            .list_aliases()
            .unwrap()
            .is_empty(),
        "failed legacy CSR POST /api/aliases must NOT persist alias"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r14_server_alias_migration_and_update_folder_rollback() {
    use pd_server::state::SETTING_LEGACY_ALIASES_MIGRATED_DBS;

    let tok = "tok_r14_srv";
    let (state, dir, _guard) = new_state("r14_alias_migr", tok);
    let db_p = dir.join("r14_alias_migr.pddb");
    ingest_raws(&db_p, &state, "seed.txt", &[&sample_ps_cash(980001, "T1", "Alpha", "Bravo", "2.50")]);
    let hero_pid = {
        let (_, db_arc) = state.active_db().unwrap();
        let g = db_arc.read().unwrap();
        g.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap()
    };

    // Switch active DB to a sibling so we can inspect/mutate legacy meta.sqlite cleanly.
    let sib_p = dir.join("sib_r14.pddb");
    ingest_raws(&sib_p, &state, "sib.txt", &[&sample_ps_cash(980002, "T2", "SA", "SB", "2.50")]);

    // Reset migration marker and test every invalid legacy members_json form fails without writing empty aliases or setting marker.
    state
        .global_config
        .lock()
        .unwrap()
        .set_setting(SETTING_LEGACY_ALIASES_MIGRATED_DBS, "[]")
        .unwrap();

    for bad_members in [
        "{bad json",
        "123",
        "[\"EvilStringMember\"]",
        "[{\"player_id\":\"not_a_number\"}]",
        "[{}]",
    ] {
        let test_db_p = dir.join(format!("bad_{}.pddb", bad_members.len()));
        {
            let mut db = pd_storage::Database::open_or_create(&test_db_p).unwrap();
            let hand = canonicalize_and_verify(
                parse_hand_auto(&sample_ps_cash(980010, "T3", "Alpha", "Bravo", "2.50")).unwrap(),
                1,
                1,
            )
            .unwrap();
            db.ingest_hands("b.txt", vec![hand], vec![]).unwrap();
            db.create_alias("BadLegacyAlias", bad_members).unwrap();
            state
                .global_config
                .lock()
                .unwrap()
                .set_setting(SETTING_LEGACY_ALIASES_MIGRATED_DBS, "[]")
                .unwrap();
            let err = state
                .migrate_legacy_db_aliases_if_needed(&db, &test_db_p)
                .unwrap_err();
            let _ = err;
        }
        let cfg = state.global_config.lock().unwrap();
        assert!(
            cfg.list_aliases().unwrap().is_empty(),
            "R13-P2-01 invalid legacy members_json `{bad_members}` must persist ZERO aliases"
        );
        let mark_s = cfg
            .get_setting(SETTING_LEGACY_ALIASES_MIGRATED_DBS)
            .unwrap()
            .unwrap_or_default();
        assert!(
            !mark_s.to_ascii_lowercase().contains(&test_db_p.file_name().unwrap().to_string_lossy().to_ascii_lowercase()),
            "R13-P2-01 failed legacy migration for `{bad_members}` must NOT mark DB migrated: {mark_s}"
        );
    }

    // Valid legacy alias migrates cleanly and sets migration marker.
    state
        .global_config
        .lock()
        .unwrap()
        .set_setting(SETTING_LEGACY_ALIASES_MIGRATED_DBS, "[]")
        .unwrap();
    let _ = state.open_or_create_db(&sib_p, false, true).unwrap();
    {
        let mut db = pd_storage::Database::open_or_create(&db_p).unwrap();
        db.create_alias("ValidLegacy", &json!([{ "player_id": hero_pid }]).to_string())
            .unwrap();
        let migrated = state.migrate_legacy_db_aliases_if_needed(&db, &db_p).unwrap();
        assert_eq!(migrated, 1);
    }
    {
        let cfg = state.global_config.lock().unwrap();
        let aliases = cfg.list_aliases().unwrap();
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0].name, "ValidLegacy");
        assert!(aliases[0].members_json.contains("Alpha"));
    }

    // Reopen db_p as active DB so GET /api/aliases works, verify GET fails on corrupted members_json, then remove corrupted record.
    let _ = state.open_or_create_db(&db_p, false, true).unwrap();
    let bad_alias_id = {
        state
            .global_config
            .lock()
            .unwrap()
            .upsert_alias("CorruptedAlias", "{not_json")
            .unwrap()
            .alias_id
    };
    let base = spawn_server(state.clone()).await;
    let client = Client::new();
    let list_bad = client
        .get(format!("{base}/api/aliases"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert!(
        list_bad.status().is_server_error(),
        "R13-P2-01 GET /api/aliases with malformed members_json must fail, got {}",
        list_bad.status()
    );
    state
        .global_config
        .lock()
        .unwrap()
        .delete_alias(bad_alias_id)
        .unwrap();

    // R13-P2-02: POST /api/aliases updating unknown alias_id=999999 with new folder must return 404 and leave saved alias folders empty.
    let put_missing = client
        .post(format!("{base}/api/aliases"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "alias_id": 999999,
            "name": "GhostAlias",
            "members": [{ "player_id": hero_pid }],
            "folder": "GhostFolder"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_missing.status(), 404);
    assert!(
        state
            .global_config
            .lock()
            .unwrap()
            .list_alias_folders()
            .unwrap()
            .is_empty(),
        "R13-P2-02 404 POST /api/aliases alias_id=999999 must not persist GhostFolder"
    );

    // Positive control: valid POST update updates alias + persists RealFolder.
    let valid_aid = state
        .global_config
        .lock()
        .unwrap()
        .get_alias_by_name("ValidLegacy")
        .unwrap()
        .unwrap()
        .alias_id;
    let put_ok = client
        .post(format!("{base}/api/aliases"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "alias_id": valid_aid,
            "name": "ValidLegacyUpdated",
            "members": [{ "player_id": hero_pid }],
            "folder": "RealFolder"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_ok.status(), 200);
    assert_eq!(
        state
            .global_config
            .lock()
            .unwrap()
            .list_alias_folders()
            .unwrap(),
        vec!["RealFolder".to_string()]
    );
}

#[tokio::test]
async fn r15_server_pending_ev_inspect_hand_preview_and_alias_parity() {
    use pd_server::state::SETTING_LEGACY_ALIASES_MIGRATED_DBS;

    let tok = "tok_r15_srv";
    let (state, dir, _guard) = new_state("r15_srv_pending_ev", tok);
    let db_path = dir.join("r15_srv_pending_ev.pddb");

    let hidden = "\
PokerStars Hand #995501: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC
Table 'R15Srv' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Ah]
Alpha: raises $99.50 to $100.00 and is all-in
Bravo: calls $99.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [2c 7d 9h] [Jh]
*** RIVER *** [2c 7d 9h Jh] [Kd]
*** SHOW DOWN ***
Alpha: shows [As Ah] (a pair of Aces)
Bravo: mucks hand
Bravo collected $198.00 from pot
*** SUMMARY ***
Total pot $200.00 | Rake $2.00
";
    let revealed = hidden.replace("Bravo: mucks hand", "Bravo: shows [Ks Kh] (a pair of Kings)");
    let alpha_pid;
    let legacy_inactive_p = dir.join("r15_legacy_inactive.pddb");
    {
        // Build an inactive legacy DB with 1 overlay & stripped EV manifest fields (`R14-P2-04`)
        let mut ldb = pd_storage::Database::open_or_create(&legacy_inactive_p).unwrap();
        let lh1 = canonicalize_and_verify(parse_hand_auto(hidden).unwrap(), 1, 1).unwrap();
        let lh2 = canonicalize_and_verify(parse_hand_auto(&revealed).unwrap(), 2, 1).unwrap();
        ldb.ingest_hands("lh1.txt", vec![lh1], vec![]).unwrap();
        ldb.ingest_hands("lh2.txt", vec![lh2], vec![]).unwrap();
    }
    {
        let mf_p = legacy_inactive_p.join("manifest.json");
        let mut mf: Value = serde_json::from_slice(&fs::read(&mf_p).unwrap()).unwrap();
        if let Some(obj) = mf.as_object_mut() {
            obj.remove("ev_overlay_committed_count");
            obj.remove("ev_overlay_backfill_pending");
        }
        fs::write(&mf_p, serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
    }

    {
        let mut db = pd_storage::Database::open_or_create(&db_path).unwrap();
        let h1 = canonicalize_and_verify(parse_hand_auto(hidden).unwrap(), 1, 1).unwrap();
        let h2 = canonicalize_and_verify(parse_hand_auto(&revealed).unwrap(), 2, 1).unwrap();
        db.ingest_hands("h1.txt", vec![h1], vec![]).unwrap();
        db.ingest_hands("h2.txt", vec![h2], vec![]).unwrap();
        // Add > 5,000 tiny overlays on filler hands so open RW keeps EV backfill deferred until /api/compact
        let tmpl_h_raw = hidden.replace("#6501", "#6599").replace("Alpha", "FillA").replace("Bravo", "FillB");
        let tmpl_r_raw = tmpl_h_raw.replace("FillB: mucks hand", "FillB: shows [Ks Kh] (a pair of Kings)");
        let ch_h = canonicalize_and_verify(parse_hand_auto(&tmpl_h_raw).unwrap(), 10, 1).unwrap();
        let ch_r = canonicalize_and_verify(parse_hand_auto(&tmpl_r_raw).unwrap(), 10, 1).unwrap();
        let mut batch_h = Vec::with_capacity(5_001);
        let mut batch_r = Vec::with_capacity(5_001);
        for i in 0..5_001usize {
            let dk = 960_000 + i as u64;
            let mut a = ch_h.clone();
            a.hand_rec.dedup_key = dk;
            a.room_hand_id = dk.to_string();
            batch_h.push(a);
            let mut b = ch_r.clone();
            b.hand_rec.dedup_key = dk;
            b.room_hand_id = dk.to_string();
            batch_r.push(b);
        }
        db.ingest_hands("fill_h.txt", batch_h, vec![]).unwrap();
        db.ingest_hands("fill_r.txt", batch_r, vec![]).unwrap();
        db.create_alias(
            "MigrPortableRoom",
            &json!([{ "room": "pokerstars", "player_name": "Alpha" }]).to_string(),
        )
        .unwrap();
        alpha_pid = db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap();
    }

    // Legacy manifest without ev_overlay_committed_count/pending: GET /api/databases + inspect/hand/preview must withhold EV.
    let sib_p = dir.join("r15_sib.pddb");
    ingest_raws(&sib_p, &state, "sib.txt", &[&sample_ps_cash(995599, "Sib", "SA", "SB", "2.50")]);

    let manifest_p = db_path.join("manifest.json");
    let mut mf: Value = serde_json::from_slice(&fs::read(&manifest_p).unwrap()).unwrap();
    if let Some(obj) = mf.as_object_mut() {
        obj.remove("ev_overlay_committed_count");
        obj.remove("ev_overlay_backfill_pending");
    }
    fs::write(&manifest_p, serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
    {
        let mut cfg = state.global_config.lock().unwrap();
        cfg.set_setting(SETTING_LEGACY_ALIASES_MIGRATED_DBS, "[]").unwrap();
        cfg.set_setting(
            pd_storage::SETTING_RECENT_DBS,
            &json!([legacy_inactive_p.to_string_lossy()]).to_string(),
        )
        .unwrap();
    }

    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // Check /api/databases summary reports pending=true on truly inactive legacy DB via read_lightweight_summary!
    let dbs_resp: Value = client
        .get(format!("{base}/api/databases"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let legacy_entry = dbs_resp["databases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == "r15_legacy_inactive.pddb")
        .unwrap();
    assert_eq!(
        legacy_entry["ev_overlay_backfill_pending"].as_bool(),
        Some(true),
        "R14-P2-04 GET /api/databases must report pending=true for inactive legacy DB: {legacy_entry}"
    );

    // Open legacy pending DB (with >5000 overlays so EV backfill stays deferred on open) and verify alias migration!
    let _ = state.open_or_create_db(&db_path, false, true).unwrap();

    // Check R14-P2-02 migration populated room_id alongside room="pokerstars"
    let migrated_aliases = state.global_config.lock().unwrap().list_aliases().unwrap();
    let m_rec = migrated_aliases
        .iter()
        .find(|a| a.name == "MigrPortableRoom")
        .unwrap();
    let m_arr: Value = serde_json::from_str(&m_rec.members_json).unwrap();
    assert_eq!(m_arr[0]["room_id"], json!(Room::PokerStars as u8), "{m_arr}");
    assert_eq!(m_arr[0]["room"], json!("pokerstars"), "{m_arr}");

    // R14-P2-05: POST /api/stats/inspect redacts all EV sums & means across distribution & drilldown
    let insp_resp = client
        .post(format!("{base}/api/stats/inspect"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "stat_id": "VPIP",
            "subject": { "kind": "alias", "alias_id": m_rec.alias_id },
            "hand_set": "action",
            "limit": 10
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(insp_resp.status(), 200);
    let insp_pend: Value = insp_resp.json().await.unwrap();
    assert_eq!(insp_pend["ev_pending"].as_bool(), Some(true), "{insp_pend}");
    assert_eq!(insp_pend["stat"]["actions"], 1, "{insp_pend}");
    assert!(insp_pend["stat"]["ev_net_bb_total"].is_null());
    assert!(insp_pend["stat"]["ev_from_node_bb_total"].is_null());
    for h in insp_pend["histograms"].as_array().unwrap() {
        for b in h["buckets"].as_array().unwrap() {
            assert!(b["ev_from_node_bb_sum"].is_null(), "{b}");
            assert!(b["ev_from_node_bb_mean"].is_null(), "{b}");
        }
    }
    for c in insp_pend["matrix"]["cells"].as_array().unwrap() {
        assert!(c["ev_bb_sum"].is_null());
        assert!(c["ev_bb_mean"].is_null());
        assert!(c["action_ev_bb_mean"].is_null());
    }
    for c in insp_pend["categories"]["categories"].as_array().unwrap() {
        assert!(c["ev_bb_sum"].is_null());
        assert!(c["ev_bb_mean"].is_null());
        assert!(c["action_ev_bb_mean"].is_null());
    }
    for cls in insp_pend["postflop_diagram"]["classes"].as_array().unwrap() {
        assert!(cls["ev_from_node_bb_sum"].is_null());
        assert!(cls["ev_from_node_bb_mean"].is_null());
    }
    assert_eq!(insp_pend["hands"]["ev_pending"].as_bool(), Some(true));
    assert!(insp_pend["hands"]["items"][0]["ev_net_bb"].is_null());
    assert!(insp_pend["hands"]["items"][0]["ev_from_node_bb"].is_null());

    // R14-P2-06: GET /api/hands/1 withholds EV cleanly while pending
    let hand_pend: Value = client
        .get(format!("{base}/api/hands/1?target_player_id={alpha_pid}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hand_pend["ev_pending"].as_bool(), Some(true), "{hand_pend}");
    assert!(hand_pend["plain_view"]["result"]["allin_ev"].as_array().unwrap().is_empty());
    for s in hand_pend["seats"].as_array().unwrap() {
        assert!(s["ev_net"].is_null(), "{s}");
        assert!(s["ev_net_bb"].is_null(), "{s}");
        assert!(s["ev_diff_bb"].is_null(), "{s}");
    }

    // R14-P2-07: POST /api/stats/preview plain EV-predicate returns 0 actions/opps & empty hands
    let prev_pend: Value = client
        .post(format!("{base}/api/stats/preview"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "subject": { "kind": "player", "player_id": alpha_pid },
            "mode": "plain",
            "plain": {
                "scope": "preflop",
                "field_comparisons": ["ev_from_node_bb > -500"]
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prev_pend["ev_pending"].as_bool(), Some(true), "{prev_pend}");
    assert_eq!(prev_pend["stat"]["actions"], 0, "{prev_pend}");
    assert_eq!(prev_pend["stat"]["opps"], 0, "{prev_pend}");
    assert!(prev_pend["stat"]["value"].is_null(), "{prev_pend}");
    assert!(prev_pend["action_hands"].as_array().unwrap().is_empty());

    // Compact RW -> verify clean EV restored on /api/stats/inspect, /api/hands/1, and /api/stats/preview
    let _ = state.open_or_create_db(&db_path, false, true).unwrap();
    let cmp_resp = client
        .post(format!("{base}/api/compact"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert_eq!(cmp_resp.status(), 200);

    let hand_clean: Value = client
        .get(format!("{base}/api/hands/1?target_player_id={alpha_pid}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(hand_clean.get("ev_pending").is_none(), "{hand_clean}");
    assert!(!hand_clean["plain_view"]["result"]["allin_ev"].as_array().unwrap().is_empty());
    assert!(hand_clean["seats"][0]["ev_net_bb"].is_f64());

    let prev_clean: Value = client
        .post(format!("{base}/api/stats/preview"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "subject": { "kind": "player", "player_id": alpha_pid },
            "mode": "plain",
            "plain": {
                "scope": "preflop",
                "field_comparisons": ["ev_from_node_bb > -500"]
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(prev_clean.get("ev_pending").is_none(), "{prev_clean}");
    assert_eq!(prev_clean["stat"]["actions"], 1);
    assert!(prev_clean["action_hands"][0]["ev_net_bb"].is_f64());
}
