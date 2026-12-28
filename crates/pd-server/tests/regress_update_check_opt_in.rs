#![cfg(feature = "cloud")]
//! README: "Outbound HTTPS traffic happens only on explicit user action". The UI checks for updates on
//! startup when `auto_check_updates` is true, so a clean install must not say `true` by itself.

use pd_server::build_router;
use pd_server::state::{AppState, ServerConfig};
use serde_json::{json, Value};
use std::path::Path;

const TOKEN: &str = "update_opt_in";

/// Starts the program with this config file and returns the address of its updater API.
async fn start(config: &Path) -> String {
    let cfg = ServerConfig { host: "127.0.0.1".into(), port: 0, ..Default::default() };
    let state = AppState::new_with_config_path(cfg, config.to_path_buf()).unwrap();
    state.set_api_token(Some(TOKEN.to_string()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let updates = format!("http://{}/api/updates", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, build_router(state)).await });
    updates
}

async fn send(request: reqwest::RequestBuilder) -> Value {
    request.header("X-H2N5-Token", TOKEN).send().await.unwrap().json().await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_update_check_waits_for_the_users_answer() {
    let dir = std::env::temp_dir().join(format!("pd_srv_update_opt_in_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("config.sqlite");
    let client = reqwest::Client::new();

    let updates = start(&config).await;
    let status = send(client.get(format!("{updates}/status"))).await;
    assert_eq!(status["auto_check_updates"], Value::Null, "{status}");
    assert_eq!((&status["status"], &status["last_checked_at"]), (&json!("idle"), &Value::Null));

    for answer in [true, false] {
        let body = json!({ "auto_check_updates": answer });
        let saved = send(client.post(format!("{updates}/preferences")).json(&body)).await;
        assert_eq!(saved["auto_check_updates"], answer);
        // The answer outlives the program: it does not ask again.
        let restarted = start(&config).await;
        let status = send(client.get(format!("{restarted}/status"))).await;
        assert_eq!(status["auto_check_updates"], answer);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
