#![cfg(feature = "cloud")]
//! Two watch folders, two players of one GG table, each with "replace Hero with my nick". The
//! second folder's hands are duplicates: the import summary must say that the second player's
//! name did not reach the stored hands.

use pd_server::build_router;
use pd_server::handlers_auto_import::run_auto_import_cycle;
use pd_server::state::{AppState, ServerConfig};
use pd_storage::SETTING_AUTO_IMPORT_CONFIG;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const TOKEN: &str = "gg_hidden_names";

const HAND: &str = "\
Poker Hand #TM9000000001: Tournament #900000001, Example Daily $10 Hold'em No Limit - Level1(50/100(10)) - 2026/01/05 12:00:00
Table '1' 6-max Seat #1 is the button
Seat 1: <1> (10,000 in chips)
Seat 2: c3d4e5f6 (10,000 in chips)
Seat 3: <3> (10,000 in chips)
<1>: posts the ante 10
c3d4e5f6: posts the ante 10
<3>: posts the ante 10
c3d4e5f6: posts small blind 50
<3>: posts big blind 100
*** HOLE CARDS ***
Dealt to <1> <cards 1>
Dealt to c3d4e5f6 
Dealt to <3> <cards 3>
<1>: raises 150 to 250
c3d4e5f6: folds
<3>: calls 150
*** FLOP *** [Ah 7c 2d]
<3>: checks
<1>: bets 300
<3>: folds
Uncalled bet (300) returned to <1>
*** SHOWDOWN ***
<1> collected 580 from pot
*** SUMMARY ***
Total pot 580 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Board [Ah 7c 2d]
Seat 1: <1> (button) won (580)
Seat 2: c3d4e5f6 (small blind) folded before Flop
Seat 3: <3> (big blind) folded on the Flop
";

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pd_srv_gg_names_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // The two files as GG writes them: the owner is `Hero`, the other player is an id.
        for (folder, seat_1, seat_3, cards_1, cards_3) in [
            ("folderA", "Hero", "b2c3d4e5", "[As Kd]", ""),
            ("folderB", "a1b2c3d4", "Hero", "", "[Qh Qs]"),
        ] {
            let file = dir.join(folder).join("GG20260105-1200 - Example Daily 10.txt");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            let text = HAND
                .replace("<cards 1>", cards_1)
                .replace("<cards 3>", cards_3)
                .replace("<1>", seat_1)
                .replace("<3>", seat_3);
            fs::write(&file, text).unwrap();
            // Older than the debounce of a live file.
            let f = fs::OpenOptions::new().write(true).open(&file).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(60)).unwrap();
        }
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn state_with_db(dir: &Path) -> Arc<AppState> {
    let cfg = ServerConfig { host: "127.0.0.1".into(), port: 0, ..Default::default() };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    state.set_api_token(Some(TOKEN.to_string()));
    state.open_or_create_db(&dir.join("names.pddb"), true, true).unwrap();
    state
}

fn assert_names_the_lost_player(text: &Value) {
    let text = text.as_str().unwrap_or_default();
    for part in ["«NickB»", "b2c3d4e5", "раздач: 1"] {
        assert!(text.contains(part), "{part} is missing in: {text}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_import_tells_which_player_stays_under_a_hidden_id() {
    let dir = TempDir::new("auto");
    let state = state_with_db(&dir.0);
    let folder = |id: &str, name: &str, nick: &str| {
        json!({
            "id": id, "label": name, "path": dir.0.join(name).display().to_string(),
            "enabled": true, "store_raw_text": true, "target_db_path": null, "rename_hero_to": nick,
        })
    };
    let config = json!({
        "enabled": true, "poll_interval_secs": 15,
        "folders": [folder("a", "folderA", "NickA"), folder("b", "folderB", "NickB")],
    });
    state
        .global_config
        .lock()
        .unwrap()
        .set_setting(SETTING_AUTO_IMPORT_CONFIG, &config.to_string())
        .unwrap();

    let cycle = {
        let state = state.clone();
        move || run_auto_import_cycle(&state, true)
    };
    // What the watched folder cards show.
    let cards = || {
        let status = state.auto_import.status.lock().unwrap();
        serde_json::to_value(&status.folder_stats).unwrap()
    };
    let first = tokio::task::spawn_blocking(cycle.clone()).await.unwrap();
    assert_eq!((first.hands_inserted, first.hands_deduped, first.cards_merged), (1, 1, 1));
    assert_eq!(cards()["a"]["notice"], Value::Null);
    assert_names_the_lost_player(&cards()["b"]["notice"]);
    // A notice, not a failure: the file is done and the next scan leaves it alone.
    assert_eq!(cards()["b"]["last_error"], Value::Null);
    let second = tokio::task::spawn_blocking(cycle.clone()).await.unwrap();
    assert_eq!((second.files_processed, second.hands_deduped), (0, 0));
    // The idle scan does not wipe the notice either.
    assert_names_the_lost_player(&cards()["b"]["notice"]);
    // Another database starts its own count: one hand again, not two.
    state.open_or_create_db(&dir.0.join("other.pddb"), true, true).unwrap();
    let other = tokio::task::spawn_blocking(cycle.clone()).await.unwrap();
    assert_eq!((other.hands_inserted, other.cards_merged), (1, 1));
    assert_names_the_lost_player(&cards()["b"]["notice"]);
    // A database without such hands shows no notice immediately on status read (even with no cycle);
    // the first one still has its own.
    let status_has_notice = || async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = build_router(state.clone());
        let handle = tokio::spawn(async move { axum::serve(listener, app).await });
        let body = reqwest::Client::new()
            .get(format!("{base}/api/auto-import/status"))
            .header("X-H2N5-Token", TOKEN)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        handle.abort();
        body["status"]["folder_stats"]["b"]["notice"].is_string()
    };
    for (database, has_notice) in [("empty.pddb", false), ("names.pddb", true)] {
        state.open_or_create_db(&dir.0.join(database), true, true).unwrap();
        assert_eq!(status_has_notice().await, has_notice, "{database} status before cycle");
    }
    fs::remove_dir_all(dir.0.join("folderB")).unwrap();
    fs::create_dir(dir.0.join("folderB")).unwrap();
    for (database, has_notice) in [("empty.pddb", false), ("names.pddb", true)] {
        state.open_or_create_db(&dir.0.join(database), true, true).unwrap();
        tokio::task::spawn_blocking(cycle.clone()).await.unwrap();
        assert_eq!(cards()["b"]["notice"].is_string(), has_notice, "{database}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_import_and_import_job_carry_the_same_warning() {
    let dir = TempDir::new("manual");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = build_router(state_with_db(&dir.0));
    tokio::spawn(async move { axum::serve(listener, app).await });
    let client = reqwest::Client::new();
    let post = |route: &str, body: Value| {
        let request = client.post(format!("{base}{route}")).header("X-H2N5-Token", TOKEN).json(&body);
        async move { request.send().await.unwrap().json::<Value>().await.unwrap() }
    };
    let get = |route: &str| {
        let request = client.get(format!("{base}{route}")).header("X-H2N5-Token", TOKEN);
        async move { request.send().await.unwrap().json::<Value>().await.unwrap() }
    };
    let source = |folder: &str, nick: &str| {
        json!({ "path": dir.0.join(folder).display().to_string(), "rename_hero_to": nick })
    };

    let first = post("/api/import", source("folderA", "NickA")).await;
    assert_eq!((&first["hands_inserted"], &first["warnings"]), (&json!(1), &json!([])));

    let second = post("/api/import", source("folderB", "NickB")).await;
    assert_eq!((&second["hands_deduped"], &second["cards_merged"]), (&json!(1), &json!(1)));
    assert_names_the_lost_player(&second["warnings"][0]);

    // The advice works: an alias with the hidden id has the hand that the nick alone does not.
    for (members, hands) in [(vec!["NickB"], 0), (vec!["NickB", "b2c3d4e5"], 1)] {
        let members: Vec<Value> =
            members.iter().map(|name| json!({ "room": "ggpoker", "player_name": name })).collect();
        let alias = post("/api/aliases", json!({ "name": "NickB", "members": members })).await;
        assert_eq!(alias["total_hands"], hands, "{alias}");
    }

    // The import page uses a background job; its card shows `warnings`.
    let this_db = json!({ "expected_db_uuid": get("/api/uploads").await["db_uuid"] });
    let undone = post(&format!("/api/uploads/{}/rollback", second["upload_id"]), this_db).await;
    assert_eq!(undone["rolled_back"], true, "{undone}");
    let started = post("/api/import/start", source("folderB", "NickB")).await;
    let job_route = format!("/api/import/jobs/{}", started["job_id"].as_str().unwrap());
    let mut job = Value::Null;
    for _ in 0..200 {
        job = get(&job_route).await;
        if job["status"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!((&job["status"], &job["cards_merged"]), (&json!("done"), &json!(1)));
    assert_names_the_lost_player(&job["warnings"][0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn showdown_copy_with_rename_hero_to_still_reports_hidden_seat() {
    let showdown = "\
Poker Hand #SG1052682509: Hold'em No Limit ($0.03/$0.06) - 2023/03/09 19:52:00
Table '1' 3-max Seat #1 is the button
Seat 1: <1> ($6.00 in chips)
Seat 2: c3d4e5f6 ($6.00 in chips)
Seat 3: <3> ($6.00 in chips)
c3d4e5f6: posts small blind $0.03
<3>: posts big blind $0.06
*** HOLE CARDS ***
Dealt to <1> <cards 1>
Dealt to c3d4e5f6 
Dealt to <3> <cards 3>
c3d4e5f6: folds
<1>: raises $0.09 to $0.15
<3>: calls $0.09
*** FLOP *** [Ah 7c 2d]
<3>: checks
<1>: checks
*** TURN *** [Ah 7c 2d] [5s]
<3>: checks
<1>: checks
*** RIVER *** [Ah 7c 2d 5s] [2c]
<3>: checks
<1>: checks
*** SHOWDOWN ***
<1>: shows [As Kd]
<3>: shows [Qh Qs]
<1> collected $0.33 from pot
*** SUMMARY ***
Total pot $0.33 | Rake $0.00 | Jackpot $0.00 | Bingo $0.00 | Fortune $0.00 | Tax $0.00
Board [Ah 7c 2d 5s 2c]
Seat 1: <1> (button) showed [As Kd] and won ($0.33)
Seat 2: c3d4e5f6 (small blind) folded before Flop
Seat 3: <3> (big blind) showed [Qh Qs] and lost
";
    let dir = std::env::temp_dir().join(format!("pd_srv_gg_showdown_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for (folder, seat_1, seat_3, cards_1, cards_3) in [
        ("folderA", "Hero", "b2c3d4e5", "[As Kd]", ""),
        ("folderB", "a1b2c3d4", "Hero", "", "[Qh Qs]"),
    ] {
        let file = dir.join(folder).join("GG20230309-1952 - 3max.txt");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let text = showdown
            .replace("<cards 1>", cards_1)
            .replace("<cards 3>", cards_3)
            .replace("<1>", seat_1)
            .replace("<3>", seat_3);
        fs::write(&file, text).unwrap();
        let f = fs::OpenOptions::new().write(true).open(&file).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(60)).unwrap();
    }

    // 1. Manual /api/import with rename_hero_to
    let state = state_with_db(&dir);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = build_router(state.clone());
    let srv = tokio::spawn(async move { axum::serve(listener, app).await });
    let client = reqwest::Client::new();
    let post = |route: &str, body: Value| {
        let request = client.post(format!("{base}{route}")).header("X-H2N5-Token", TOKEN).json(&body);
        async move { request.send().await.unwrap().json::<Value>().await.unwrap() }
    };
    let source = |folder: &str, nick: &str| {
        json!({ "path": dir.join(folder).display().to_string(), "rename_hero_to": nick })
    };
    let first = post("/api/import", source("folderA", "NickA")).await;
    assert_eq!((&first["hands_inserted"], &first["warnings"]), (&json!(1), &json!([])));
    let second = post("/api/import", source("folderB", "NickB")).await;
    assert_eq!((&second["hands_deduped"], &second["cards_merged"]), (&json!(1), &json!(0)));
    assert_names_the_lost_player(&second["warnings"][0]);
    srv.abort();

    // 2. Auto-import cycle with rename_hero_to
    let auto_dir = dir.join("auto_db");
    fs::create_dir_all(&auto_dir).unwrap();
    let auto_state = state_with_db(&auto_dir);
    let folder = |id: &str, name: &str, nick: &str| {
        json!({
            "id": id, "label": name, "path": dir.join(name).display().to_string(),
            "enabled": true, "store_raw_text": true, "target_db_path": null, "rename_hero_to": nick,
        })
    };
    let config = json!({
        "enabled": true, "poll_interval_secs": 15,
        "folders": [folder("a", "folderA", "NickA"), folder("b", "folderB", "NickB")],
    });
    auto_state
        .global_config
        .lock()
        .unwrap()
        .set_setting(SETTING_AUTO_IMPORT_CONFIG, &config.to_string())
        .unwrap();
    let auto_state_cl = auto_state.clone();
    let cycle = tokio::task::spawn_blocking(move || run_auto_import_cycle(&auto_state_cl, true))
        .await
        .unwrap();
    assert_eq!((cycle.hands_inserted, cycle.hands_deduped, cycle.cards_merged), (1, 1, 0));
    let status = auto_state.auto_import.status.lock().unwrap();
    let cards = serde_json::to_value(&status.folder_stats).unwrap();
    assert_names_the_lost_player(&cards["b"]["notice"]);
    let _ = fs::remove_dir_all(&dir);
}
