//! Regression tests: the server cache of the pots-report MTT entries block must not hand the
//! block of one request to another request that differs only in a stage (x-Start) bound.

use axum::extract::State;
use axum::Json;
use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards,
    RawEvent, RawParsedHand, RawSeat, Room, Street, Units,
};
use pd_server::handlers_research::{compute_pots_report, PotsReportRequest};
use pd_server::state::{AppState, ServerConfig};
use std::path::PathBuf;
use std::sync::Arc;

const UNIT: Units = 10_000;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn seat(no: u8, name: &str, stack: Units, hero: bool) -> RawSeat {
    RawSeat {
        seat_no: no,
        player_name: name.into(),
        starting_stack: stack * UNIT,
        bounty: 0,
        is_hero: hero,
        is_sitting_out: false,
        hole_cards: if hero { HoleCards::parse_tokens("As Kd") } else { HoleCards::EMPTY },
        showed_hand: false,
        mucked_hand: false,
    }
}

/// Three-handed MTT hand where every seat acts (the parsers drop idle seats).
fn mtt_hand(hid: &str, tid: &str, ts: i64, level: i16, stack: i64) -> pd_model::CanonicalHand {
    let bb_u = 100 * UNIT;
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: hid.to_string(),
        tournament_id: Some(tid.to_string()),
        table_name: format!("T-{tid}"),
        game_type: GameType::Nlh,
        format: GameFormat::Mtt,
        currency: Currency::Chips,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: ts,
        sb_units: bb_u / 2,
        bb_units: bb_u,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 2200,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: true,
        tournament_level: level,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(bb_u + bb_u / 2),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            seat(1, "Hero", stack, true),
            seat(2, "Opp1", stack, false),
            seat(3, "Opp2", stack, false),
        ],
        events: vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb_u / 2),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb_u),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, bb_u / 2),
            RawEvent::simple(3, Street::Showdown, ActionKind::Collect, bb_u),
        ],
        boards: BoardSet::EMPTY,
        raw_text: format!("Poker Hand #{hid}"),
    };
    canonicalize_and_verify(raw, 1, 1).unwrap()
}

/// Four tournaments: 8001 goes from 1.0x to 2.0x with levels 1 and 10, the other three stay at
/// 1.0x with levels 1/2, so a stage filter 1.5x..3x and a level filter >= 5 each keep one hand.
fn setup_state(tag: &str) -> (Arc<AppState>, TempDir, u64) {
    let dir = std::env::temp_dir().join(format!(
        "pd_server_regress_mtt_cache_key_{tag}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    let (_p, db_arc) = state.open_or_create_db(&dir.join("t.pddb"), true, true).unwrap();
    let hands = vec![
        mtt_hand("a1", "8001", 1_700_001_000, 1, 5_000),
        mtt_hand("a2", "8001", 1_700_001_600, 10, 10_000),
        mtt_hand("b1", "8002", 1_700_002_000, 1, 5_000),
        mtt_hand("b2", "8002", 1_700_002_600, 2, 5_000),
        mtt_hand("c1", "8003", 1_700_003_000, 1, 5_000),
        mtt_hand("d1", "8004", 1_700_004_000, 2, 5_000),
    ];
    let hero = {
        let mut db = db_arc.write().unwrap();
        db.ingest_hands("t.txt", hands, vec![]).unwrap();
        db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap()
    };
    (state, TempDir(dir), hero)
}

fn req(hero: u64, extra: serde_json::Value) -> PotsReportRequest {
    let mut v = serde_json::json!({ "subject": { "kind": "player", "player_id": hero } });
    for (k, val) in extra.as_object().unwrap() {
        v[k] = val.clone();
    }
    serde_json::from_value(v).unwrap()
}

/// The MTT entries block of one reply, as JSON, plus the matched hand count.
async fn block(state: &Arc<AppState>, r: PotsReportRequest) -> (u64, serde_json::Value) {
    let resp = compute_pots_report(State(state.clone()), Json(r)).await.unwrap().0;
    let mtt = serde_json::to_value(&resp.report.mtt_entries).unwrap();
    (resp.report.matched_hands, mtt)
}

/// Replies of `x` then `y` on one state: the reply to `y` must equal the reply of a fresh state.
async fn assert_orders_match_fresh(tag: &str, a: serde_json::Value, b: serde_json::Value) {
    for (x, y, order) in [(&a, &b, "ab"), (&b, &a, "ba")] {
        let (s, _t, hero) = setup_state(&format!("{tag}_{order}"));
        let _ = block(&s, req(hero, x.clone())).await;
        let second = block(&s, req(hero, y.clone())).await;
        let (f, _t2, hero2) = setup_state(&format!("{tag}_{order}_fresh"));
        let fresh = block(&f, req(hero2, y.clone())).await;
        assert_eq!(second, fresh, "order {order}: second reply carries a stale MTT block");
    }
}

// RE2-101 (server cache): requests differing only in the x-Start bounds must not share a block.
#[tokio::test(flavor = "multi_thread")]
async fn mtt_cache_separates_stage_filter_from_plain_request() {
    assert_orders_match_fresh(
        "stage",
        serde_json::json!({ "min_stage_x": 1.5, "max_stage_x": 3.0 }),
        serde_json::json!({}),
    )
    .await;
}

// RE2-101 (server cache): two different stage windows must not share a block either.
#[tokio::test(flavor = "multi_thread")]
async fn mtt_cache_separates_different_stage_windows() {
    assert_orders_match_fresh(
        "stagewin",
        serde_json::json!({ "min_stage_x": 1.5, "max_stage_x": 3.0 }),
        serde_json::json!({ "min_stage_x": 0.5, "max_stage_x": 1.2 }),
    )
    .await;
}

// RE2-101 (server cache): the stage block really is narrower than the plain one in this data.
#[tokio::test(flavor = "multi_thread")]
async fn mtt_stage_block_differs_from_plain_block() {
    let (s, _t, hero) = setup_state("differs");
    let (_, plain) = block(&s, req(hero, serde_json::json!({}))).await;
    let (_, staged) =
        block(&s, req(hero, serde_json::json!({ "min_stage_x": 1.5, "max_stage_x": 3.0 }))).await;
    assert_eq!(plain["all_entries"]["hands"], 6);
    assert_eq!(staged["all_entries"]["hands"], 1);
}

// RE2-101 (server cache): the Blinds-level bounds live in spec.filter, already part of the key.
#[tokio::test(flavor = "multi_thread")]
async fn mtt_cache_separates_level_filter_from_plain_request() {
    assert_orders_match_fresh(
        "level",
        serde_json::json!({ "filter": { "min_level": 5 } }),
        serde_json::json!({}),
    )
    .await;
}

// RE2-101 (server cache): the stack basis does not change the stage factor, replies stay equal.
#[tokio::test(flavor = "multi_thread")]
async fn mtt_cache_stack_basis_does_not_change_stage_block() {
    assert_orders_match_fresh(
        "basis",
        serde_json::json!({ "min_stage_x": 1.5, "max_stage_x": 3.0, "stack_basis": "own" }),
        serde_json::json!({ "min_stage_x": 1.5, "max_stage_x": 3.0, "stack_basis": "effective" }),
    )
    .await;
}
