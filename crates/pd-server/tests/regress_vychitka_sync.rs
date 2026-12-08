use pd_server::{build_router, AppState, ServerConfig};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn http(addr: SocketAddr, method: &str, path: &str, body: Option<&serde_json::Value>) -> (u16, serde_json::Value) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let payload = body.map(|v| serde_json::to_vec(v).unwrap());
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(p) = &payload {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", p.len()));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    if let Some(p) = &payload {
        s.write_all(p).await.unwrap();
    }
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let v = serde_json::from_slice(&raw[split + 4..]).unwrap_or(serde_json::Value::Null);
    (status, v)
}

// VYA-104: the first GET /mistakes after status=done fails with HTTP 500, later calls succeed.
#[tokio::test]
async fn failed_mistakes_download_is_not_stored_as_done_and_retry_stores_mistakes() {
    use axum::routing::get;
    let calls = Arc::new(AtomicU32::new(0));
    let calls_m = calls.clone();
    let fake = axum::Router::new()
        .route(
            "/api/v1/me",
            get(|| async {
                axum::Json(serde_json::json!({ "hands_left": 100, "eval_left": 10, "credits_balance": 10 }))
            }),
        )
        .route(
            "/api/v1/uploads/{id}",
            get(|axum::extract::Path(id): axum::extract::Path<String>| async move {
                axum::Json(serde_json::json!({
                    "id": id, "status": "done", "name": "regress", "hands": 1, "mistakes": 1, "charged": 1
                }))
            }),
        )
        .route(
            "/api/v1/uploads/{id}/mistakes",
            get(move || {
                let n = calls_m.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom".to_string());
                    }
                    let j = serde_json::json!({
                        "total": 1,
                        "size_lo": [0.25, 0.5],
                        "size_hi": [0.5, 0.75],
                        "mistakes": [{
                            "hand_id": "7700001001",
                            "zone": "<10%",
                            "hero_action": "check",
                            "models_consensus": "raise",
                            "hero_action_prob_avg": 0.06,
                            "hero_dec_index": 1,
                            "topic": "RvBB",
                            "decision": "cbet_ip",
                            "tournament_type": "mtt",
                            "bounty": false,
                            "spot": { "street": "flop", "pot_bb": 6.5, "to_call_bb": 0.0 },
                            "models": [
                                { "model": "Glum", "fold": 0.0, "check": 0.05, "call": 0.0, "raise": 0.95, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.75, 0.20] }
                            ]
                        }]
                    });
                    (axum::http::StatusCode::OK, j.to_string())
                }
            }),
        );
    let fl = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake_addr = fl.local_addr().unwrap();
    let fake_h = tokio::spawn(async move {
        let _ = axum::serve(fl, fake).await;
    });

    let dir = std::env::temp_dir().join(format!("regress_vychitka_sync_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = ServerConfig { host: "127.0.0.1".into(), port: 0, initial_db: None, ui_dist_dir: None, ..Default::default() };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    state.set_bound_port(addr.port());
    let app = build_router(state);
    let srv_h = tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });

    let (st, _) = http(addr, "POST", "/api/databases", Some(&serde_json::json!({
        "path": dir.join("t.pddb").display().to_string(), "create_if_missing": true, "activate": true
    }))).await;
    assert_eq!(st, 200);
    let (st, _) = http(addr, "POST", "/api/bulochka/connect", Some(&serde_json::json!({
        "api_key": "vyk_regress_key_0123456789abcdef", "base_url": format!("http://{fake_addr}")
    }))).await;
    assert_eq!(st, 200);

    // First sync: the mistakes download fails.
    let _ = http(addr, "POST", "/api/bulochka/vychitka/sync/up_regress", None).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let (_, ups) = http(addr, "GET", "/api/bulochka/vychitka/uploads", None).await;
    let done_after_failure = ups["uploads"].as_array().cloned().unwrap_or_default().iter().any(|u| u["status"] == "done");
    assert!(!done_after_failure, "upload must not be final 'done' without its mistakes: {ups}");

    // Retry (what the poller does on its next tick): mistakes are stored.
    let (st, rec) = http(addr, "POST", "/api/bulochka/vychitka/sync/up_regress", None).await;
    assert_eq!(st, 200);
    assert_eq!(rec["status"], "done");
    let (_, cab) = http(addr, "GET", "/api/bulochka/vychitka/mistakes?scope=cabinet&zone=all", None).await;
    assert_eq!(cab["items"].as_array().map(|a| a.len()), Some(1), "cabinet must hold the mistake after retry: {cab}");

    srv_h.abort();
    fake_h.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
