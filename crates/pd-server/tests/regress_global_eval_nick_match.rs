use axum::extract::{Path as AxumPath, Query, State};
use axum::Json;
use pd_model::Room;
use pd_server::handlers_bulochka::{
    get_hand_badges, get_hand_bulochka_state, BadgesRequest, HandBulochkaQuery,
};
use pd_server::state::{AppState, ServerConfig};
use pd_storage::BulochkaGlobalEvalRecord;
use std::sync::Arc;

const HH: &str = "\
PokerStars Hand #8811223344: Tournament #556677, $9.72+$9.72+$2.16 USD Hold'em No Limit - Level I (200/400) - 2026/11/10 15:00:00 UTC
Table '556677 1' 6-max Seat #1 is the button
Seat 1: RealNick (20000 in chips, $9.72 bounty)
Seat 2: VillainSeat (20000 in chips, $9.72 bounty)
RealNick: posts small blind 200
VillainSeat: posts big blind 400
*** HOLE CARDS ***
Dealt to RealNick [Ah Kd]
RealNick: raises 500 to 900
VillainSeat: calls 500
*** FLOP *** [As 8d 3c]
VillainSeat: checks
RealNick: checks
*** TURN *** [As 8d 3c] [Td]
VillainSeat: checks
RealNick: checks
*** RIVER *** [As 8d 3c Td] [2h]
VillainSeat: checks
RealNick: checks
*** SHOW DOWN ***
VillainSeat: shows [Js Qd] (high card Ace)
RealNick: shows [Ah Kd] (a pair of Aces)
RealNick collected 1800 from pot
*** SUMMARY ***
Total pot 1800 | Rake 0
Board [As 8d 3c Td 2h]
Seat 1: RealNick (button) (small blind) showed [Ah Kd] and won (1800)
Seat 2: VillainSeat (big blind) showed [Js Qd] and lost";

struct Fixture {
    dir: std::path::PathBuf,
    state: Arc<AppState>,
    hand_uid: u64,
    hero_pid: u64,
    villain_pid: u64,
    dk: u64,
}

fn setup(tag: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("regress_global_eval_nick_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = ServerConfig { host: "127.0.0.1".into(), port: 0, initial_db: None, ui_dist_dir: None, ..Default::default() };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    let (_p, db_arc) = state.open_or_create_db(&dir.join("b.pddb"), true, true).unwrap();
    let (canonical, quarantined) = pd_server::importer::process_hand_chunk(vec![HH.into()], true, 1);
    let receipt = { let mut db = db_arc.write().unwrap(); db.ingest_hands("t", canonical, quarantined).unwrap() };
    let hand_uid = receipt.first_hand_uid.unwrap();
    let db = db_arc.read().unwrap();
    let dk = db.get_hand_by_uid(hand_uid).unwrap().unwrap().hand.dedup_key;
    let hero_pid = db.resolve_player_id(Room::PokerStars, "RealNick").unwrap().unwrap();
    let villain_pid = db.resolve_player_id(Room::PokerStars, "VillainSeat").unwrap().unwrap();
    drop(db);
    Fixture { dir, state, hand_uid, hero_pid, villain_pid, dk }
}

fn put_row(f: &Fixture, nick: &str) {
    let rec = BulochkaGlobalEvalRecord {
        eval_key: format!("k_{nick}"), dedup_key: f.dk, room_hand_id: "8811223344".into(), room: "pokerstars".into(),
        hero_nick: nick.into(), position: "SB".into(), hole_cards: "Ah Kd".into(), board_cards: "As 8d 3c Td 2h".into(),
        timestamp_utc: 1794322800, net_bb: 1.0, source: "evaluate".into(), worst_zone: "<10%".into(),
        primary_topic: "CBet Flop".into(), primary_street: "flop".into(), hero_dec_index: 1, min_hero_prob: 0.05,
        reviewed: false, starred: false, payload_json: "{\"hand_id\":\"8811223344\",\"source\":\"evaluate\",\"decisions\":[]}".into(),
        raw_text: HH.into(), source_db_path: "".into(), source_hand_uid: 1, source_hero_pid: 1, updated_at: 1794322900,
    };
    f.state.bulochka_cabinet.lock().unwrap().upsert_global_hand_eval(&rec).unwrap();
}

/// (state has eval_meta, badge list has the hand) for the given target seat
async fn probe(f: &Fixture, pid: u64) -> (bool, bool) {
    let q = HandBulochkaQuery { target_player_id: Some(pid), alias_id: None };
    let Json(st) = get_hand_bulochka_state(State(f.state.clone()), AxumPath(f.hand_uid), Query(q)).await.unwrap();
    let Json(bd) = get_hand_badges(
        State(f.state.clone()),
        Json(BadgesRequest { hand_uids: vec![f.hand_uid], hero_player_id: Some(pid), alias_id: None }),
    )
    .await
    .unwrap();
    (st.eval_meta.is_some(), bd.badges.contains_key(&f.hand_uid))
}

// D73-101: a 'Hero' placeholder row shown as a badge must also be returned by the hand state
#[tokio::test]
async fn hero_placeholder_global_row_reaches_hand_state_for_local_hero() {
    let f = setup("hero_alias");
    put_row(&f, "Hero");
    let (state_has, badge_has) = probe(&f, f.hero_pid).await;
    let _ = std::fs::remove_dir_all(&f.dir);
    assert!(badge_has, "badge list must show the Hero-placeholder row for the local hero");
    assert!(state_has, "hand state must return the same row the badge shows");
}

// D73-102: an empty-nick global row belongs to the hero of the hand, never to a villain seat
#[tokio::test]
async fn empty_nick_global_row_is_not_given_to_villain_seat() {
    let f = setup("empty_villain");
    put_row(&f, "");
    let (state_has, badge_has) = probe(&f, f.villain_pid).await;
    let _ = std::fs::remove_dir_all(&f.dir);
    assert!(!badge_has, "badge list gives the villain nothing");
    assert!(!state_has, "hand state must not give the villain the hero's evaluation");
}

// D73-102: the hero still gets the empty-nick row, in both places
#[tokio::test]
async fn empty_nick_global_row_still_reaches_hero() {
    let f = setup("empty_hero");
    put_row(&f, "");
    let (state_has, badge_has) = probe(&f, f.hero_pid).await;
    let _ = std::fs::remove_dir_all(&f.dir);
    assert!(badge_has);
    assert!(state_has);
}

// D73-101/102: exact-nick rows keep working and a villain-named row is not given to the hero
#[tokio::test]
async fn exact_nick_global_row_matches_only_its_nick() {
    let f = setup("exact");
    put_row(&f, "realnick");
    let hero = probe(&f, f.hero_pid).await;
    let villain = probe(&f, f.villain_pid).await;
    let _ = std::fs::remove_dir_all(&f.dir);
    assert_eq!(hero, (true, true), "case-insensitive exact nick matches the hero");
    assert_eq!(villain, (false, false), "other seat gets nothing");
}
