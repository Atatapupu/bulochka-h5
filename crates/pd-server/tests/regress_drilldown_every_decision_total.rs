use axum::extract::State;
use axum::Json;
use pd_model::canonicalize_and_verify;
use pd_parsers::parse_hand_auto;
use pd_server::handlers_stats::{inspect_stat, InspectStatRequest};
use pd_server::state::{AppState, ServerConfig};
use std::path::PathBuf;
use std::sync::Arc;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn hand_text(hid: u32, day: u32, hero_cards: &str) -> String {
    format!(
        "\
PokerStars Hand #{hid}:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/0{day} 12:30:00 ET
Table 'Beta' 2-max Seat #2 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: Vil ($100.00 in chips)
Vil: posts small blind $0.50
Hero: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [{hero_cards}]
Vil: raises $2.00 to $3.00
Hero: calls $2.00
*** FLOP *** [Qs 7d 2c]
Hero: checks
Vil: bets $3.00
Hero: raises $6.00 to $9.00
Vil: raises $15.00 to $24.00
Hero: calls $15.00
*** TURN *** [Qs 7d 2c] [3h]
Hero: checks
Vil: checks
*** RIVER *** [Qs 7d 2c 3h] [4d]
Hero: checks
Vil: checks
*** SHOW DOWN ***
Hero: shows [{hero_cards}] (a pair of Aces)
Vil: shows [Kc Kd] (a pair of Kings)
Hero collected $54.00 from pot
*** SUMMARY ***
Total pot $54.00 | Rake $0.00
Board [Qs 7d 2c 3h 4d]
Seat 1: Hero (big blind) showed [{hero_cards}] and won ($54.00) with a pair of Aces
Seat 2: Vil (button) (small blind) showed [Kc Kd] and lost with a pair of Kings
"
    )
}

fn setup_state() -> (Arc<AppState>, TempDir) {
    let dir = std::env::temp_dir().join(format!(
        "pd_server_regress_dd_every_decision_{}",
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
    let db_path = dir.join("test.pddb");
    let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();
    let raw = [hand_text(400000000, 2, "Ah Ad"), hand_text(400000001, 3, "Ac As")];
    let hands: Vec<_> = raw
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let mut ch =
                canonicalize_and_verify(parse_hand_auto(s).unwrap(), (i + 1) as u64, 1).unwrap();
            pd_equity::classify::enrich_hand(&mut ch);
            ch
        })
        .collect();
    {
        let mut db = db_arc.write().unwrap();
        db.ingest_hands("sample.txt", hands, vec![]).unwrap();
    }
    (state, TempDir(dir))
}

async fn inspect(state: &Arc<AppState>, stat: &str, set: &str) -> serde_json::Value {
    let req: InspectStatRequest = serde_json::from_value(serde_json::json!({
        "stat_id": stat,
        "subject": { "kind": "player", "player_id": 1 },
        "limit": 50,
        "hand_set": set
    }))
    .unwrap();
    let resp = inspect_stat(State(state.clone()), Json(req)).await.unwrap().0;
    serde_json::to_value(&resp).unwrap()
}

// DRL-101: hero has 2 flop decisions per hand (check-raise, call the 3-bet) in 2 hands:
// stat opps stay 4 (decisions) but the list total must equal the 2 hands it can page through.
#[tokio::test(flavor = "multi_thread")]
async fn every_decision_list_total_counts_hands_not_decisions() {
    let (state, _tmp) = setup_state();
    for (stat, set) in [
        ("Fold Flop", "opportunity"),
        ("Fold Flop", "miss"),
        ("Call Flop", "opportunity"),
        ("Raise Flop", "opportunity"),
    ] {
        let v = inspect(&state, stat, set).await;
        let items = v["hands"]["items"].as_array().unwrap().len() as u64;
        let total = v["hands"]["total_count"].as_u64().unwrap();
        assert_eq!(items, 2, "{stat} {set}: one row per hand");
        assert_eq!(total, items, "{stat} {set}: list total must equal hands in the list");
        assert_eq!(v["stat"]["opps"].as_u64().unwrap(), 4, "{stat} {set}: stat opps stay decisions");
    }
}
