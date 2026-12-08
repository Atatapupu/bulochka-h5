use crate::handlers_research::{run_research_script, RunScriptRequest};
use crate::{AppState, ServerConfig};
use axum::extract::State;
use axum::Json;
use std::path::PathBuf;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// SPR-102: a script that saves more than 50 runs must have all of them reported and foldered.
#[tokio::test]
async fn run_script_reports_and_folders_every_new_run_beyond_fifty() {
    const N: usize = 60;
    let dir = std::env::temp_dir().join(format!(
        "pd_server_regress_new_runs_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = Dir(dir.clone());
    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    let db_path = dir.join("bulk.pddb");
    drop(pd_storage::Database::open_or_create(&db_path).unwrap());
    state.set_active_db(&db_path).unwrap();

    let py = dir.join("bulk.py");
    std::fs::write(
        &py,
        format!(
            r#"import os, sqlite3, json, time
conn = sqlite3.connect(os.path.join(os.environ["POKERDESK_DB"], "meta.sqlite"))
for i in range({N}):
    conn.execute(
        "INSERT INTO research_runs (title, kind, script_path, script_hash, params_json, payload_json, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        ("bulk-%02d" % i, "table", __file__, "h", "{{}}", json.dumps({{"rows": []}}), int(time.time()))
    )
conn.commit()
conn.close()
"#
        ),
    )
    .unwrap();

    let req = RunScriptRequest {
        script_path: py.display().to_string(),
        args: vec![],
        timeout_secs: Some(60),
        folder: Some("Bulk".into()),
        save_preset_name: None,
        save_preset_description: None,
        save_preset_folder: None,
    };
    let Json(resp) = run_research_script(State(state.clone()), Json(req))
        .await
        .unwrap_or_else(|_| panic!("run-script failed"));
    assert!(resp.success, "script failed: {}", resp.stderr);
    assert_eq!(resp.new_runs.len(), N, "every new run must be reported");
    assert!(resp.new_runs.iter().all(|r| r.folder == "Bulk"));

    let (_, db) = state.active_db().unwrap();
    let stored = db.read().unwrap().list_research_runs(None, 1000, 0).unwrap();
    assert_eq!(stored.len(), N);
    let foldered = stored.iter().filter(|r| r.folder == "Bulk").count();
    assert_eq!(foldered, N, "every new run must be moved to the folder");
}
