#![cfg(feature = "cloud")]
//! Every cut iPoker game gets its own quarantine entry, also when several games of one tournament
//! are cut: their records open with the same `<general>` block.

use pd_server::build_router;
use pd_server::state::{AppState, ServerConfig};
use serde_json::{json, Value};
use std::fs;

const TOKEN: &str = "ipoker_cut_games";

fn record(code: u64) -> String {
    format!(
        "<root>
<general>
  <client_version>26.7.1.14</client_version>
  <mode>real</mode>
  <gametype>Holdem NL</gametype>
  <tablename>Example Tournament, 900000002</tablename>
  <tournamentcurrency>EUR</tournamentcurrency>
  <currency>EUR</currency>
  <nickname>NickA</nickname>
  <tablesize>6</tablesize>
  <tournamentcode>900000002</tournamentcode>
  <tournamentname>Example Tournament</tournamentname>
  <buyin>€9 + €1</buyin>
</general>
<game gamecode=\"{code}\">
  <general>
   <startdate>2026-01-05 12:0{}:00</startdate>
   <smallblind>50</smallblind>
   <bigblind>100</bigblind>
   <ante>0</ante>
   <players>
    <player addon=\"0\" bet=\"100\" chips=\"10,000\" dealer=\"1\" name=\"PlayerB\" rebuy=\"0\" reg_code=\"\" seat=\"1\" win=\"0\"/>
    <player addon=\"0\" bet=\"100\" chips=\"10,000\" dealer=\"0\" name=\"NickA\" rebuy=\"0\" reg_code=\"1\" seat=\"2\" win=\"200\"/>
   </players>
  </general>
  <round no=\"0\">
   <action no=\"1\" player=\"PlayerB\" sum=\"50\" type=\"1\"/>
   <action no=\"2\" player=\"NickA\" sum=\"100\" type=\"2\"/>
  </round>
  <round no=\"1\">
   <cards player=\"PlayerB\" type=\"Pocket\">X X</cards>
   <cards player=\"NickA\" type=\"Pocket\">HQ SQ</cards>
   <action no=\"3\" player=\"PlayerB\" sum=\"50\" type=\"3\"/>
   <action no=\"4\" player=\"NickA\" sum=\"0\" type=\"4\"/>
  </round>
  <round no=\"2\">
   <cards type=\"Flop\">S7 C4 DJ</cards>
   <action no=\"5\" player=\"NickA\" sum=\"0\" type=\"4\"/>
   <action no=\"6\" player=\"PlayerB\" sum=\"0\" type=\"0\"/>
  </round>
 </game>
</root>
",
        code % 10
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_cut_game_has_its_own_quarantine_entry() {
    let dir = std::env::temp_dir().join(format!("pd_srv_ipoker_cut_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("900000002.xml");
    let file: String = (1..=7u64)
        .map(|n| {
            let record = record(9100000000 + n);
            match n {
                2 => record.split("<round no=\"2\">").next().unwrap().to_owned(),
                // These two end inside the number: before the quote that closes it.
                4 | 6 => record.split("\">\n  <general>").next().unwrap().to_owned(),
                _ => record,
            }
        })
        .collect();
    fs::write(&source, file).unwrap();

    let cfg = ServerConfig { host: "127.0.0.1".into(), port: 0, ..Default::default() };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    state.set_api_token(Some(TOKEN.to_string()));
    state.open_or_create_db(&dir.join("demo.pddb"), true, true).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}/api", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, build_router(state)).await });
    let client = reqwest::Client::new();
    let send = |request: reqwest::RequestBuilder| async move {
        let response = request.header("X-H2N5-Token", TOKEN).send().await.unwrap();
        response.json::<Value>().await.unwrap()
    };

    // The same file again adds neither hands nor quarantine entries.
    for (hands, cut_games) in [(4, 3), (0, 0)] {
        let body = json!({ "path": source.display().to_string() });
        let import = send(client.post(format!("{api}/import")).json(&body)).await;
        assert_eq!(import["hands_inserted"], hands, "{import}");
        assert_eq!(import["hands_quarantined"], cut_games, "{import}");
    }
    let quarantine = send(client.get(format!("{api}/quarantine"))).await;
    let entries = quarantine["items"].as_array().unwrap();
    for code in ["9100000002", "9100000004", "9100000006"] {
        let with_code = entries
            .iter()
            .filter(|entry| entry["raw_snippet"].as_str().unwrap().contains(code));
        assert_eq!(with_code.count(), 1, "{code}: {quarantine}");
    }
    assert_eq!(entries.len(), 3, "{quarantine}");
    let _ = fs::remove_dir_all(&dir);
}
