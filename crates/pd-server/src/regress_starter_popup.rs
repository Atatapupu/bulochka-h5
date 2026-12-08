use crate::handlers_popups::{
    add_stat_to_popup, create_starter_popup, get_popup, list_popups, update_custom_popup,
    AddStatToPopupRequest,
};
use crate::{ApiResult, AppState, ServerConfig};
use axum::extract::{Path, State};
use axum::Json;
use pd_h2n::{starter_stat, starter_text, ImportedPage, ImportedPopup};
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

#[tokio::test]
async fn add_stat_to_starter_popup_transitions_source_to_custom_and_survives_reinstall() {
    let (_g, state) = new_state("add_stat");
    let first = create_starter_popup(State(state.clone())).await.unwrap().0;
    assert_eq!(first.source, "starter");

    let add_res = add_stat_to_popup(
        State(state.clone()),
        Json(AddStatToPopupRequest {
            popup_id: Some(first.popup_id),
            new_popup_name: None,
            page_id: None,
            new_page_title: Some("Extra".to_string()),
            stat_id: "VPIP".to_string(),
            label: Some("My VPIP".to_string()),
            metric: None,
        }),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(add_res.popup_id, first.popup_id);
    assert_eq!(stored(&state, first.popup_id).source, "custom");

    let reinstall = create_starter_popup(State(state.clone())).await;
    assert_eq!(
        reinstall.err().expect("edited starter must not overwrite").status,
        axum::http::StatusCode::CONFLICT
    );
    let detail = get_popup(State(state.clone()), Path(first.popup_id)).await.unwrap().0;
    assert_eq!(detail.source, "custom");
    assert_eq!(detail.pages.len(), 3);
}

#[tokio::test]
async fn legacy_starter_with_added_cells_is_preserved_and_unedited_caches_under_new_updated_at() {
    let (_g, state) = new_state("legacy_cache");
    let make_cells = |n: usize| -> Vec<pd_h2n::ImportedCell> {
        (0..n)
            .map(|i| starter_text((i / 4) as u32, (i % 4) as u32, 1, &format!("c{i}"), false))
            .collect()
    };

    // Edited 2-page legacy starter (65 cells instead of 63) must NOT be wiped even when source == "starter".
    let edited_legacy = ImportedPopup {
        source_format: "starter_oss".to_string(),
        id: "starter-nlh".to_string(),
        name: "Edited Legacy Starter".to_string(),
        pages: vec![
            ImportedPage {
                id: "starter_preflop".to_string(),
                title: "Preflop".to_string(),
                tab_id: 1,
                rows: 17,
                cols: 8,
                cells: make_cells(65),
                ..Default::default()
            },
            ImportedPage {
                id: "starter_postflop".to_string(),
                title: "Postflop".to_string(),
                tab_id: 2,
                rows: 13,
                cols: 4,
                cells: make_cells(48),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let edited_id = {
        let mut cfg = state.global_config.lock().unwrap();
        cfg.create_popup(
            "Edited Legacy Starter",
            "starter",
            &serde_json::to_string(&edited_legacy).unwrap(),
            "{}",
        )
        .unwrap()
        .popup_id
    };

    // Unedited 2-page legacy starter (63 / 48) containing legacy `RFI_UTG`, created >1s earlier so upgrade bumps `updated_at`.
    let mut legacy_p0_cells = make_cells(63);
    legacy_p0_cells[0] = starter_stat(0, 0, "RFI_UTG", None);
    let unedited_legacy = ImportedPopup {
        source_format: "starter_oss".to_string(),
        id: "starter-nlh".to_string(),
        name: "Starter Demo (NLH)".to_string(),
        pages: vec![
            ImportedPage {
                id: "starter_preflop".to_string(),
                title: "Preflop".to_string(),
                tab_id: 1,
                rows: 16,
                cols: 8,
                cells: legacy_p0_cells,
                ..Default::default()
            },
            ImportedPage {
                id: "starter_postflop".to_string(),
                title: "Postflop".to_string(),
                tab_id: 2,
                rows: 13,
                cols: 4,
                cells: make_cells(48),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let unedited_rec = {
        let mut cfg = state.global_config.lock().unwrap();
        cfg.create_popup(
            "Starter Demo (NLH)",
            "starter",
            &serde_json::to_string(&unedited_legacy).unwrap(),
            "{}",
        )
        .unwrap()
    };
    let old_updated_at = unedited_rec.updated_at;
    std::thread::sleep(std::time::Duration::from_millis(1100));

    let list = list_popups(State(state.clone())).await.unwrap().0.popups;
    let edited_item = list.iter().find(|p| p.popup_id == edited_id).unwrap();
    assert_eq!(edited_item.page_count, 2, "edited starter must keep both pages");

    let upgraded_item = list.iter().find(|p| p.popup_id == unedited_rec.popup_id).unwrap();
    assert_eq!(upgraded_item.page_count, 2, "unedited legacy starter must upgrade to 2 clean pages");
    assert!(upgraded_item.updated_at > old_updated_at);

    let mcache = state.popup_meta_cache.lock().unwrap();
    assert!(
        mcache.contains_key(&(unedited_rec.popup_id, upgraded_item.updated_at)),
        "upgraded starter meta must be cached under post-upgrade updated_at"
    );
    assert!(
        !mcache.contains_key(&(unedited_rec.popup_id, old_updated_at)),
        "stale pre-upgrade key must not be cached"
    );

    // Check Starter Demo default metrics align with PopupEditor (`bb_per_100` / `ev_bb_per_100`)
    // and every bound stat cell belongs strictly to CORE_BUILTIN_STAT_IDS.
    drop(mcache);
    let starter_detail = get_popup(State(state.clone()), Path(unedited_rec.popup_id))
        .await
        .unwrap()
        .0;
    assert_eq!(starter_detail.pages.len(), 2);
    assert!(starter_detail.pages[0]
        .cells
        .iter()
        .any(|c| c.stat_id.as_deref() == Some("RFI_EP1")));
    assert!(starter_detail.pages[0]
        .cells
        .iter()
        .any(|c| c.stat_id.as_deref() == Some("RFI_EP2")));
    assert!(starter_detail.pages[0]
        .cells
        .iter()
        .any(|c| c.stat_id.as_deref() == Some("RFI_MP")));
    for removed in ["RFI_UTG", "RFI_UTG+1", "RFI_UTG+2"] {
        assert!(
            !starter_detail.pages[0]
                .cells
                .iter()
                .any(|c| c.stat_id.as_deref() == Some(removed)),
            "Starter Demo must not expose legacy {removed}"
        );
    }
    for sid in ["CBET_FLOP", "PROBE_RIVER", "FLOAT_RIVER"] {
        assert!(
            starter_detail.pages[1]
                .cells
                .iter()
                .any(|c| c.stat_id.as_deref() == Some(sid)),
            "expected {sid} on postflop page"
        );
    }
    for page in &starter_detail.pages {
        for cell in &page.cells {
            if let Some(ref sid) = cell.stat_id {
                assert!(
                    pd_stats::is_core_builtin_stat_id(sid),
                    "non-core stat {sid} found in Starter Demo"
                );
            }
        }
    }
    let bb_cell = starter_detail.pages[0]
        .cells
        .iter()
        .find(|c| c.stat_id.as_deref() == Some("BB_PER_100"))
        .expect("BB_PER_100 cell present");
    assert_eq!(bb_cell.metric, "bb_per_100");
    assert_eq!(bb_cell.style.decimals, Some(2));
    let ev_bb_cell = starter_detail.pages[0]
        .cells
        .iter()
        .find(|c| c.stat_id.as_deref() == Some("EV_BB_PER_100"))
        .expect("EV_BB_PER_100 cell present");
    assert_eq!(ev_bb_cell.metric, "ev_bb_per_100");
    assert_eq!(ev_bb_cell.style.decimals, Some(2));
}
