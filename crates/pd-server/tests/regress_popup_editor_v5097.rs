//! Regression tests for v5.0.97:
//! 1. H2N3 popup stat search indexes unplaced filters/expressions (`__h2n_defs__`)
//!    so `h2n_f_-257761586`, `h2n_f_2126479863`, and Cyrillic queries find them.
//! 2. Cross-popup stat search (`GET /api/popups/stats/search`) finds H2N3 stats across all popups.
//! 3. Assembling a mixed popup ("сборная солянка") from multiple source popups via
//!    `POST /api/popups` transitively hydrates needed filters/expressions and evaluates live.
//! 4. Custom expressions referencing `Value(h2n_f_-257761586)` resolve & evaluate outside popups.

use axum::extract::{Path as AxumPath, Query, State};
use axum::Json;
use pd_equity::classify::enrich_hand;
use pd_h2n::{
    ExpressionStatEntity, FilterEntity, ImportedCell, ImportedCellKind, ImportedPage,
    ImportedPopup, MultiEntityHeader, ResolvedCellStyle, StatisticalExpression,
};
use pd_model::canonicalize_and_verify;
use pd_parsers::parse_hand_auto;
use pd_server::dto::SubjectSpec;
use pd_server::handlers_popups::{
    create_custom_popup, evaluate_popup, get_popup_raw, list_popup_stats, search_all_popup_stats,
    EvaluatePopupRequest, GlobalPopupStatsSearchQuery, ListPopupStatsQuery, RawPopupQuery,
};
use pd_server::handlers_stats::{
    preview_stat, stats_by_player, upsert_custom_stat, PreviewStatRequest, StatsByPlayerRequest,
    UpsertCustomStatRequest,
};
use pd_server::state::{AppState, ServerConfig, POPUP_CACHE_CAP};
use std::path::PathBuf;
use std::sync::Arc;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn setup_test_state(tag: &str) -> (Arc<AppState>, TempDir) {
    let dir = std::env::temp_dir().join(format!(
        "pd_regress_popup_editor_v5097_{tag}_{}",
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

    let hh = "\
PokerStars Hand #1001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:00 UTC
Table 'T1' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Kd]
Alpha: raises $2.00 to $2.50
Bravo: folds
Uncalled bet ($1.50) returned to Alpha
Alpha collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0

PokerStars Hand #1002: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:01:00 UTC
Table 'T1' 6-max Seat #2 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Bravo: posts small blind $0.50
Alpha: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Bravo [Qc Jh]
Bravo: folds
Uncalled bet ($0.50) returned to Alpha
Alpha collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0
";
    let hands: Vec<_> = hh
        .split("\n\n")
        .enumerate()
        .map(|(i, raw_s)| {
            let mut ch = canonicalize_and_verify(
                parse_hand_auto(raw_s).unwrap(),
                (i + 1) as u64,
                1,
            )
            .unwrap();
            enrich_hand(&mut ch);
            ch
        })
        .collect();
    {
        let mut db = db_arc.write().unwrap();
        db.ingest_hands("sample.txt", hands, vec![]).unwrap();
    }
    (state, TempDir(dir))
}

fn preflop_raise_filter(id: i32, name: &str) -> FilterEntity {
    serde_json::from_value(serde_json::json!({
        "header": { "id": id, "name": name },
        "streets": [{
            "street": "PRE",
            "branches": [{
                "actions": [{ "action_type": "Raise", "is_players_action": true }]
            }]
        }]
    }))
    .unwrap()
}

fn cell(row: u32, col: u32, label: &str, content: ImportedCellKind) -> ImportedCell {
    ImportedCell {
        panel_idx: 0,
        row,
        col,
        row_span: 1,
        col_span: 1,
        label: Some(label.to_string()),
        content,
        style: ResolvedCellStyle::default(),
        color_ranges_dependency_id: None,
        assigned_popup_id: None,
        display_options: None,
    }
}

fn empty_popup(name: &str, pages: Vec<ImportedPage>) -> ImportedPopup {
    ImportedPopup {
        source_format: "h2n3".to_string(),
        layout_version: 2,
        id: name.to_string(),
        name: name.to_string(),
        pages,
        ..Default::default()
    }
}

fn insert_h2n_popup(state: &AppState, name: &str, popup: &ImportedPopup) -> i64 {
    let layout_json = serde_json::to_string(popup).unwrap();
    let mut cfg = state.global_config.lock().unwrap();
    cfg.create_popup(name, "h2n3", &layout_json, "{}").unwrap().popup_id
}

#[tokio::test(flavor = "multi_thread")]
async fn h2n_unplaced_filters_cyrillic_and_cross_popup_search_work() {
    let (state, _tmp) = setup_test_state("search");

    // Popup A places ONLY Expression 444444 (`4бет рейндж тотал`), while filter `-257761586`
    // (`h2n_f_-257761586`) and filter `2126479863` (`h2n_f_2126479863`) exist ONLY in `filters`
    // and are not placed directly on any grid cell.
    let mut pop_a = empty_popup(
        "H2N3 Popup A",
        vec![ImportedPage {
            id: "tab_a1".into(),
            title: "3Bet & 4Bet".into(),
            path: "3Bet & 4Bet".into(),
            tab_id: 1,
            rows: 3,
            cols: 3,
            background: None,
            theme: None,
            layout: None,
            panels: Vec::new(),
            cells: vec![cell(
                0,
                0,
                "4бет рейндж тотал",
                ImportedCellKind::ExpressionStat {
                    expression_id: 444444,
                    expression_name: Some("4бет рейндж тотал".into()),
                    formula: Some("Value(-257761586)".into()),
                    dependency_filter_ids: vec![-257761586],
                    resolved: true,
                },
            )],
        }],
    );
    pop_a.filters.insert(-257761586, preflop_raise_filter(-257761586, "Unplaced 4Bet Total Filter"));
    pop_a.filters.insert(2126479863, preflop_raise_filter(2126479863, "Unplaced Second Key Filter"));
    pop_a.expressions.insert(
        444444,
        ExpressionStatEntity {
            header: MultiEntityHeader {
                id: 444444,
                name: "4бет рейндж тотал".into(),
                ..Default::default()
            },
            expression: StatisticalExpression {
                formula: "Value(-257761586)".into(),
                filter_ids: vec![-257761586],
            },
            was_encrypted: false,
        },
    );
    let pop_a_id = insert_h2n_popup(&state, "H2N3 Popup A", &pop_a);

    let mut pop_b = empty_popup(
        "H2N3 Popup B",
        vec![ImportedPage {
            id: "tab_b1".into(),
            title: "Cbet".into(),
            path: "Cbet".into(),
            tab_id: 1,
            rows: 2,
            cols: 2,
            background: None,
            theme: None,
            layout: None,
            panels: Vec::new(),
            cells: vec![cell(
                0,
                0,
                "Placed Filter B",
                ImportedCellKind::FilterStat {
                    filter_id: 777777,
                    filter_name: Some("Placed Filter B".into()),
                    resolved: true,
                },
            )],
        }],
    );
    pop_b.filters.insert(777777, preflop_raise_filter(777777, "Placed Filter B"));
    let pop_b_id = insert_h2n_popup(&state, "H2N3 Popup B", &pop_b);

    // 1. Exact ID lookup returns unplaced `h2n_f_-257761586` FIRST inside Popup A.
    let res_f1 = list_popup_stats(
        State(state.clone()),
        AxumPath(pop_a_id),
        Query(ListPopupStatsQuery {
            q: Some("h2n_f_-257761586".into()),
            page_id: None,
            limit: Some(20),
            offset: Some(0),
        }),
    )
    .await
    .unwrap()
    .0;
    assert!(!res_f1.stats.is_empty(), "must find unplaced h2n_f_-257761586");
    assert_eq!(res_f1.stats[0].stat_id, "h2n_f_-257761586");
    assert_eq!(res_f1.stats[0].page_id, "__h2n_defs__");

    // 2. Numeric ID lookup finds `h2n_f_2126479863` FIRST.
    let res_f2 = list_popup_stats(
        State(state.clone()),
        AxumPath(pop_a_id),
        Query(ListPopupStatsQuery {
            q: Some("2126479863".into()),
            page_id: None,
            limit: Some(20),
            offset: Some(0),
        }),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(res_f2.stats.len(), 1);
    assert_eq!(res_f2.stats[0].stat_id, "h2n_f_2126479863");

    // 3. Case-insensitive Cyrillic query (`4БЕТ`) finds `"4бет рейндж тотал"` + its formula.
    let res_cyr = list_popup_stats(
        State(state.clone()),
        AxumPath(pop_a_id),
        Query(ListPopupStatsQuery {
            q: Some("4БЕТ".into()),
            page_id: None,
            limit: Some(20),
            offset: Some(0),
        }),
    )
    .await
    .unwrap()
    .0;
    assert!(
        res_cyr.stats.iter().any(|s| s.stat_id == "h2n_e_444444" && s.formula.as_deref() == Some("Value(-257761586)")),
        "Cyrillic search must find expression + formula: {:?}",
        res_cyr.stats.iter().map(|s| (&s.stat_id, &s.label)).collect::<Vec<_>>()
    );

    // 4. Cross-popup search excluding Popup B finds Popup A's `h2n_f_-257761586` with attribution.
    let global_res = search_all_popup_stats(
        State(state.clone()),
        Query(GlobalPopupStatsSearchQuery {
            q: Some("h2n_f_-257761586".into()),
            exclude_popup_id: Some(pop_b_id),
            limit: Some(20),
            offset: Some(0),
        }),
    )
    .await
    .unwrap()
    .0;
    assert!(!global_res.stats.is_empty());
    assert_eq!(global_res.stats[0].stat_id, "h2n_f_-257761586");
    assert_eq!(global_res.stats[0].source_popup_id, Some(pop_a_id));
    assert_eq!(global_res.stats[0].source_popup_name.as_deref(), Some("H2N3 Popup A"));
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_popup_assembly_hydrates_transitively_and_evaluates_live() {
    let (state, _tmp) = setup_test_state("hydrate");

    let mut pop_a = empty_popup(
        "Source Popup A",
        vec![ImportedPage {
            id: "a_p1".into(),
            title: "Tab From A".into(),
            path: "Tab From A".into(),
            tab_id: 1,
            rows: 2,
            cols: 2,
            background: None,
            theme: None,
            layout: None,
            panels: Vec::new(),
            cells: vec![cell(
                0,
                0,
                "4Bet Total",
                ImportedCellKind::ExpressionStat {
                    expression_id: 444444,
                    expression_name: Some("4Bet Total".into()),
                    formula: Some("Value(-257761586)".into()),
                    dependency_filter_ids: vec![-257761586],
                    resolved: true,
                },
            )],
        }],
    );
    pop_a.filters.insert(-257761586, preflop_raise_filter(-257761586, "Raise Filter A"));
    pop_a.expressions.insert(
        444444,
        ExpressionStatEntity {
            header: MultiEntityHeader {
                id: 444444,
                name: "4Bet Total".into(),
                ..Default::default()
            },
            expression: StatisticalExpression {
                formula: "Value(-257761586)".into(),
                filter_ids: vec![-257761586],
            },
            was_encrypted: false,
        },
    );
    let pop_a_id = insert_h2n_popup(&state, "Source Popup A", &pop_a);

    let mut pop_b = empty_popup(
        "Source Popup B",
        vec![ImportedPage {
            id: "b_p1".into(),
            title: "Tab From B".into(),
            path: "Tab From B".into(),
            tab_id: 1,
            rows: 2,
            cols: 2,
            background: None,
            theme: None,
            layout: None,
            panels: Vec::new(),
            cells: vec![cell(
                0,
                0,
                "Raise B",
                ImportedCellKind::FilterStat {
                    filter_id: 2126479863,
                    filter_name: Some("Raise B".into()),
                    resolved: true,
                },
            )],
        }],
    );
    pop_b.filters.insert(2126479863, preflop_raise_filter(2126479863, "Raise Filter B"));
    let pop_b_id = insert_h2n_popup(&state, "Source Popup B", &pop_b);

    // Save custom expression referencing h2n_f_-257761586.
    let custom_req: UpsertCustomStatRequest = serde_json::from_value(serde_json::json!({
        "stat_id": "MY_CUSTOM_H2N_EXPR",
        "name": "My Custom H2N Expr",
        "kind": "expression",
        "expression": {
            "formula": "Value(h2n_f_-257761586)"
        }
    }))
    .unwrap();
    let _ = upsert_custom_stat(State(state.clone()), Json(custom_req))
        .await
        .unwrap();

    // Evaluate custom expression outside popups via /api/stats/by-player (no popup_id!).
    let by_player = stats_by_player(
        State(state.clone()),
        Json(StatsByPlayerRequest {
            popup_id: None,
            stat_ids: vec!["MY_CUSTOM_H2N_EXPR".into()],
            min_hands: Some(1),
            player_ids: None,
            filter: None,
            limit: None,
            offset: None,
        }),
    )
    .await
    .unwrap()
    .0;
    let alpha_row = by_player.players.iter().find(|r| r.name == "Alpha").unwrap();
    let alpha_player_id = alpha_row.player_id;
    let alpha_val = alpha_row.stats["MY_CUSTOM_H2N_EXPR"].value.unwrap();
    assert!((alpha_val - 100.0).abs() < 0.01, "expected 100%, got {alpha_val}");

    // Create a brand-new "сборная солянка" popup with pages cloned from Popup A & Popup B
    // and NO filters/expressions in payload, passing h2n_source_popup_ids!
    let tab_from_a = ImportedPage {
        id: "mix_tab_1".into(),
        title: "Tab From A".into(),
        path: "Tab From A".into(),
        tab_id: 1,
        rows: 2,
        cols: 2,
        background: None,
        theme: None,
        layout: None,
        panels: Vec::new(),
        cells: pop_a.pages[0].cells.clone(),
    };
    let tab_from_b = ImportedPage {
        id: "mix_tab_2".into(),
        title: "Tab From B".into(),
        path: "Tab From B".into(),
        tab_id: 2,
        rows: 2,
        cols: 2,
        background: None,
        theme: None,
        layout: None,
        panels: Vec::new(),
        cells: pop_b.pages[0].cells.clone(),
    };
    let tab_manual = ImportedPage {
        id: "mix_tab_3".into(),
        title: "Manual Bind".into(),
        path: "Manual Bind".into(),
        tab_id: 3,
        rows: 2,
        cols: 2,
        background: None,
        theme: None,
        layout: None,
        panels: Vec::new(),
        cells: vec![
            cell(
                0,
                0,
                "Manual H2N",
                ImportedCellKind::BoundStat {
                    stat_key: "h2n_f_-257761586".into(),
                    display: Some("Manual H2N".into()),
                    display_metric: None,
                    ev_street: None,
                    omit_unit: false,
                },
            ),
            cell(
                0,
                1,
                "Custom Bound",
                ImportedCellKind::BoundStat {
                    stat_key: "MY_CUSTOM_H2N_EXPR".into(),
                    display: Some("Custom Bound".into()),
                    display_metric: None,
                    ev_street: None,
                    omit_unit: false,
                },
            ),
        ],
    };
    let mix_popup = empty_popup("Sbornaya Solyanka", vec![tab_from_a, tab_from_b, tab_manual]);
    let create_res = create_custom_popup(
        State(state.clone()),
        Json(serde_json::json!({
            "name": "Sbornaya Solyanka",
            "source": "custom",
            "h2n_source_popup_ids": [pop_a_id, pop_b_id],
            "popup": mix_popup
        })),
    )
    .await
    .unwrap()
    .0;
    assert!(
        create_res.warnings.is_empty(),
        "unexpected warnings on mixed popup create: {:?}",
        create_res.warnings
    );

    let new_id = create_res.popup.popup_id;
    let raw_saved = get_popup_raw(
        State(state.clone()),
        AxumPath(new_id),
        Query(RawPopupQuery { slim: Some("0".into()) }),
    )
    .await
    .unwrap()
    .0;
    assert!(raw_saved.popup.filters.contains_key(&-257761586));
    assert!(raw_saved.popup.filters.contains_key(&2126479863));
    assert!(raw_saved.popup.expressions.contains_key(&444444));

    let eval_req = EvaluatePopupRequest {
        subject: SubjectSpec::Player {
            player_id: alpha_player_id,
        },
        ..Default::default()
    };
    let eval_res = evaluate_popup(
        State(state.clone()),
        AxumPath(new_id),
        Some(Json(eval_req)),
    )
    .await
    .unwrap()
    .0;
    for cid in ["mix_tab_1:0:0", "mix_tab_2:0:0", "mix_tab_3:0:0", "mix_tab_3:0:1"] {
        let val = eval_res.cells.get(cid).and_then(|c| c.value);
        assert!(
            val.is_some_and(|v| (v - 100.0).abs() < 0.01),
            "expected cell {cid} == 100.0, got {:?}",
            eval_res.cells.get(cid)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn audit_v5097_preview_multihop_diagram_missing_expr_and_cache_cap() {
    let (state, _tmp) = setup_test_state("audit_fixes");

    // 1. Popup 1 owns filter `-257761586` (unplaced), an unbound PostflopDiagram (`filter_id = 0`),
    //    and an unresolvable/missing Expression `999001`.
    let mut pop1 = empty_popup(
        "Popup Audit Source",
        vec![ImportedPage {
            id: "audit_src_p1".into(),
            tab_id: 1,
            title: "Main".into(),
            path: "Main".into(),
            background: None,
            theme: None,
            layout: None,
            panels: vec![],
            rows: 1,
            cols: 2,
            cells: vec![cell(
                0,
                0,
                "Diagram Unbound",
                ImportedCellKind::PostflopDiagram {
                    filter_id: 0,
                    is_vertical: false,
                    show_percents: false,
                    show_hands_count: false,
                },
            )],
        }],
    );
    pop1.filters.insert(
        -257761586,
        preflop_raise_filter(-257761586, "4Bet Range Filter"),
    );
    pop1.expressions.insert(
        999001,
        ExpressionStatEntity {
            header: MultiEntityHeader {
                id: 999001,
                name: "Broken H2N Expr".into(),
                ..Default::default()
            },
            expression: StatisticalExpression {
                formula: "invalid_syntax_$$$_(((".into(),
                filter_ids: vec![777000111],
            },
            was_encrypted: false,
        },
    );
    let pop1_id = insert_h2n_popup(&state, "Popup Audit Source", &pop1);

    let by_player = stats_by_player(
        State(state.clone()),
        Json(StatsByPlayerRequest {
            popup_id: None,
            stat_ids: vec!["VPIP".into()],
            min_hands: Some(1),
            player_ids: None,
            filter: None,
            limit: None,
            offset: None,
        }),
    )
    .await
    .unwrap()
    .0;
    let alpha_player_id = by_player
        .players
        .iter()
        .find(|p| p.name == "Alpha")
        .unwrap()
        .player_id;

    // 1a. filter_id == 0 diagram is excluded from list_popup_stats, and broken expr `999001` is excluded.
    let list_res = list_popup_stats(
        State(state.clone()),
        AxumPath(pop1_id),
        Query(ListPopupStatsQuery {
            q: None,
            page_id: None,
            limit: Some(100),
            offset: None,
        }),
    )
    .await
    .unwrap()
    .0;
    assert!(
        !list_res.stats.iter().any(|s| s.stat_id == "h2n_f_0"),
        "filter_id=0 diagram must not leak h2n_f_0: {:?}",
        list_res.stats.iter().map(|s| &s.stat_id).collect::<Vec<_>>()
    );
    assert!(
        !list_res.stats.iter().any(|s| s.stat_id == "h2n_e_999001"),
        "uncompiled/missing expr must not be indexed: {:?}",
        list_res.stats.iter().map(|s| &s.stat_id).collect::<Vec<_>>()
    );
    assert!(list_res.stats.iter().any(|s| s.stat_id == "h2n_f_-257761586"));

    // 2. Unsaved expression formula in preview_stat referencing `h2n_f_-257761586` computes cleanly.
    let preview_req: PreviewStatRequest = serde_json::from_value(serde_json::json!({
        "subject": { "kind": "player", "player_id": alpha_player_id },
        "mode": "expression",
        "expression": {
            "formula": "Value(h2n_f_-257761586)"
        },
        "sample_limit": 5
    }))
    .unwrap();
    let preview_res = preview_stat(State(state.clone()), Json(preview_req))
        .await
        .unwrap()
        .0;
    assert_eq!(preview_res.stat.display, "100.00");
    assert!(
        preview_res.stat.value.is_some_and(|v| (v - 100.0).abs() < 0.01),
        "expected unsaved preview Value(h2n_f_-257761586) == 100.0, got {:?}",
        preview_res.stat
    );

    // 3. Multi-hop custom stat chain (CUSTOM_HOP_1 -> CUSTOM_HOP_2 -> h2n_f_-257761586)
    //    hydrates filter -257761586 when creating a new popup.
    let hop2_req: UpsertCustomStatRequest = serde_json::from_value(serde_json::json!({
        "stat_id": "CUSTOM_HOP_2",
        "name": "Hop 2",
        "kind": "expression",
        "expression": {
            "formula": "Value(h2n_f_-257761586)"
        }
    }))
    .unwrap();
    let _ = upsert_custom_stat(State(state.clone()), Json(hop2_req))
        .await
        .unwrap();
    let hop1_req: UpsertCustomStatRequest = serde_json::from_value(serde_json::json!({
        "stat_id": "CUSTOM_HOP_1",
        "name": "Hop 1",
        "kind": "expression",
        "expression": {
            "formula": "Value(CUSTOM_HOP_2)"
        }
    }))
    .unwrap();
    let _ = upsert_custom_stat(State(state.clone()), Json(hop1_req))
        .await
        .unwrap();

    let chained_popup = empty_popup(
        "Popup Multihop Chain",
        vec![ImportedPage {
            id: "hop_p1".into(),
            tab_id: 1,
            title: "Chain".into(),
            path: "Chain".into(),
            background: None,
            theme: None,
            layout: None,
            panels: vec![],
            rows: 1,
            cols: 2,
            cells: vec![
                cell(
                    0,
                    0,
                    "Hop 1",
                    ImportedCellKind::BoundStat {
                        stat_key: "CUSTOM_HOP_1".into(),
                        display: Some("Hop 1".into()),
                        display_metric: None,
                        ev_street: None,
                        omit_unit: false,
                    },
                ),
                cell(
                    0,
                    1,
                    "Zero Diag",
                    ImportedCellKind::PreflopDiagram {
                        filter_id: 0,
                        size_id: 0,
                    },
                ),
            ],
        }],
    );
    let created_chain = create_custom_popup(
        State(state.clone()),
        Json(serde_json::json!({
            "name": "Popup Multihop Chain",
            "source": "custom",
            "popup": chained_popup
        })),
    )
    .await
    .unwrap()
    .0;
    assert!(created_chain.warnings.is_empty(), "{:?}", created_chain.warnings);
    let raw_chain = get_popup_raw(
        State(state.clone()),
        AxumPath(created_chain.popup.popup_id),
        Query(RawPopupQuery { slim: Some("0".into()) }),
    )
    .await
    .unwrap()
    .0;
    assert!(
        raw_chain.popup.filters.contains_key(&-257761586),
        "multi-hop custom stat must hydrate filter -257761586 into popup filters"
    );
    assert!(!raw_chain.popup.filters.contains_key(&0));

    // 4. Create > POPUP_CACHE_CAP (18) extra popups, warm POPUP_CACHE_CAP entries in popup_cache,
    //    then run global search across all popups and verify popup_cache was NEVER evicted!
    let mut extra_ids = Vec::new();
    for idx in 1..=18 {
        let mut p = empty_popup(
            &format!("Bulk Search Popup {idx}"),
            vec![ImportedPage {
                id: format!("bulk_p_{idx}"),
                tab_id: 1,
                title: "Bulk".into(),
                path: "Bulk".into(),
                background: None,
                theme: None,
                layout: None,
                panels: vec![],
                rows: 1,
                cols: 1,
                cells: vec![cell(
                    0,
                    0,
                    &format!("Bulk Stat {idx}"),
                    ImportedCellKind::FilterStat {
                        filter_id: 60000 + idx,
                        filter_name: Some(format!("Bulk Stat {idx}")),
                        resolved: true,
                    },
                )],
            }],
        );
        p.filters.insert(
            60000 + idx,
            preflop_raise_filter(60000 + idx, &format!("Bulk Stat {idx}")),
        );
        let pid = insert_h2n_popup(&state, &format!("Bulk Search Popup {idx}"), &p);
        extra_ids.push(pid);
    }

    for &pid in extra_ids.iter().take(POPUP_CACHE_CAP) {
        let _ = state.load_cached_popup(pid).unwrap();
    }
    let warmed_keys: Vec<(i64, i64)> = {
        let cache = state.popup_cache.lock().unwrap();
        assert_eq!(cache.len(), POPUP_CACHE_CAP);
        cache.keys().copied().collect()
    };

    let search_res = search_all_popup_stats(
        State(state.clone()),
        Query(GlobalPopupStatsSearchQuery {
            q: Some("bulk stat".into()),
            exclude_popup_id: None,
            limit: Some(50),
            offset: None,
        }),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(search_res.total_matching, 18);

    {
        let cache = state.popup_cache.lock().unwrap();
        assert_eq!(cache.len(), POPUP_CACHE_CAP);
        for key in &warmed_keys {
            assert!(
                cache.contains_key(key),
                "search_all_popup_stats must not evict hot popup_cache entry {:?}",
                key
            );
        }
    }
    {
        let sc = state.popup_search_stats_cache.lock().unwrap();
        assert!(sc.len() >= 18);
    }
}
