use crate::handlers_popups::{create_starter_popup, update_custom_popup};
use crate::{ApiResult, AppState, ServerConfig};
use axum::extract::{Path, State};
use axum::Json;
use std::path::PathBuf;
use std::sync::Arc;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn new_state(tag: &str) -> (Dir, Arc<AppState>) {
    let dir = std::env::temp_dir().join(format!(
        "pd_server_regress_starter_{tag}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let guard = Dir(dir.clone());
    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    (guard, state)
}

fn stored(state: &AppState, id: i64) -> pd_storage::PopupRecord {
    state
        .global_config
        .lock()
        .unwrap()
        .get_popup(id)
        .unwrap()
        .unwrap()
}

// SPR-2: edit the starter popup in place through the PUT handler.
async fn edit_first_page_title(state: &Arc<AppState>, id: i64, title: &str) {
    let mut layout: serde_json::Value =
        serde_json::from_str(&stored(state, id).layout_json).unwrap();
    layout["pages"][0]["title"] = serde_json::json!(title);
    let res: ApiResult<_> = update_custom_popup(State(state.clone()), Path(id), Json(layout)).await;
    assert!(res.is_ok(), "edit must succeed");
}

fn first_title(rec: &pd_storage::PopupRecord) -> String {
    let v: serde_json::Value = serde_json::from_str(&rec.layout_json).unwrap();
    v["pages"][0]["title"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn starter_reinstall_keeps_user_edited_popup_and_answers_conflict() {
    let (_g, state) = new_state("edited");
    let first = create_starter_popup(State(state.clone())).await.unwrap().0;
    edit_first_page_title(&state, first.popup_id, "MY EDITED PAGE").await;
    assert_eq!(stored(&state, first.popup_id).source, "custom");

    let again = create_starter_popup(State(state.clone())).await;
    let err = again.err().expect("reinstall over an edited popup must be refused");
    assert_eq!(err.status, axum::http::StatusCode::CONFLICT);

    let rec = stored(&state, first.popup_id);
    assert_eq!(rec.source, "custom");
    assert_eq!(first_title(&rec), "MY EDITED PAGE");
}

#[tokio::test]
async fn starter_reinstall_over_unedited_starter_still_works() {
    let (_g, state) = new_state("unedited");
    let first = create_starter_popup(State(state.clone())).await.unwrap().0;
    let again = create_starter_popup(State(state.clone())).await.unwrap().0;
    assert_eq!(again.popup_id, first.popup_id);
    assert_eq!(again.source, "starter");
}
