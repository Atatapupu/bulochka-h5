#![cfg(feature = "cloud")]
//! WPN hands have no buy-in; it comes with the tournament summary, whichever of the two is imported
//! first. WPN summaries exported by PokerTracker 4 are Open Tournament Summary JSON.

use pd_server::build_router;
use pd_server::state::{AppState, ServerConfig};
use serde_json::{json, Value};
use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;
use zip::{write::SimpleFileOptions, ZipWriter};

const TOKEN: &str = "wpn_json_summary";
const SUMMARY_NAME: &str = "T#34478243 - $60+$6 - 20262203 - Summary.txt";

const HAND: &str = "\
Winning Poker Network Hand #2743443319:  Tournament #34478243, Hold'em No Limit - Level XI (1000/2000 - Ante 250) - 2026/03/22 22:10:00 UTC
Table '34478243 1' 8-max Seat #1 is the button
Seat 1: Hero (50000 in chips)
Seat 2: Villain (50000 in chips)
Hero: posts the ante 250
Villain: posts the ante 250
Hero: posts small blind 1000
Villain: posts big blind 2000
*** HOLE CARDS ***
Dealt to Hero [As Kd]
Hero: folds
Uncalled bet (1000) returned to Villain
Villain collected 2500 from pot
*** SUMMARY ***
Total pot 2500 | Rake 0
Seat 1: Hero (small blind) folded before Flop
Seat 2: Villain (big blind) collected (2500)
";

const SUMMARY: &str = r#"{"spec_version":"1.0.0","network_name":"WinningPokerNetwork","site_name":"Example","internal_version":"1.0.0","tournament_number":"T#34478243","start_date_utc":"2026-03-22T22:00:00Z","end_date_utc":"2026-03-23T02:00:00Z","currency":"USD","prize_pool":30000,"player_count":2,"tournament_finishes_and_winnings":[{"player_name":"Villain","finish_position":1,"prize":0,"ticket_value":0},{"player_name":"Hero","finish_position":2,"prize":0,"ticket_value":0}]}"#;

fn write_sources(dir: &Path) {
    for (file, text) in [("hands/wpn.txt", HAND), (&format!("summaries/{SUMMARY_NAME}"), SUMMARY)] {
        let path = dir.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let zip = |name: &str, bytes: &[u8]| {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(bytes).unwrap();
        zip.finish().unwrap().into_inner()
    };
    let inner = zip(SUMMARY_NAME, SUMMARY.as_bytes());
    fs::write(dir.join("zip_in_zip.zip"), zip("export/summaries.zip", &inner)).unwrap();
    fs::write(dir.join("summaries.zip"), inner).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wpn_hands_get_their_buyin_from_json_summaries_in_any_order() {
    let dir = std::env::temp_dir().join(format!("pd_srv_wpn_json_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    write_sources(&dir);
    let client = reqwest::Client::new();

    for (case, sources) in [
        ("hands_first", ["hands", "summaries"]),
        ("summaries_first", ["summaries", "hands"]),
        ("zip_after_hands", ["hands", "summaries.zip"]),
        ("zip_in_zip", ["zip_in_zip.zip", "hands"]),
    ] {
        let cfg = ServerConfig { host: "127.0.0.1".into(), port: 0, ..Default::default() };
        let config = dir.join(format!("{case}.sqlite"));
        let state = AppState::new_with_config_path(cfg, config).unwrap();
        state.set_api_token(Some(TOKEN.to_string()));
        state.open_or_create_db(&dir.join(format!("{case}.pddb")), true, true).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}/api", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, build_router(state)).await });
        let send = |request: reqwest::RequestBuilder| async move {
            let response = request.header("X-H2N5-Token", TOKEN).send().await.unwrap();
            response.json::<Value>().await.unwrap()
        };

        // The second round imports the same files again: nothing is added, nothing is lost.
        for round in ["first", "again"] {
            for source in sources {
                let body = json!({ "path": dir.join(source).display().to_string() });
                let import = send(client.post(format!("{api}/import")).json(&body)).await;
                assert_eq!(import["warnings"], json!([]), "{case}, {round}, {source}: {import}");
            }
            let hand = send(client.get(format!("{api}/hands/1"))).await;
            assert_eq!(hand["tournament_id"], "34478243", "{case}, {round}");
            assert_eq!(
                (&hand["buyin_known"], &hand["buyin_cents"], &hand["buyin_currency"]),
                (&json!(true), &json!(6600), &json!("usd")),
                "{case}, {round}"
            );
        }
        let health = send(client.get(format!("{api}/health"))).await;
        assert_eq!(health["active_db_hands"], 1, "{case}: {health}");
    }
    let _ = fs::remove_dir_all(&dir);
}
