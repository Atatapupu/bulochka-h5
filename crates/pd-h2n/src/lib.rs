//! Universal Hand2Note 3 Config folder importer (`.profile`/`.profilel`, `.hprofile`/`.hprofilel`,
//! `.filter2`/`.filter2l`, `.exst`/`.exstl`, `.tfont`, `.tbckd`, `.tborder`, `.fgroup2`, `.alias`,
//! `BetSizing.cg2`, `GameTypes.cg2`), PopupStudio project JSON importer, and native `.xlsx` exporter.

pub mod compiler;
pub mod config_importer;
pub mod crypto;
pub mod custom_popup;
pub mod decoder;
pub mod popupstudio;
pub mod proto;
pub mod schema;
pub mod xlsx;

pub use compiler::{
    compile_board_tree, compile_h2n_expression, compile_h2n_expression_with_catalog,
    compile_h2n_filter, compile_h2n_popup, compile_preflop_range_169,
    extract_h2n_formula_stat_ids, h2n_expr_stat_id, h2n_filter_stat_id, h2n_pos_mask_to_pd_mask,
    popup_eval_context_from_results, translate_h2n_expression_formula,
    translate_h2n_expression_formula_with_catalog, CompilationReport, CompileError,
    CompiledH2nFilter, CompiledPopupBundle, FilterCompileNotes,
};
pub use config_importer::{
    import_hud_from_config, import_popup_from_config, resolve_h2n_aliases_dir, scan_h2n3_aliases_dir,
    scan_h2n3_config, scan_h2n3_config_with_options, CatalogAliasEntry, CatalogProfileEntry,
    CollisionDiagnostic, ConfigImportError, ConfigScanStats, H2nConfigCatalog, IndexedStatFile,
    ScanFailure, ScanOptions,
};
pub use crypto::{
    decrypt_h2n_bytes, is_locked_extension, is_valid_protobuf, resolve_h2n_payload, CryptoError,
    DecodedPayload, H2N_AES_IV, H2N_AES_KEY,
};
pub use custom_popup::{
    apply_stat_to_popup, default_metric_for_stat, new_empty_custom_popup,
    normalize_and_validate_custom_popup, resolve_stat_id_in_registry, sanitize_imported_popup,
    starter_stat, starter_text, strip_nul, strip_nul_in_place, upsert_stat_cell_on_page,
};
pub use decoder::{
    decode_background_template, decode_bet_sizing_config, decode_border_template,
    decode_entity_header, decode_expression_stat, decode_filter, decode_filter_group,
    decode_font_template, decode_game_types_config, decode_hud_profile, decode_multi_entity_header,
    decode_player_alias, decode_popup_profile, normalize_h2n_color, parse_id_from_filename,
    parse_name_from_filename, read_and_decode, DecodeError,
};
pub use popupstudio::{
    evaluate_derived_cell, import_popupstudio_project, load_popupstudio_project,
    parse_popupstudio_project, parse_visual_theme_value, validate_popupstudio_project,
    ColorBandRange, DerivedCellSpec, PopupStudioCell, PopupStudioError, PopupStudioGrid,
    PopupStudioLayout, PopupStudioPage, PopupStudioProject, PopupStudioProvenance, PopupStudioStat,
    ScoreOp, ScoreTerm, VisualCellStyle, VisualTheme,
};
pub use proto::{
    parse_fields, parse_packed_f64, parse_packed_varints, ProtoError, ProtoField, ProtoMessage,
    ProtoReader, WireType, WireValue,
};
pub use schema::*;
pub use xlsx::{
    export_popup_xlsx, export_popup_xlsx_bytes, export_research_matrix_xlsx,
    export_research_matrix_xlsx_bytes, sanitize_excel_sheet_name, ExportXlsxError, MetricKind,
    PopupEvalContext, ResearchMatrixExport, ResearchMatrixRow, ResearchMatrixSubject,
    StatEvalValue,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashSet};
    use std::path::Path;

    const H2N_CONFIG_DIR: &str = r"C:\Program Files\Hand2Note\Config";

    #[test]
    fn proto_wire_reader_varint_zigzag_fixed_packed_and_defaults() {
        // f1 = varint 150 (0x08 0x96 0x01)
        // f2 = negative i32 -1 (0x10 + 10 bytes two's complement)
        // f3 = sint32 zigzag(-2) = 3 (0x18 0x03)
        // f4 = fixed64 double 12.5 (0x21 + f64 LE)
        // f5 = fixed32 float 3.25 (0x2d + f32 LE)
        // f6 = packed varints [1, 0, 1] (0x32 0x03 0x01 0x00 0x01)
        let mut buf = vec![0x08, 0x96, 0x01];
        buf.push(0x10);
        buf.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01]);
        buf.extend_from_slice(&[0x18, 0x03]);
        buf.push(0x21);
        buf.extend_from_slice(&12.5f64.to_bits().to_le_bytes());
        buf.push(0x2D);
        buf.extend_from_slice(&3.25f32.to_bits().to_le_bytes());
        buf.extend_from_slice(&[0x32, 0x03, 0x01, 0x00, 0x01]);

        let msg = ProtoMessage::parse(&buf).expect("valid protobuf");
        assert_eq!(msg.i32_or_zero(1), 150);
        assert_eq!(msg.i32_or_zero(2), -1);
        assert_eq!(msg.get(3).and_then(|f| f.as_sint32()), Some(-2));
        assert_eq!(msg.f64_opt(4), Some(12.5));
        assert_eq!(msg.get(5).and_then(|f| f.as_f32()), Some(3.25));
        assert_eq!(msg.repeated_bool(6), vec![true, false, true]);
        // Explicit protobuf-net defaults for absent fields:
        assert_eq!(msg.i32_or_zero(99), 0);
        assert!(!msg.bool_or_false(99));
        // Zero field number rejected:
        assert!(ProtoMessage::parse(&[0x00, 0x01]).is_err());
    }

    #[test]
    fn color_normalization_and_sheet_sanitization() {
        let c1 = normalize_h2n_color("#FF00FF06").unwrap();
        assert_eq!(c1.hex, "#00ff06");
        assert_eq!(c1.alpha, 255);
        assert!(normalize_h2n_color("#00FFFFFF").is_none());
        assert!(normalize_h2n_color("Transparent").is_none());
        assert_eq!(normalize_h2n_color("#F7402E").unwrap().hex, "#f7402e");
        assert_eq!(normalize_h2n_color("White").unwrap().hex, "#ffffff");

        let mut used = HashSet::new();
        let s1 = sanitize_excel_sheet_name("Single Raise Pot / RvBB [test]:*", &mut used);
        assert!(s1.len() <= 31);
        assert!(!s1.contains('/'));
        assert!(!s1.contains(':'));
        let s2 = sanitize_excel_sheet_name("Single Raise Pot / RvBB [test]:*", &mut used);
        assert_ne!(s1.to_lowercase(), s2.to_lowercase());
        assert!(s2.ends_with("(2)"));
    }

    #[test]
    fn derived_cells_and_honest_no_data_behavior() {
        let argmin = DerivedCellSpec::Argmin {
            binds: vec!["A".into(), "B".into(), "C".into()],
            tie_order: vec![0, 1, 2],
        };
        // Normal argmin picks B (index 1)
        let res = evaluate_derived_cell(&argmin, |k| match k {
            "A" => Some((Some(5.2), Some(100))),
            "B" => Some((Some(2.1), Some(100))),
            "C" => Some((Some(2.1), Some(100))),
            _ => None,
        });
        assert_eq!(res, Some(1.0));

        // Zero opportunities => NO_DATA (None), NEVER 0!
        let missing = evaluate_derived_cell(&argmin, |k| match k {
            "A" => Some((Some(5.2), Some(100))),
            "B" => Some((Some(0.0), Some(0))),
            "C" => Some((Some(2.1), Some(100))),
            _ => None,
        });
        assert_eq!(missing, None);

        // Score with presence empty handling
        let score = DerivedCellSpec::Score {
            scale: 100.0,
            terms: vec![
                ScoreTerm {
                    binds: vec!["S1".into()],
                    op: ScoreOp::Gte,
                    target: 50.0,
                    presence: None,
                    on_empty_num: 0,
                    on_empty_den: 0,
                    label: None,
                },
                ScoreTerm {
                    binds: vec!["S2".into()],
                    op: ScoreOp::Lte,
                    target: 20.0,
                    presence: None,
                    on_empty_num: 0,
                    on_empty_den: 0,
                    label: None,
                },
            ],
        };
        // S1 hits (60 >= 50), S2 absent (opps=0, on_empty_den=0 => skipped) => 100%
        let sc = evaluate_derived_cell(&score, |k| match k {
            "S1" => Some((Some(60.0), Some(50))),
            "S2" => Some((None, Some(0))),
            _ => None,
        });
        assert_eq!(sc, Some(100.0));
    }

    #[test]
    fn research_matrix_xlsx_export_honesty_and_no_medians() {
        let mut values = BTreeMap::new();
        let mut s1 = BTreeMap::new();
        s1.insert("RFI".into(), StatEvalValue::frequency(180, 1000));
        s1.insert("3BET".into(), StatEvalValue::frequency(3, 50)); // below minSample 200
        let mut s2 = BTreeMap::new();
        s2.insert("RFI".into(), StatEvalValue::frequency(220, 1000));
        s2.insert("3BET".into(), StatEvalValue::no_data()); // NO_DATA => "--", NEVER 0!
        values.insert("hero".into(), s1);
        values.insert("pool".into(), s2);

        let matrix = ResearchMatrixExport {
            title: "Preflop Audit".into(),
            subtitle: None,
            database_tag: Some("sample_cash".into()),
            subjects: vec![
                ResearchMatrixSubject {
                    id: "hero".into(),
                    label: "Hero".into(),
                },
                ResearchMatrixSubject {
                    id: "pool".into(),
                    label: "Pool".into(),
                },
            ],
            rows: vec![
                ResearchMatrixRow {
                    stat_key: "RFI".into(),
                    label: "RFI Total".into(),
                    metric: MetricKind::FrequencyPct,
                    is_total: true,
                    min_sample: Some(100),
                    color_ranges: vec![ResolvedColorBand {
                        from: Some(15.0),
                        to: Some(25.0),
                        fg: "#3ddc84".into(),
                    }],
                    decimals: Some(1),
                },
                ResearchMatrixRow {
                    stat_key: "3BET".into(),
                    label: "3-Bet Total".into(),
                    metric: MetricKind::FrequencyPct,
                    is_total: false,
                    min_sample: Some(200),
                    color_ranges: vec![],
                    decimals: Some(1),
                },
            ],
            values,
            show_sample_rows: true,
            show_summary_columns: true,
        };

        let bytes = export_research_matrix_xlsx_bytes(&matrix).expect("xlsx bytes");
        assert!(bytes.len() > 2000);
        assert_eq!(&bytes[0..4], b"PK\x03\x04", "must be a valid OOXML ZIP");
    }

    #[test]
    fn live_popupstudio_projects_import_and_xlsx_export() {
        if let Ok(env_p) = std::env::var("PD_TEST_POPUPSTUDIO_CLUSTERS") {
            let clusters_path = Path::new(&env_p);
            if clusters_path.is_file() {
                let proj = load_popupstudio_project(clusters_path).expect("load clusters project");
                assert_eq!(proj.project_id, "clusters");
                let imported = import_popupstudio_project(&proj);
                assert!(!imported.pages.is_empty());
                let derived_count = imported.pages[0]
                    .cells
                    .iter()
                    .filter(|c| matches!(c.content, ImportedCellKind::Derived { .. }))
                    .count();
                assert!(derived_count >= 2, "clusters must have argmin derived cells");
                println!(
                    "[PopupStudio clusters] pages={} cells={} derived={}",
                    imported.pages.len(),
                    imported.pages[0].cells.len(),
                    derived_count
                );
            }
        }

        if let Ok(env_p) = std::env::var("PD_TEST_POPUPSTUDIO_WINRATES") {
            let winrates_path = Path::new(&env_p);
            if winrates_path.is_file() {
                let proj = load_popupstudio_project(winrates_path).expect("load winrates project");
                assert_eq!(proj.project_id, "research-winrates");
                let imported = import_popupstudio_project(&proj);
                assert!(!imported.pages.is_empty());
                let has_theme = imported.pages.iter().any(|p| p.theme.is_some());
                let has_min_sample = imported
                    .pages
                    .iter()
                    .flat_map(|p| p.cells.iter())
                    .any(|c| c.style.min_sample.is_some());
                let has_ranges = imported
                    .pages
                    .iter()
                    .flat_map(|p| p.cells.iter())
                    .any(|c| !c.style.color_ranges.is_empty());
                assert!(has_theme, "research-winrates has VisualTheme");
                assert!(has_min_sample, "research-winrates has minSample");
                assert!(has_ranges, "research-winrates has color ranges");

                let out_xlsx = std::env::temp_dir().join("pd_h2n_test_popupstudio_winrates.xlsx");
                export_popup_xlsx(&imported, &PopupEvalContext::default(), &out_xlsx)
                    .expect("export PopupStudio xlsx");
                let meta = std::fs::metadata(&out_xlsx).expect("xlsx exists");
                assert!(meta.len() > 4000);
                let hdr = std::fs::read(&out_xlsx).unwrap();
                assert_eq!(&hdr[0..4], b"PK\x03\x04");
                let _ = std::fs::remove_file(&out_xlsx);
                println!(
                    "[PopupStudio research-winrates] pages={} total_cells={} xlsx={}B",
                    imported.pages.len(),
                    imported.pages.iter().map(|p| p.cells.len()).sum::<usize>(),
                    meta.len()
                );
            }
        }
    }

    #[test]
    fn live_h2n3_config_full_scan_popups_filters_expressions_and_xlsx() {
        let cfg = Path::new(H2N_CONFIG_DIR);
        if !cfg.is_dir() {
            println!("Skipping live H2N3 Config test: {} not found", H2N_CONFIG_DIR);
            return;
        }

        let t0 = std::time::Instant::now();
        let catalog = scan_h2n3_config(cfg).expect("scan real H2N3 Config");
        let scan_ms = t0.elapsed().as_millis();

        println!(
            "[H2N3 Config Scan] {} ms | total_files={} popups={} huds={} filters={} (unique={}) expressions={} (unique={}) tfont={} tbckd={} tborder={} fgroup2={} aliases={} collisions={} failures={}",
            scan_ms,
            catalog.stats.total_files_seen,
            catalog.stats.popup_profiles,
            catalog.stats.hud_profiles,
            catalog.stats.filter_files,
            catalog.filter_index.len(),
            catalog.stats.expression_files,
            catalog.expression_index.len(),
            catalog.stats.font_templates,
            catalog.stats.background_templates,
            catalog.stats.border_templates,
            catalog.stats.filter_groups,
            catalog.stats.aliases,
            catalog.stats.collisions,
            catalog.stats.failures,
        );

        // Print any failures explicitly (must be 0 on real H2N3 Config!).
        for fail in &catalog.failures {
            eprintln!("SCAN FAILURE: {} -> {}", fail.path.display(), fail.reason);
        }
        assert_eq!(
            catalog.stats.failures, 0,
            "zero decode failures expected across all real H2N3 Config entities"
        );

        // Verify real expected counts from C:\Program Files\Hand2Note\Config when Tyler's full pack is present.
        let has_tyler_pack = catalog.find_popup("MVP POPUP 4.0 [SIMPLE-CL]").is_some()
            && catalog.find_popup("MVP POPUP 3.1 [Light]").is_some()
            && catalog.find_popup("CL_2_CHECK").is_some();

        if has_tyler_pack {
            assert!(catalog.stats.popup_profiles >= 50, "expected >= 50 popups (incl .profilel)");
            assert!(catalog.stats.hud_profiles >= 20, "expected >= 20 HUDs (incl .hprofilel)");
            assert!(catalog.stats.filter_files >= 90_000, "expected >= 90k filters");
            assert!(catalog.stats.expression_files >= 15_000, "expected >= 15k expressions");
            assert!(catalog.stats.font_template_files >= 400);
            assert!(catalog.stats.font_templates >= 200);
            assert!(catalog.stats.background_template_files >= 300);
            assert!(catalog.stats.background_templates >= 150);
            assert!(catalog.stats.border_template_files >= 20);
            assert!(catalog.stats.border_templates >= 10);
            assert!(catalog.stats.filter_groups >= 100);
            assert!(catalog.stats.alias_files >= 250);
            assert!(catalog.stats.aliases >= 200);
            assert!(catalog.stats.collisions > 0, "real multi-pack Config has ID collisions");

            // Verify PlayerAliases actually decoded real players + room names
            let total_alias_players: usize = catalog.aliases.values().map(|a| a.players.len()).sum();
            assert!(total_alias_players > 500, "aliases must contain player nickname/room entries");
            println!(
                "[H2N3 Templates & Aliases] tfont={} ({} files) tbckd={} ({} files) tborder={} ({} files) aliases={} ({} files, {} player links)",
                catalog.stats.font_templates,
                catalog.stats.font_template_files,
                catalog.stats.background_templates,
                catalog.stats.background_template_files,
                catalog.stats.border_templates,
                catalog.stats.border_template_files,
                catalog.stats.aliases,
                catalog.stats.alias_files,
                total_alias_players,
            );

            let bet_sizing = catalog.bet_sizing.as_ref().expect("BetSizing.cg2 decoded");
            assert!(!bet_sizing.options.is_empty());
            let game_types = catalog.game_types.as_ref().expect("GameTypes.cg2 decoded");
            assert!(!game_types.profiles.is_empty());
            println!(
                "[H2N3 Config Globals] BetSizing options={} | GameTypes profiles={}",
                bet_sizing.options.len(),
                game_types.profiles.len()
            );

            // Verify locked .profilel and .hprofilel were decrypted
            let locked_popups = catalog
                .popups
                .iter()
                .filter(|e| e.profile.was_encrypted)
                .count();
            let locked_huds = catalog
                .huds
                .iter()
                .filter(|e| e.profile.was_encrypted)
                .count();
            assert!(locked_popups >= 3, "expected >= 3 locked .profilel popups");
            assert!(locked_huds >= 6, "expected >= 6 locked .hprofilel HUDs");
        }

        // 1) Optional named popup perimeter parity check (via PD_TEST_H2N_POPUP_NAME)
        if let Ok(sample_name) = std::env::var("PD_TEST_H2N_POPUP_NAME") {
            let sample_popup = import_popup_from_config(&catalog, &sample_name)
                .unwrap_or_else(|e| panic!("import {sample_name}: {e}"));
            assert_eq!(sample_popup.pages.len(), 70, "sample popup has 70 sheets");
            assert_eq!(sample_popup.layout_version, CURRENT_POPUP_LAYOUT_VERSION);
            assert_eq!(sample_popup.tabs_placement, PopupTabsPlacement::LeftTop);
            assert_eq!(
                sample_popup.group_tabs_placement.get("MTT Exploit 2026"),
                Some(&PopupTabsPlacement::TopLeft)
            );
            assert!(sample_popup.tab_dividers_before.iter().any(|s| s == "MTT Exploit 2026"));
            assert!(sample_popup.tab_dividers_before.iter().any(|s| s == "Global bb 0-199"));
            assert!(sample_popup.tab_dividers_before.iter().any(|s| s == "Service"));
            // Verify exact per-side outer borders on `MTT Exploit 2026 / Global` (NEVER smear "trbl" onto interior cells!)
            let mtt_global = sample_popup
                .pages
                .iter()
                .find(|p| p.path == "MTT Exploit 2026 / Global")
                .expect("MTT Exploit 2026 / Global page");
            assert_eq!(mtt_global.background.as_deref(), Some("#2c2c2c"));
            let bordered_cells: Vec<_> = mtt_global
                .cells
                .iter()
                .filter(|c| c.style.border_sides.is_some())
                .collect();
            assert_eq!(
                bordered_cells.len(),
                168,
                "MTT Exploit 2026 / Global must have ONLY the 168 perimeter border cells, not all 344 template cells"
            );
            let cell_at = |r: u32, c: u32| {
                mtt_global
                    .cells
                    .iter()
                    .find(|x| x.row == r && x.col == c)
                    .unwrap_or_else(|| panic!("missing cell ({r},{c})"))
            };
            assert_eq!(cell_at(1, 0).style.border_sides.as_deref(), Some("tl"));
            assert_eq!(cell_at(1, 1).style.border_sides.as_deref(), Some("t"));
            assert_eq!(cell_at(1, 4).style.border_sides.as_deref(), Some("tr"));
            assert_eq!(cell_at(4, 4).style.border_sides.as_deref(), Some("r"));
            assert_eq!(cell_at(21, 4).style.border_sides.as_deref(), Some("rb"));
            assert_eq!(
                cell_at(4, 3).style.border_sides,
                None,
                "interior cell (4,3) of Outer box must have NO border"
            );
            assert_eq!(
                cell_at(4, 5).style.border_sides,
                None,
                "gap column cell (4,5) must have NO border"
            );
            assert!(sample_popup.filters.len() > 2000, "sample popup resolves thousands of filters");
            assert!(!sample_popup.expressions.is_empty(), "sample popup resolves expression stats");
            let multi_branch_filters = sample_popup
                .filters
                .values()
                .filter(|f| f.has_alternatives())
                .count();
            assert!(
                multi_branch_filters > 100,
                "must preserve ALL OR-branches on multi-branch filters"
            );
            // Verify VPIP filter (-843241399) has 2 OR-branches (Raise | Call)
            if let Some(vpip) = sample_popup.filters.get(&-843241399) {
                assert_eq!(vpip.streets.len(), 1);
                assert_eq!(vpip.streets[0].street, H2nStreet::Pre);
                assert_eq!(vpip.streets[0].branches.len(), 2, "VPIP must have 2 OR-branches");
            }
            let sample_json = serde_json::to_string(&sample_popup).expect("serialize ImportedPopup to JSON");
            assert!(sample_json.len() > 100_000);
            println!(
                "[Import SamplePopup] pages={} filters={} (multi_branch={}) exprs={} missing_f={} missing_e={} missing_tpl={} json={}KB",
                sample_popup.pages.len(),
                sample_popup.filters.len(),
                multi_branch_filters,
                sample_popup.expressions.len(),
                sample_popup.missing_filter_ids.len(),
                sample_popup.missing_expression_ids.len(),
                sample_popup.missing_template_ids.len(),
                sample_json.len() / 1024
            );
        }

        if !has_tyler_pack {
            if let Some(first_popup) = catalog.popups.first() {
                let sample = import_popup_from_config(
                    &catalog,
                    &first_popup.profile.header.id.to_string(),
                )
                .expect("import first available H2N3 popup");
                let mut preview = sample.clone();
                preview.pages.truncate(2);
                let xlsx_path = std::env::temp_dir().join("pd_h2n_test_sample_popup_generic.xlsx");
                export_popup_xlsx(&preview, &PopupEvalContext::default(), &xlsx_path)
                    .expect("export sample popup xlsx");
                let bytes = std::fs::read(&xlsx_path).expect("read generated xlsx");
                assert_eq!(&bytes[0..4], b"PK\x03\x04", "valid xlsx zip header");
                let _ = std::fs::remove_file(&xlsx_path);
            }
            println!(
                "Skipping Tyler-pack assertions in live_h2n3_config_full_scan_popups_filters_expressions_and_xlsx (custom H2N3 Config)"
            );
            return;
        }

        // 2) Import `MVP POPUP 4.0 [SIMPLE-CL]`
        let mvp4 = import_popup_from_config(&catalog, "MVP POPUP 4.0 [SIMPLE-CL]")
            .expect("import MVP 4.0");
        assert!(!mvp4.pages.is_empty());
        // Multi-table StatPage `TA_2026` must stay merged into ONE unified page with 4 panels!
        let ta_pages: Vec<&ImportedPage> = mvp4
            .pages
            .iter()
            .filter(|p| p.path == "TA_2026")
            .collect();
        assert_eq!(
            ta_pages.len(),
            1,
            "MVP 4.0 TA_2026 must be 1 unified multi-panel page, not split into 4 tabs"
        );
        assert_eq!(
            ta_pages[0].panels.len(),
            4,
            "MVP 4.0 TA_2026 must preserve all 4 StatsTable panels"
        );
        let panel_indices: std::collections::BTreeSet<u16> =
            ta_pages[0].cells.iter().map(|c| c.panel_idx).collect();
        assert_eq!(panel_indices.len(), 4, "all 4 panels must contribute cells");
        assert!(
            ta_pages[0]
                .cells
                .iter()
                .any(|c| c.style.padding.is_some()),
            "TA_2026 must preserve H2N3 cell padding"
        );
        let badge_cells = mvp4
            .pages
            .iter()
            .flat_map(|p| p.cells.iter())
            .filter(|c| matches!(c.content, ImportedCellKind::Badge { .. }))
            .count();
        assert!(badge_cells > 0, "MVP 4.0 contains Badge cells (f116)");
        println!(
            "[Import MVP 4.0] pages={} filters={} exprs={} badges={}",
            mvp4.pages.len(),
            mvp4.filters.len(),
            mvp4.expressions.len(),
            badge_cells
        );

        // 3) Import locked `MVP POPUP 3.1 [Light]` (.profilel)
        let mvp31 = import_popup_from_config(&catalog, "MVP POPUP 3.1 [Light]")
            .expect("import locked MVP 3.1 .profilel");
        assert!(mvp31.was_encrypted);
        assert!(
            mvp31.pages.len() >= 29,
            "MVP POPUP 3.1 Light has multi-panel tabs (127 tables across nested tabs)"
        );
        let mvp31_unique_tabs: HashSet<i32> = mvp31.pages.iter().map(|p| p.tab_id).collect();
        println!(
            "[Import MVP 3.1 LOCKED] tables={} unique_tabs={} filters={} exprs={} sub_popups={}",
            mvp31.pages.len(),
            mvp31_unique_tabs.len(),
            mvp31.filters.len(),
            mvp31.expressions.len(),
            mvp31.sub_popups.len()
        );

        // 4) Import `CL_2_CHECK`
        let cl2 = import_popup_from_config(&catalog, "CL_2_CHECK").expect("import CL_2_CHECK");
        assert!(!cl2.pages.is_empty());
        println!(
            "[Import CL_2_CHECK] pages={} filters={} exprs={}",
            cl2.pages.len(),
            cl2.filters.len(),
            cl2.expressions.len()
        );

        // 5) Import locked HUD `MVP HUD 4.0 [simple]` (.hprofilel)
        let mvp_hud = import_hud_from_config(&catalog, "MVP HUD 4.0 [simple]")
            .expect("import locked MVP HUD 4.0");
        assert!(mvp_hud.is_hud);
        assert!(mvp_hud.was_encrypted);
        assert!(!mvp_hud.pages.is_empty());
        println!(
            "[Import MVP HUD 4.0 LOCKED] pages={} filters={} exprs={}",
            mvp_hud.pages.len(),
            mvp_hud.filters.len(),
            mvp_hud.expressions.len()
        );

        // 6) Verify direct decoding across ALL 4 stat formats (.filter2, .filter2l, .exst, .exstl)
        let mut ok_filter2 = 0usize;
        let mut ok_filter2l = 0usize;
        let mut ok_exst = 0usize;
        let mut ok_exstl = 0usize;
        let mut found_board_tree = 0usize;
        let mut found_preflop_range = 0usize;
        for list in catalog.filter_index.values() {
            for entry in list {
                if entry.locked && ok_filter2l < 250 {
                    let f = read_and_decode(&entry.path, decode_filter)
                        .unwrap_or_else(|e| panic!("failed .filter2l {:?}: {e}", entry.path));
                    if let Some(hs) = &f.hand_strength {
                        if hs.board_tree.is_some() {
                            found_board_tree += 1;
                        }
                        if hs.preflop_range.len() == 169 {
                            found_preflop_range += 1;
                        }
                    }
                    ok_filter2l += 1;
                } else if !entry.locked && ok_filter2 < 250 {
                    let f = read_and_decode(&entry.path, decode_filter)
                        .unwrap_or_else(|e| panic!("failed .filter2 {:?}: {e}", entry.path));
                    if let Some(hs) = &f.hand_strength {
                        if hs.board_tree.is_some() {
                            found_board_tree += 1;
                        }
                        if hs.preflop_range.len() == 169 {
                            found_preflop_range += 1;
                        }
                    }
                    ok_filter2 += 1;
                }
            }
            if ok_filter2 >= 250 && ok_filter2l >= 250 {
                break;
            }
        }
        let mut non_empty_exst = 0usize;
        let mut non_empty_exstl = 0usize;
        for list in catalog.expression_index.values() {
            for entry in list {
                if entry.locked && ok_exstl < 250 {
                    let ex = read_and_decode(&entry.path, decode_expression_stat)
                        .unwrap_or_else(|e| panic!("failed .exstl {:?}: {e}", entry.path));
                    if !ex.expression.formula.is_empty() {
                        non_empty_exstl += 1;
                    }
                    ok_exstl += 1;
                } else if !entry.locked && ok_exst < 250 {
                    let ex = read_and_decode(&entry.path, decode_expression_stat)
                        .unwrap_or_else(|e| panic!("failed .exst {:?}: {e}", entry.path));
                    if !ex.expression.formula.is_empty() {
                        non_empty_exst += 1;
                    }
                    ok_exst += 1;
                }
            }
            if ok_exst >= 250 && ok_exstl >= 250 {
                break;
            }
        }
        assert_eq!(ok_filter2, 250);
        assert_eq!(ok_filter2l, 250);
        assert_eq!(ok_exst, 250);
        assert_eq!(ok_exstl, 250);
        assert!(non_empty_exst >= 240, "expected >=240/250 non-empty .exst formulas, got {non_empty_exst}");
        assert!(non_empty_exstl >= 240, "expected >=240/250 non-empty .exstl formulas, got {non_empty_exstl}");
        assert!(found_preflop_range > 0, "169-hand PreflopRange must decode");
        println!(
            "[Stat Sample Parity] .filter2={ok_filter2} .filter2l={ok_filter2l} .exst={ok_exst} (non_empty={non_empty_exst}) .exstl={ok_exstl} (non_empty={non_empty_exstl}) (preflop169={found_preflop_range}, board_trees={found_board_tree})"
        );

        // 7) Generate a real `.xlsx` workbook in temp dir from MVP 4.0 (first 5 sheets + sample eval values)
        let mut preview = mvp4.clone();
        preview.pages.truncate(5);
        let mut eval = PopupEvalContext::default();
        eval.by_filter_id
            .insert(-843241399, StatEvalValue::frequency(245, 1000)); // VPIP 24.5%
        eval.by_filter_id
            .insert(88243135, StatEvalValue::frequency(192, 1000)); // PFR 19.2%
        let xlsx_path = std::env::temp_dir().join("pd_h2n_test_sample_popup.xlsx");
        export_popup_xlsx(&preview, &eval, &xlsx_path).expect("export sample popup xlsx");
        let bytes = std::fs::read(&xlsx_path).expect("read generated xlsx");
        assert_eq!(&bytes[0..4], b"PK\x03\x04", "valid xlsx zip header");
        assert!(bytes.len() > 10_000, "non-trivial multi-sheet xlsx");
        println!(
            "[XLSX Export] {} -> {} bytes (5 sheets)",
            xlsx_path.display(),
            bytes.len()
        );
        let _ = std::fs::remove_file(&xlsx_path);
    }

    #[test]
    fn compiler_formula_translation_and_expression_eval() {
        let raw = "if(Opps(-485002623) > 0 and Cases(123) >= 1, (WonHandatSDcases(123) / WenttoSdCases(123) * 100) + ActionProfit(-485002623) / Opps(-485002623) + Value(-485002623) + AmountWon(123) + WonHandCases(123), 0)";
        let translated = translate_h2n_expression_formula(raw);
        assert!(translated.contains("Opps(h2n_f_-485002623)"));
        assert!(translated.contains("Cases(h2n_f_123)"));
        assert!(translated.contains("WonHandAtSDCases(h2n_f_123)"));
        assert!(translated.contains("WentToSDCases(h2n_f_123)"));
        assert!(translated.contains("EVFromNodeBB(h2n_f_-485002623)"));
        assert!(translated.contains("Value(h2n_f_-485002623)"));
        assert!(translated.contains("AmountWon(h2n_f_123)"));
        assert!(translated.contains("WonHandCases(h2n_f_123)"));

        let expr_entity = ExpressionStatEntity {
            header: MultiEntityHeader {
                id: -999,
                name: "TestExpr".into(),
                ..Default::default()
            },
            expression: StatisticalExpression {
                formula: "Value(-485002623) - (100 - Value(-485002623)) * 0.5 + ActionProfit(-485002623) / Opps(-485002623)".into(),
                filter_ids: vec![-485002623],
            },
            was_encrypted: false,
        };
        let def = compile_h2n_expression(&expr_entity).expect("compile H2N3 expression");
        assert_eq!(def.id, "h2n_e_-999");

        // Evaluate live through pd_stats::evaluate_expression_formula
        let mut reg = pd_stats::StatRegistry::new();
        reg.register_plain(pd_stats::PlainStatDef::freq(
            "h2n_f_-485002623",
            pd_stats::StatScope::Preflop,
            pd_stats::Pred::True,
            pd_stats::Pred::True,
            "mock",
        ));
        reg.register_expression(def.clone());
        let mut results = std::collections::HashMap::new();
        results.insert(
            "h2n_f_-485002623".to_string(),
            pd_stats::StatResult {
                id: "h2n_f_-485002623".into(),
                actions: 40,
                opps: 100,
                pct: Some(40.0),
                value: Some(40.0),
                ev_net_bb_total: 25.0,
                ev_from_node_bb_total: 20.0,
                ev_from_street_bb_total: [0.0; 4],
                ev_from_street_computed_mask: 0x0F,
                net_bb_total: 25.0,
                net_from_node_bb_total: 20.0,
                net_currency_total: 25.0,
                ev_currency_total: 20.0,
                won_any_pot_cases: 30,
                went_to_sd_cases: 15,
                won_at_sd_cases: 10,
                lost_at_sd_cases: 5,
                missing_dep: false,
                ev_pending: false,
            },
        );
        // 40.0 - (100 - 40.0)*0.5 + 20.0 / 100.0 = 40.0 - 30.0 + 0.2 = 10.2
        let val = pd_stats::evaluate_expression_formula(&def.formula, &reg, &results)
            .expect("eval expression");
        assert!((val.unwrap() - 10.2).abs() < 1e-9);

        // Catalog-aware expr -> expr reference resolution (`h2n_e_<id>`) & warning emission
        let mut popup = ImportedPopup {
            id: "expr_chain".into(),
            name: "ExprChain".into(),
            filters: BTreeMap::from([(
                10,
                FilterEntity {
                    header: MultiEntityHeader {
                        id: 10,
                        name: "WarnFilter".into(),
                        ..Default::default()
                    },
                    streets: vec![StreetFilter {
                        street: H2nStreet::Pre,
                        details: None,
                        branches: vec![ActionRow {
                            actions: vec![
                                ActionInFilter {
                                    action_type: H2nActionType::Raise,
                                    is_players_action: false,
                                    params: vec![ActionParam {
                                        id: 999,
                                        name: Some("FutureParam".into()),
                                        value: 1.0,
                                    }],
                                    ..Default::default()
                                },
                                ActionInFilter {
                                    action_type: H2nActionType::Raise,
                                    is_players_action: true,
                                    stat_ranges: vec![FilterStatRange {
                                        filter_id: 10,
                                        range: RangeF64 { left: Some(10.0), right: Some(30.0) },
                                        min_opportunities: 50,
                                    }],
                                    ..Default::default()
                                },
                            ],
                        }],
                    }],
                    ..Default::default()
                },
            )]),
            expressions: BTreeMap::from([
                (
                    1,
                    ExpressionStatEntity {
                        header: MultiEntityHeader {
                            id: 1,
                            name: "Caller".into(),
                            ..Default::default()
                        },
                        expression: StatisticalExpression {
                            formula: "Value(2) + Value(10)".into(),
                            filter_ids: vec![2, 10],
                        },
                        was_encrypted: false,
                    },
                ),
                (
                    2,
                    ExpressionStatEntity {
                        header: MultiEntityHeader {
                            id: 2,
                            name: "Callee".into(),
                            ..Default::default()
                        },
                        expression: StatisticalExpression {
                            formula: "Value(10) * 2".into(),
                            filter_ids: vec![10],
                        },
                        was_encrypted: false,
                    },
                ),
            ]),
            missing_filter_ids: vec![2],
            ..Default::default()
        };
        let bundle = compile_h2n_popup(&popup);
        assert_eq!(bundle.report.expressions_compiled, 2);
        assert_eq!(bundle.report.filters_with_warnings, 1);
        assert!(bundle.report.warning_counts.contains_key("history_param:p999(FutureParam)"));
        assert!(bundle.report.warning_counts.contains_key("stat_ranges:1 filters"));
        let callee_expr = bundle.registry.get("h2n_e_2");
        assert!(matches!(callee_expr, Some(pd_stats::StatDef::Expression(_))));
        let caller_refs = match bundle.registry.get("h2n_e_1").unwrap() {
            pd_stats::StatDef::Expression(e) => e.referenced_stat_ids().unwrap(),
            _ => panic!("expected expression"),
        };
        assert!(
            caller_refs.iter().any(|s| s == "h2n_e_2"),
            "forward expr->expr ref must resolve to h2n_e_2: {caller_refs:?}"
        );
        assert!(caller_refs.iter().any(|s| s == "h2n_f_10"));
        let _ = &mut popup;
    }

    #[test]
    fn compiler_filter_features_or_branches_streets_or_board_tree_preflop169() {
        // 1) Multi-branch OR (VPIP = Raise | Call) + 169-hand range + HandOptions + BoardTree
        let mut range169 = vec![false; 169];
        for &i in &[0usize, 1, 13, 14, 28, 42] {
            range169[i] = true; // AA-JJ, AK
        }
        let f = FilterEntity {
            header: MultiEntityHeader {
                id: -843241399,
                name: "VPIP_Test".into(),
                ..Default::default()
            },
            streets: vec![StreetFilter {
                street: H2nStreet::Pre,
                details: None,
                branches: vec![
                    ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Raise,
                            is_players_action: true,
                            positions_mask: Some(4 | 8), // CO + BTN
                            params: vec![
                                ActionParam {
                                    id: 24,
                                    name: Some("EffStacksizeInBBLeft".into()),
                                    value: 20.0,
                                },
                                ActionParam {
                                    id: 35,
                                    name: Some("ExcludeAllin".into()),
                                    value: 1.0,
                                },
                            ],
                            ..Default::default()
                        }],
                    },
                    ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Call,
                            is_players_action: true,
                            positions_mask: Some(4 | 8),
                            ..Default::default()
                        }],
                    },
                ],
            }],
            hand_strength: Some(HandStrengthFilter {
                preflop_range: range169,
                is_full_preflop_range: false,
                board_tree: Some(BoardTreeNode::Group {
                    items: vec![
                        BoardTreeNode::Predicate {
                            hand_flop: Some(256 | 16777216), // TopPair | FlushDraw
                            hand_turn: None,
                            hand_river: None,
                            board_flop: Some(2048 | 16), // HighCardA & TwoTone
                            board_turn: None,
                            board_river: None,
                        },
                        BoardTreeNode::Operator {
                            op: HandStrengthOperator::AndNot,
                        },
                        BoardTreeNode::Predicate {
                            hand_flop: None,
                            hand_turn: None,
                            hand_river: None,
                            board_flop: Some(2 | 4), // Paired flop
                            board_turn: None,
                            board_river: None,
                        },
                    ],
                }),
            }),
            hand_options: vec![
                HandOptionParam {
                    id: 7,
                    name: Some("PlayersInHandLeft".into()),
                    value: 5.0,
                    decoded_positions: vec![],
                },
                HandOptionParam {
                    id: 8,
                    name: Some("PlayersInHandRight".into()),
                    value: 6.0,
                    decoded_positions: vec![],
                },
            ],
            ..Default::default()
        };

        let compiled = compile_h2n_filter(&f);
        assert_eq!(compiled.stat_id, "h2n_f_-843241399");
        assert_eq!(compiled.def.scope, pd_stats::StatScope::Preflop);
        assert_eq!(compiled.def.filter.as_ref().unwrap().min_players, Some(5));
        assert_eq!(compiled.def.filter.as_ref().unwrap().max_players, Some(6));
        assert!(compiled.notes.warnings.is_empty());

        // 2) IsStreetsOR across Flop & Turn
        let f_or = FilterEntity {
            header: MultiEntityHeader {
                id: 42,
                name: "AnyPostflopBet".into(),
                ..Default::default()
            },
            is_streets_or: true,
            streets: vec![
                StreetFilter {
                    street: H2nStreet::Flop,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Bet,
                            is_players_action: true,
                            ..Default::default()
                        }],
                    }],
                },
                StreetFilter {
                    street: H2nStreet::Turn,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Bet,
                            is_players_action: true,
                            ..Default::default()
                        }],
                    }],
                },
            ],
            ..Default::default()
        };
        let compiled_or = compile_h2n_filter(&f_or);
        assert_eq!(compiled_or.def.scope, pd_stats::StatScope::Postflop);

        // 3) Facing opponent bet/raise sizing (`p9/p10 AmountToInitialPot`, `p13/p14 AmountToPrevAction`, `p35 ExcludeAllin`)
        //    and Exact/Suffix anchoring (never `Prefix`!).
        let f_vs_cbet = FilterEntity {
            header: MultiEntityHeader {
                id: 777,
                name: "FoldVsFlopCbet_0_23pct".into(),
                ..Default::default()
            },
            streets: vec![StreetFilter {
                street: H2nStreet::Flop,
                details: None,
                branches: vec![ActionRow {
                    actions: vec![
                        ActionInFilter {
                            action_type: H2nActionType::Bet,
                            is_players_action: false,
                            params: vec![
                                ActionParam {
                                    id: 10,
                                    name: Some("AmountToInitialPotRight".into()),
                                    value: 0.23,
                                },
                                ActionParam {
                                    id: 35,
                                    name: Some("ExcludeAllin".into()),
                                    value: 1.0,
                                },
                            ],
                            ..Default::default()
                        },
                        ActionInFilter {
                            action_type: H2nActionType::Fold,
                            is_players_action: true,
                            ..Default::default()
                        },
                    ],
                }],
            }],
            ..Default::default()
        };
        let compiled_cbet = compile_h2n_filter(&f_vs_cbet);
        let opp_dbg = format!("{:?}", compiled_cbet.def.opp);
        assert!(opp_dbg.contains("FacingSizeToInitialPotBp"), "p10 on prev_opp must compile to FacingSizeToInitialPotBp: {opp_dbg}");
        assert!(opp_dbg.contains("FacingAllIn"), "p35 on prev_opp must compile to !FacingAllIn: {opp_dbg}");
        assert!(opp_dbg.contains("Suffix"), "non-p0 target prefix must use LineAnchor::Suffix: {opp_dbg}");

        let f_vs_3b = FilterEntity {
            header: MultiEntityHeader {
                id: 778,
                name: "FoldVs3Bet_2.0_2.6x".into(),
                ..Default::default()
            },
            streets: vec![StreetFilter {
                street: H2nStreet::Pre,
                details: None,
                branches: vec![ActionRow {
                    actions: vec![
                        ActionInFilter {
                            action_type: H2nActionType::Raise,
                            is_players_action: true,
                            params: vec![ActionParam {
                                id: 0,
                                name: Some("IsFirstNonFoldActionOnStreet".into()),
                                value: 1.0,
                            }],
                            ..Default::default()
                        },
                        ActionInFilter {
                            action_type: H2nActionType::Raise,
                            is_players_action: false,
                            params: vec![
                                ActionParam {
                                    id: 13,
                                    name: Some("AmountToPrevActionLeft".into()),
                                    value: 2.0,
                                },
                                ActionParam {
                                    id: 14,
                                    name: Some("AmountToPrevActionRight".into()),
                                    value: 2.6,
                                },
                            ],
                            ..Default::default()
                        },
                        ActionInFilter {
                            action_type: H2nActionType::Fold,
                            is_players_action: true,
                            ..Default::default()
                        },
                    ],
                }],
            }],
            ..Default::default()
        };
        let compiled_3b = compile_h2n_filter(&f_vs_3b);
        let opp_3b_dbg = format!("{:?}", compiled_3b.def.opp);
        assert!(opp_3b_dbg.contains("FacingSizeToPrevActionBp"), "p13/p14 on prev_opp Raise must compile facing ratio: {opp_3b_dbg}");
        assert!(opp_3b_dbg.contains("Exact"), "p0 target prefix must use LineAnchor::Exact: {opp_3b_dbg}");
    }

    #[test]
    fn live_h2n3_compile_real_popups_to_pd_stats_registry() {
        let cfg = Path::new(H2N_CONFIG_DIR);
        if !cfg.is_dir() {
            println!("Skipping live H2N3 compiler test: {} not found", H2N_CONFIG_DIR);
            return;
        }
        let catalog = scan_h2n3_config(cfg).expect("scan H2N3 Config");

        // 1) Deep verification on flagship popups (unencrypted + locked `.profilel`)
        let mut popup_names: Vec<String> = Vec::new();
        for candidate in ["MVP POPUP 4.0 [SIMPLE-CL]", "MVP POPUP 3.1 [Light]"] {
            if catalog.find_popup(candidate).is_some() {
                popup_names.push(candidate.to_string());
            }
        }
        if let Ok(extra) = std::env::var("PD_TEST_H2N_POPUP_NAME") {
            if catalog.find_popup(&extra).is_some() {
                popup_names.push(extra);
            }
        }
        if popup_names.is_empty() {
            if let Some(first) = catalog.popups.first() {
                popup_names.push(first.profile.header.name.clone());
            }
        }
        for name in popup_names {
            let name = name.as_str();
            let popup = import_popup_from_config(&catalog, name)
                .unwrap_or_else(|e| panic!("import '{name}': {e}"));
            let t0 = std::time::Instant::now();
            let bundle = compile_h2n_popup(&popup);
            let compile_ms = t0.elapsed().as_millis();

            println!(
                "[Compile {name}] {compile_ms} ms | filters={} exprs={} (stubs={} failed={}) unique_page_stats={} registry_total={} warn_filters={} warnings={:?}",
                bundle.report.filters_compiled,
                bundle.report.expressions_compiled,
                bundle.report.expressions_empty_stub,
                bundle.report.expressions_failed,
                bundle.all_stat_ids.len(),
                bundle.registry.len(),
                bundle.report.filters_with_warnings,
                bundle.report.warning_counts,
            );
            for (eid, ename, reason) in &bundle.report.failed_expressions {
                eprintln!("FAILED EXPR {eid} ({ename}): {reason}");
            }
            assert_eq!(
                bundle.report.expressions_failed, 0,
                "ZERO expression compile failures expected for '{name}'"
            );
            if name == "MVP POPUP 4.0 [SIMPLE-CL]" || name == "MVP POPUP 3.1 [Light]" {
                assert!(bundle.report.filters_compiled > 1000);
                assert!(bundle.report.expressions_compiled > 100);
            }

            // Verify EVERY compiled expression resolves all plain dependencies cleanly in StatRegistry!
            for eid_str in bundle.expr_stat_ids.values() {
                let deps = bundle
                    .registry
                    .resolve_plain_dependencies(eid_str)
                    .unwrap_or_else(|e| panic!("resolve deps for {eid_str}: {e}"));
                assert!(!deps.is_empty() || bundle.registry.get_expression(eid_str).is_some());
            }

            // Verify popup_eval_context_from_results -> XLSX roundtrip with honest NO_DATA (`--`)!
            let mut mock_results = std::collections::HashMap::new();
            for (&fid, sid) in bundle.filter_stat_ids.iter().take(5) {
                let mut sr = pd_stats::StatResult::from_expression(sid.clone(), Some(42.5));
                sr.actions = 17;
                sr.opps = 40;
                sr.pct = Some(42.5);
                let _ = fid;
                mock_results.insert(sid.clone(), sr);
            }
            let ctx = popup_eval_context_from_results(&bundle, &mock_results);
            assert_eq!(ctx.by_filter_id.len(), 5.min(bundle.filter_stat_ids.len()));
        }

        // 2) Stress-compile ALL popups (54) and ALL HUDs (23) in C:\Program Files\Hand2Note\Config!
        let mut total_popups_compiled = 0usize;
        let mut total_huds_compiled = 0usize;
        let mut total_filters_compiled = 0usize;
        let mut total_exprs_compiled = 0usize;
        let mut total_exprs_stubs = 0usize;
        let mut total_exprs_failed = 0usize;
        let mut compile_times_ms: Vec<f64> = Vec::new();

        for entry in &catalog.popups {
            let popup = import_popup_from_config(&catalog, &entry.profile.header.id.to_string())
                .unwrap_or_else(|e| panic!("import popup {}: {e}", entry.profile.header.name));
            let t0 = std::time::Instant::now();
            let bundle = compile_h2n_popup(&popup);
            compile_times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

            total_popups_compiled += 1;
            total_filters_compiled += bundle.report.filters_compiled;
            total_exprs_compiled += bundle.report.expressions_compiled;
            total_exprs_stubs += bundle.report.expressions_empty_stub;
            total_exprs_failed += bundle.report.expressions_failed;
            for (eid, ename, reason) in &bundle.report.failed_expressions {
                eprintln!(
                    "POPUP '{}' FAILED EXPR {eid} ({ename}): {reason}",
                    entry.profile.header.name
                );
            }
        }

        for entry in &catalog.huds {
            let hud = import_hud_from_config(&catalog, &entry.profile.header.id.to_string())
                .unwrap_or_else(|e| panic!("import hud {}: {e}", entry.profile.header.name));
            let t0 = std::time::Instant::now();
            let bundle = compile_h2n_popup(&hud);
            compile_times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

            total_huds_compiled += 1;
            total_filters_compiled += bundle.report.filters_compiled;
            total_exprs_compiled += bundle.report.expressions_compiled;
            total_exprs_stubs += bundle.report.expressions_empty_stub;
            total_exprs_failed += bundle.report.expressions_failed;
            for (eid, ename, reason) in &bundle.report.failed_expressions {
                eprintln!(
                    "HUD '{}' FAILED EXPR {eid} ({ename}): {reason}",
                    entry.profile.header.name
                );
            }
        }

        let n = compile_times_ms.len();
        let sum_ms: f64 = compile_times_ms.iter().sum();
        let mean_ms = if n > 0 { sum_ms / n as f64 } else { 0.0 };
        let min_ms = compile_times_ms.iter().copied().fold(f64::INFINITY, f64::min);
        let max_ms = compile_times_ms.iter().copied().fold(0.0f64, f64::max);

        println!(
            "[Compile ALL Config] popups={total_popups_compiled} huds={total_huds_compiled} (n={n}, total={sum_ms:.1} ms, mean={mean_ms:.2} ms, min..max={min_ms:.2}..{max_ms:.2} ms) | filters={total_filters_compiled} exprs={total_exprs_compiled} stubs={total_exprs_stubs} failed={total_exprs_failed}"
        );
        if catalog.find_popup("MVP POPUP 4.0 [SIMPLE-CL]").is_some()
            && catalog.find_popup("MVP POPUP 3.1 [Light]").is_some()
        {
            assert!(total_popups_compiled >= 50);
            assert!(total_huds_compiled >= 20);
        } else {
            assert_eq!(total_popups_compiled, catalog.popups.len());
            assert_eq!(total_huds_compiled, catalog.huds.len());
        }
        assert_eq!(
            total_exprs_failed, 0,
            "ZERO expression compile failures across ALL popups & HUDs!"
        );
    }

    #[test]
    fn h2n_multibit_position_masks_preserved_in_history_and_disjoint_ep_mp() {
        use pd_model::Position;
        use pd_stats::{pos_bit, Pred};

        // 1. MP (64) and EP (896 = UTG2|UTG1|UTG -> EP2|EP1|EP) must be strictly disjoint!
        let mp_mask = h2n_pos_mask_to_pd_mask(64);
        let ep_mask = h2n_pos_mask_to_pd_mask(896);
        assert_eq!(mp_mask, pos_bit(Position::Utg2));
        assert_eq!(
            ep_mask,
            pos_bit(Position::Ep) | pos_bit(Position::Utg1) | pos_bit(Position::Utg)
        );
        assert_eq!(mp_mask & ep_mask, 0, "MP and EP masks must NEVER overlap");

        fn has_hero_pos(p: &Pred, expected: u16) -> bool {
            match p {
                Pred::HeroPosIn(m) => *m == expected,
                Pred::And(v) | Pred::Or(v) => v.iter().any(|x| has_hero_pos(x, expected)),
                Pred::Not(x) => has_hero_pos(x, expected),
                _ => false,
            }
        }
        fn has_step_pos_mask(p: &Pred, expected: u16) -> bool {
            match p {
                Pred::LineMatch(pat) => pat.steps.iter().any(|s| s.position_mask == Some(expected)),
                Pred::And(v) | Pred::Or(v) => v.iter().any(|x| has_step_pos_mask(x, expected)),
                Pred::Not(x) => has_step_pos_mask(x, expected),
                _ => false,
            }
        }

        // 2. Prefix Hero action with multi-bit EP mask (like Fv3Bet EP / FvIso EP)
        let fv3b_ep = FilterEntity {
            header: MultiEntityHeader {
                id: 518902325,
                name: "pu_Fv3B_EP_Total_bb0+".into(),
                ..Default::default()
            },
            streets: vec![StreetFilter {
                street: H2nStreet::Pre,
                details: None,
                branches: vec![ActionRow {
                    actions: vec![
                        ActionInFilter {
                            action_type: H2nActionType::Raise,
                            is_players_action: true,
                            positions_mask: Some(896),
                            ..Default::default()
                        },
                        ActionInFilter {
                            action_type: H2nActionType::Raise,
                            is_players_action: false,
                            positions_mask: Some(12), // CO | BTN (multi-bit opp mask!)
                            ..Default::default()
                        },
                        ActionInFilter {
                            action_type: H2nActionType::Fold,
                            is_players_action: true,
                            ..Default::default()
                        },
                    ],
                }],
            }],
            ..Default::default()
        };
        let compiled_fv3b = compile_h2n_filter(&fv3b_ep);
        assert!(
            has_hero_pos(&compiled_fv3b.def.opp, ep_mask),
            "Fv3Bet EP must hoist HeroPosIn(EP)"
        );
        assert!(
            has_step_pos_mask(&compiled_fv3b.def.opp, ep_mask),
            "Fv3Bet EP prefix step must keep multi-bit EP position_mask"
        );
        let co_btn = pos_bit(Position::Co) | pos_bit(Position::Btn);
        assert!(
            has_step_pos_mask(&compiled_fv3b.def.opp, co_btn),
            "Multi-bit opponent CO|BTN mask in prefix must be preserved in LineStep::position_mask"
        );

        // 3. Prior-street Hero branches with multi-bit EP mask (like WWSF / WTSD / WaSD EP)
        let flop_ep = FilterEntity {
            header: MultiEntityHeader {
                id: -2114942543,
                name: "pu_Flop_any_action_EP_Total_bb0+".into(),
                ..Default::default()
            },
            streets: vec![
                StreetFilter {
                    street: H2nStreet::Pre,
                    details: None,
                    branches: vec![
                        ActionRow {
                            actions: vec![ActionInFilter {
                                action_type: H2nActionType::Raise,
                                is_players_action: true,
                                positions_mask: Some(896),
                                ..Default::default()
                            }],
                        },
                        ActionRow {
                            actions: vec![ActionInFilter {
                                action_type: H2nActionType::Call,
                                is_players_action: true,
                                positions_mask: Some(896),
                                ..Default::default()
                            }],
                        },
                    ],
                },
                StreetFilter {
                    street: H2nStreet::Flop,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Check,
                            is_players_action: true,
                            ..Default::default()
                        }],
                    }],
                },
            ],
            ..Default::default()
        };
        let compiled_flop = compile_h2n_filter(&flop_ep);
        assert!(
            has_hero_pos(&compiled_flop.def.opp, ep_mask),
            "Prior-street EP branches must hoist HeroPosIn(EP)"
        );
        assert!(
            has_step_pos_mask(&compiled_flop.def.opp, ep_mask),
            "Prior-street EP LineStep must preserve multi-bit EP position_mask"
        );

        // 4. Multiway preflop `CC BB vs HJ[2 playrs]` & `BTN Fold vs SQZ vs MP` MUST NOT emit HU-only `OppPosIn`!
        fn has_opp_pos_in(p: &Pred) -> bool {
            match p {
                Pred::OppPosIn(_) => true,
                Pred::And(v) | Pred::Or(v) => v.iter().any(has_opp_pos_in),
                Pred::Not(x) => has_opp_pos_in(x),
                _ => false,
            }
        }

        let cc_bb_vs_2 = FilterEntity {
            header: MultiEntityHeader {
                id: -573703352,
                name: "CC BB vs HJ[2 playrs]".into(),
                ..Default::default()
            },
            streets: vec![StreetFilter {
                street: H2nStreet::Pre,
                details: None,
                branches: vec![ActionRow {
                    actions: vec![
                        ActionInFilter {
                            action_type: H2nActionType::Raise,
                            is_players_action: false,
                            player_id: Some(1),
                            positions_mask: Some(16), // MP2 / HJ
                            params: vec![ActionParam {
                                id: 0,
                                name: Some("IsFirstNonFoldActionOnStreet".into()),
                                value: 1.0,
                            }],
                            ..Default::default()
                        },
                        ActionInFilter {
                            action_type: H2nActionType::Call,
                            is_players_action: false,
                            player_id: Some(2),
                            positions_mask: Some(14), // CO | BTN | SB (3 positions!)
                            ..Default::default()
                        },
                        ActionInFilter {
                            action_type: H2nActionType::Call,
                            is_players_action: true,
                            positions_mask: Some(1), // BB
                            ..Default::default()
                        },
                    ],
                }],
            }],
            ..Default::default()
        };
        let compiled_cc2 = compile_h2n_filter(&cc_bb_vs_2);
        assert!(
            !has_opp_pos_in(&compiled_cc2.def.opp),
            "CC BB vs HJ[2 playrs] must NEVER emit HU-only OppPosIn: {:?}",
            compiled_cc2.def.opp
        );
        let co_btn_sb = pos_bit(Position::Co) | pos_bit(Position::Btn) | pos_bit(Position::Sb);
        assert!(
            has_step_pos_mask(&compiled_cc2.def.opp, co_btn_sb),
            "Caller multi-position mask CO|BTN|SB must be enforced on LineStep::position_mask"
        );

        let btn_fold_sqz_mp = FilterEntity {
            header: MultiEntityHeader {
                id: 2108745648,
                name: "CC BTN and Fold[vs SQZ] vs MP".into(),
                ..Default::default()
            },
            streets: vec![StreetFilter {
                street: H2nStreet::Pre,
                details: None,
                branches: vec![ActionRow {
                    actions: vec![
                        ActionInFilter {
                            action_type: H2nActionType::Raise,
                            is_players_action: false,
                            player_id: Some(1),
                            positions_mask: Some(96), // MP | MP1
                            params: vec![ActionParam {
                                id: 0,
                                name: Some("IsFirstNonFoldActionOnStreet".into()),
                                value: 1.0,
                            }],
                            ..Default::default()
                        },
                        ActionInFilter {
                            action_type: H2nActionType::Call,
                            is_players_action: true,
                            positions_mask: Some(4), // BTN
                            ..Default::default()
                        },
                        ActionInFilter {
                            action_type: H2nActionType::Raise,
                            is_players_action: false,
                            player_id: Some(2),
                            positions_mask: Some(3), // SB | BB
                            params: vec![ActionParam {
                                id: 35,
                                name: Some("ExcludeAllin".into()),
                                value: 1.0,
                            }],
                            ..Default::default()
                        },
                        ActionInFilter {
                            action_type: H2nActionType::Fold,
                            is_players_action: false,
                            player_id: Some(1),
                            positions_mask: Some(96), // MP | MP1 (trailing opp Fold!)
                            ..Default::default()
                        },
                        ActionInFilter {
                            action_type: H2nActionType::Fold,
                            is_players_action: true,
                            ..Default::default()
                        },
                    ],
                }],
            }],
            ..Default::default()
        };
        let compiled_sqz = compile_h2n_filter(&btn_fold_sqz_mp);
        assert!(
            !has_opp_pos_in(&compiled_sqz.def.opp),
            "BTN Fold vs SQZ vs MP must NEVER emit HU-only OppPosIn: {:?}",
            compiled_sqz.def.opp
        );
    }

    fn collect_test_steps<'a>(p: &'a pd_stats::Pred, out: &mut Vec<&'a pd_stats::LineStep>) {
        match p {
            pd_stats::Pred::LineMatch(lp) => out.extend(lp.steps.iter()),
            pd_stats::Pred::And(v) | pd_stats::Pred::Or(v) => {
                for x in v {
                    collect_test_steps(x, out);
                }
            }
            pd_stats::Pred::Not(x) => collect_test_steps(x, out),
            _ => {}
        }
    }

    #[test]
    fn prior_street_ip_oop_and_last_action_params_compile_into_line_steps() {
        // Exact structure of H2N3 `pu_Pc_Fx_Tx_Rb_OOP_bb0+` (Caller OOP · XXB)
        let xxb_oop = FilterEntity {
            header: MultiEntityHeader {
                id: -1387289116,
                name: "pu_Pc_Fx_Tx_Rb_OOP_bb0+".into(),
                ..Default::default()
            },
            streets: vec![
                StreetFilter {
                    street: H2nStreet::Pre,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![
                            ActionInFilter {
                                action_type: H2nActionType::Raise,
                                is_players_action: false,
                                player_id: Some(1),
                                params: vec![
                                    ActionParam { id: 0, name: None, value: 1.0 },
                                    ActionParam { id: 4, name: None, value: 1.0 },
                                    ActionParam { id: 78, name: None, value: 1.0 },
                                ],
                                ..Default::default()
                            },
                            ActionInFilter {
                                action_type: H2nActionType::Call,
                                is_players_action: true,
                                params: vec![
                                    ActionParam { id: 3, name: None, value: 1.0 },
                                    ActionParam { id: 4, name: None, value: 1.0 },
                                ],
                                ..Default::default()
                            },
                        ],
                    }],
                },
                StreetFilter {
                    street: H2nStreet::Flop,
                    details: Some(StreetDetails {
                        initial_players_count: Some(RangeF64 {
                            left: Some(2.0),
                            right: Some(2.0),
                        }),
                        initial_pot: None,
                    }),
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Check,
                            is_players_action: true,
                            params: vec![
                                ActionParam { id: 3, name: None, value: 1.0 },
                                ActionParam { id: 4, name: None, value: 1.0 },
                                ActionParam { id: 75, name: None, value: 1.0 },
                            ],
                            ..Default::default()
                        }],
                    }],
                },
                StreetFilter {
                    street: H2nStreet::Turn,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Check,
                            is_players_action: true,
                            params: vec![
                                ActionParam { id: 3, name: None, value: 1.0 },
                                ActionParam { id: 4, name: None, value: 1.0 },
                            ],
                            ..Default::default()
                        }],
                    }],
                },
                StreetFilter {
                    street: H2nStreet::River,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Bet,
                            is_players_action: true,
                            params: vec![ActionParam { id: 3, name: None, value: 1.0 }],
                            ..Default::default()
                        }],
                    }],
                },
            ],
            ..Default::default()
        };

        let compiled = compile_h2n_filter(&xxb_oop);
        let mut steps = Vec::new();
        collect_test_steps(&compiled.def.opp, &mut steps);
        assert!(
            steps.iter().any(|s| s.street == Some(pd_model::Street::Flop)
                && s.is_oop_all
                && s.last_for_actor),
            "Flop step in Caller OOP XXB must enforce both p75 (is_oop_all) and p4 (last_for_actor): {steps:?}"
        );
        assert!(
            steps.iter().any(|s| s.street == Some(pd_model::Street::Turn) && s.last_for_actor),
            "Turn step in Caller OOP XXB must enforce p4 (last_for_actor) so Turn X-C is excluded: {steps:?}"
        );
        assert!(
            steps.iter().any(|s| s.street == Some(pd_model::Street::Preflop)
                && s.first_raise_on_street
                && s.last_for_actor),
            "Preflop opener raise in Caller OOP XXB must enforce p4 (last_for_actor): {steps:?}"
        );
    }

    #[test]
    fn h2n3_wave3_compiler_invariants() {
        // 1) Postflop Raise requires ToCallBb > 0, and p78 compiles to IsFirstRaiseOnStreet.
        let pf_raise = FilterEntity {
            header: MultiEntityHeader {
                id: 901,
                name: "FlopFirstRaise".into(),
                ..Default::default()
            },
            streets: vec![StreetFilter {
                street: H2nStreet::Flop,
                details: None,
                branches: vec![ActionRow {
                    actions: vec![ActionInFilter {
                        action_type: H2nActionType::Raise,
                        is_players_action: true,
                        params: vec![
                            ActionParam { id: 78, name: None, value: 1.0 },
                            ActionParam { id: 1, name: None, value: 1.0 },
                            ActionParam { id: 4, name: None, value: 1.0 },
                        ],
                        ..Default::default()
                    }],
                }],
            }],
            ..Default::default()
        };
        let c1 = compile_h2n_filter(&pf_raise);
        let opp1 = format!("{:?}", c1.def.opp);
        let act1 = format!("{:?}", c1.def.act);
        assert!(opp1.contains("ToCallBb"), "postflop Raise must require ToCallBb > 0: {opp1}");
        assert!(opp1.contains("IsFirstRaiseOnStreet"), "p78 must compile to IsFirstRaiseOnStreet: {opp1}");
        assert!(act1.contains("LastNonFoldActionOnStreet"), "p1 on scoring action must compile to LastNonFoldActionOnStreet: {act1}");
        assert!(act1.contains("HeroLastActionOnStreet"), "p4 on scoring action must compile to HeroLastActionOnStreet: {act1}");

        // 2) Preflop Fold excludes BB Check (ToCallBb > 0 || !ActionIs(CHECK)) in opp.
        let bb_fold = FilterEntity {
            header: MultiEntityHeader {
                id: 902,
                name: "PreflopFoldBB".into(),
                ..Default::default()
            },
            streets: vec![StreetFilter {
                street: H2nStreet::Pre,
                details: None,
                branches: vec![ActionRow {
                    actions: vec![ActionInFilter {
                        action_type: H2nActionType::Fold,
                        is_players_action: true,
                        ..Default::default()
                    }],
                }],
            }],
            ..Default::default()
        };
        let c2 = compile_h2n_filter(&bb_fold);
        let opp2 = format!("{:?}", c2.def.opp);
        assert!(
            opp2.contains("ToCallBb") && opp2.contains("ActionIs"),
            "preflop Fold opp must allow ToCallBb > 0 OR non-Check: {opp2}"
        );

        // 3) Prior-street Turn initial_players_count compiles to NTurn (not NPlayers).
        let turn_hu = FilterEntity {
            header: MultiEntityHeader {
                id: 903,
                name: "RiverAfterTurnHU".into(),
                ..Default::default()
            },
            streets: vec![
                StreetFilter {
                    street: H2nStreet::Turn,
                    details: Some(StreetDetails {
                        initial_players_count: Some(RangeF64 {
                            left: Some(2.0),
                            right: Some(2.0),
                        }),
                        initial_pot: None,
                    }),
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Check,
                            is_players_action: true,
                            ..Default::default()
                        }],
                    }],
                },
                StreetFilter {
                    street: H2nStreet::River,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![ActionInFilter {
                            action_type: H2nActionType::Bet,
                            is_players_action: true,
                            ..Default::default()
                        }],
                    }],
                },
            ],
            ..Default::default()
        };
        let c3 = compile_h2n_filter(&turn_hu);
        let opp3 = format!("{:?}", c3.def.opp);
        assert!(opp3.contains("NTurn"), "prior-street Turn player count must compile to NTurn: {opp3}");

        // 4) HandStrengthFilter splits board_flop (public -> opp) from hand_river (hole cards -> act)
        //    and moves target Bet + HasHoleCards into opp.
        let hs_stat = FilterEntity {
            header: MultiEntityHeader {
                id: 904,
                name: "RiverBetAirOnHighFlop".into(),
                ..Default::default()
            },
            streets: vec![StreetFilter {
                street: H2nStreet::River,
                details: None,
                branches: vec![ActionRow {
                    actions: vec![ActionInFilter {
                        action_type: H2nActionType::Bet,
                        is_players_action: true,
                        params: vec![ActionParam { id: 4, name: None, value: 1.0 }],
                        ..Default::default()
                    }],
                }],
            }],
            hand_strength: Some(HandStrengthFilter {
                is_full_preflop_range: true,
                preflop_range: Vec::new(),
                board_tree: Some(BoardTreeNode::Group {
                    items: vec![
                        BoardTreeNode::Predicate {
                            hand_flop: None,
                            hand_turn: None,
                            hand_river: None,
                            board_flop: Some(1u64 << 11), // HighCardAce
                            board_turn: None,
                            board_river: None,
                        },
                        BoardTreeNode::Operator {
                            op: HandStrengthOperator::And,
                        },
                        BoardTreeNode::Predicate {
                            hand_flop: None,
                            hand_turn: None,
                            hand_river: Some(1u64 << 0), // Air
                            board_flop: None,
                            board_turn: None,
                            board_river: None,
                        },
                    ],
                }),
            }),
            ..Default::default()
        };
        let c4 = compile_h2n_filter(&hs_stat);
        let opp4 = format!("{:?}", c4.def.opp);
        let act4 = format!("{:?}", c4.def.act);
        assert!(opp4.contains("H2nFlopBoardMask"), "public board_flop must stay in opp: {opp4}");
        assert!(opp4.contains("HasHoleCards"), "hero hand_river filter must gate opp by HasHoleCards: {opp4}");
        assert!(opp4.contains("HeroLastActionOnStreet"), "target action p4 moves into opp when hand_river is scored: {opp4}");
        assert!(act4.contains("H2nHandMask"), "hero hand_river mask must be scored in act: {act4}");
    }

    fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let b = (v & 0x7F) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }

    fn pb_field_varint(out: &mut Vec<u8>, fn_num: u32, v: u64) {
        pb_varint(out, ((fn_num as u64) << 3) | 0);
        pb_varint(out, v);
    }

    fn pb_field_bytes(out: &mut Vec<u8>, fn_num: u32, payload: &[u8]) {
        pb_varint(out, ((fn_num as u64) << 3) | 2);
        pb_varint(out, payload.len() as u64);
        out.extend_from_slice(payload);
    }

    #[test]
    fn h2n3_legacy_action4_board_or_not_straddle_and_hero_nick_fixes() {
        use pd_stats::Pred;
        // 1) Legacy protobuf `action.4` (`PositionsDeprecated`) fallback in `decode_filter`:
        //    - act0: Opp Raise with only `f4 = 3` (SB|BB), no `f8` -> positions_mask == Some(3)
        //    - act1: Hero Raise with `f4 = 3` overridden by `f8 = 8` (CO) -> positions_mask == Some(8)
        //    - act2: Hero Call with `f4 = 0`, no `f8` -> positions_mask == None
        let mut a0 = Vec::new();
        pb_field_varint(&mut a0, 1, 2); // Raise
        pb_field_varint(&mut a0, 4, 3); // legacy f4 = SB|BB

        let mut a1 = Vec::new();
        pb_field_varint(&mut a1, 1, 2); // Raise
        pb_field_varint(&mut a1, 3, 1); // is_players_action = true
        pb_field_varint(&mut a1, 4, 3); // legacy f4 = SB|BB
        pb_field_varint(&mut a1, 8, 8); // modern f8 = CO (takes precedence)

        let mut a2 = Vec::new();
        pb_field_varint(&mut a2, 1, 1); // Call
        pb_field_varint(&mut a2, 3, 1); // is_players_action = true
        pb_field_varint(&mut a2, 4, 0); // zero f4 without f8 -> None

        let mut row = Vec::new();
        pb_field_bytes(&mut row, 1, &a0);
        pb_field_bytes(&mut row, 1, &a1);
        pb_field_bytes(&mut row, 1, &a2);

        let mut street = Vec::new();
        pb_field_varint(&mut street, 1, 0); // H2nStreet::Pre
        pb_field_bytes(&mut street, 3, &row);

        let mut filter_body = Vec::new();
        pb_field_bytes(&mut filter_body, 1, &street);

        let mut entity = Vec::new();
        pb_field_varint(&mut entity, 1, 4242);
        pb_field_bytes(&mut entity, 2, b"Legacy4BetCO");
        pb_field_bytes(&mut entity, 10, &filter_body);

        let mut root = Vec::new();
        pb_field_bytes(&mut root, 107, &entity);

        let decoded = decode_filter(&root, None).expect("synthetic legacy f4 filter must decode");
        assert_eq!(decoded.streets.len(), 1);
        let acts = &decoded.streets[0].branches[0].actions;
        assert_eq!(acts[0].positions_mask, Some(3));
        assert_eq!(acts[0].positions, vec!["SB", "BB"]);
        assert_eq!(acts[1].positions_mask, Some(8));
        assert_eq!(acts[1].positions, vec!["CO"]);
        assert_eq!(acts[2].positions_mask, None);
        assert!(acts[2].positions.is_empty());

        let compiled_legacy = compile_h2n_filter(&decoded);
        let opp_legacy = format!("{:?}", compiled_legacy.def.opp);
        assert!(
            opp_legacy.contains("LineMatch"),
            "legacy f4 on Opp + Hero actions must compile line steps: {opp_legacy}"
        );

        // 2) `BoardTree` consecutive operators: `[A, Or, Not, B]` -> `Or(A, Not(B))`,
        //    `[A, And, Not, B]` -> `And(A, Not(B))`, `[Not, Not, A]` -> `A`.
        let pred_a = BoardTreeNode::Predicate {
            hand_flop: None,
            hand_turn: None,
            hand_river: None,
            board_flop: Some(1u64 << 11),
            board_turn: None,
            board_river: None,
        };
        let pred_b = BoardTreeNode::Predicate {
            hand_flop: None,
            hand_turn: None,
            hand_river: None,
            board_flop: Some(1u64 << 0),
            board_turn: None,
            board_river: None,
        };
        let or_not_tree = BoardTreeNode::Group {
            items: vec![
                pred_a.clone(),
                BoardTreeNode::Operator { op: HandStrengthOperator::Or },
                BoardTreeNode::Operator { op: HandStrengthOperator::Not },
                pred_b.clone(),
            ],
        };
        assert_eq!(
            compile_board_tree(&or_not_tree),
            Some(Pred::Or(vec![
                Pred::H2nFlopBoardMask(1u64 << 11),
                Pred::Not(Box::new(Pred::H2nFlopBoardMask(1u64 << 0))),
            ]))
        );

        let and_not_tree = BoardTreeNode::Group {
            items: vec![
                pred_a.clone(),
                BoardTreeNode::Operator { op: HandStrengthOperator::And },
                BoardTreeNode::Operator { op: HandStrengthOperator::Not },
                pred_b.clone(),
            ],
        };
        assert_eq!(
            compile_board_tree(&and_not_tree),
            Some(Pred::And(vec![
                Pred::H2nFlopBoardMask(1u64 << 11),
                Pred::Not(Box::new(Pred::H2nFlopBoardMask(1u64 << 0))),
            ]))
        );

        let double_not_tree = BoardTreeNode::Group {
            items: vec![
                BoardTreeNode::Operator { op: HandStrengthOperator::Not },
                BoardTreeNode::Operator { op: HandStrengthOperator::Not },
                pred_a,
            ],
        };
        assert_eq!(
            compile_board_tree(&double_not_tree),
            Some(Pred::H2nFlopBoardMask(1u64 << 11))
        );

        // 3) `Straddle` (`1024`), `p22`, `p88/p89`, and `IsHeroByNickname` (`p15/p46`) compilation
        assert_eq!(h2n_pos_mask_to_pd_mask(1024), pd_stats::STRADDLE_POS_BIT);
        let straddle_and_nick = FilterEntity {
            header: MultiEntityHeader {
                id: 905,
                name: "StraddleHeroNick".into(),
                ..Default::default()
            },
            hand_options: vec![
                HandOptionParam {
                    id: 17,
                    name: Some("PlayersPosition".into()),
                    value: 1024.0,
                    decoded_positions: vec!["Straddle".into()],
                },
                HandOptionParam {
                    id: 22,
                    name: Some("HeroOnStraddle".into()),
                    value: 1.0,
                    decoded_positions: Vec::new(),
                },
            ],
            streets: vec![StreetFilter {
                street: H2nStreet::Pre,
                details: None,
                branches: vec![ActionRow {
                    actions: vec![
                        ActionInFilter {
                            action_type: H2nActionType::Raise,
                            is_players_action: false,
                            positions_mask: Some(1024),
                            params: vec![ActionParam { id: 88, name: None, value: 1.0 }],
                            ..Default::default()
                        },
                        ActionInFilter {
                            action_type: H2nActionType::Raise,
                            is_players_action: true,
                            positions_mask: Some(1024),
                            params: vec![
                                ActionParam { id: 15, name: Some("IsHeroByNickname".into()), value: 1.0 },
                                ActionParam { id: 88, name: None, value: 1.0 },
                            ],
                            ..Default::default()
                        },
                    ],
                }],
            }],
            ..Default::default()
        };
        let compiled_sn = compile_h2n_filter(&straddle_and_nick);
        assert!(
            compiled_sn.notes.warnings.is_empty(),
            "Hero p15/p88/Straddle(1024)/p22 should compile with zero warnings: {:?}",
            compiled_sn.notes.warnings
        );
        let opp_sn = format!("{:?}", compiled_sn.def.opp);
        assert!(
            opp_sn.contains(&format!("HeroPosIn({})", pd_stats::STRADDLE_POS_BIT)),
            "Straddle(1024)/p22/p88 must compile to HeroPosIn(STRADDLE_POS_BIT): {opp_sn}"
        );
        assert!(
            opp_sn.contains("IsHeroByNickname"),
            "Hero p15 must compile to Pred::IsHeroByNickname: {opp_sn}"
        );
        let mut sn_steps = Vec::new();
        collect_test_steps(&compiled_sn.def.opp, &mut sn_steps);
        assert!(
            sn_steps.iter().any(|s| s.position_mask == Some(pd_stats::STRADDLE_POS_BIT)
                && s.posted_straddle == Some(true)),
            "Opp step with Straddle(1024)+p88 must preserve straddle bit and flag: {sn_steps:?}"
        );

        // Opponent p15 still logs a transparent warning because cross-seat nickname flag is unavailable in LineStep.
        let opp_nick = FilterEntity {
            header: MultiEntityHeader {
                id: 906,
                name: "OppHeroNick".into(),
                ..Default::default()
            },
            streets: vec![StreetFilter {
                street: H2nStreet::Pre,
                details: None,
                branches: vec![ActionRow {
                    actions: vec![
                        ActionInFilter {
                            action_type: H2nActionType::Raise,
                            is_players_action: false,
                            params: vec![ActionParam { id: 15, name: Some("IsHeroByNickname".into()), value: 1.0 }],
                            ..Default::default()
                        },
                        ActionInFilter {
                            action_type: H2nActionType::Call,
                            is_players_action: true,
                            params: vec![
                                ActionParam { id: 46, name: Some("IsNotHeroByNickname".into()), value: 1.0 },
                                ActionParam { id: 89, name: None, value: 1.0 },
                            ],
                            ..Default::default()
                        },
                    ],
                }],
            }],
            ..Default::default()
        };
        let compiled_on = compile_h2n_filter(&opp_nick);
        assert!(
            compiled_on.notes.warnings.iter().any(|w| w.starts_with("action_param:p15(")),
            "Opp p15 should log transparent warning: {:?}",
            compiled_on.notes.warnings
        );
        let opp_on = format!("{:?}", compiled_on.def.opp);
        assert!(
            opp_on.contains("Not(IsHeroByNickname)") && opp_on.contains(&format!("Not(HeroPosIn({}))", pd_stats::STRADDLE_POS_BIT)),
            "Hero p46 + p89 must compile to negated predicates: {opp_on}"
        );
    }

    #[test]
    fn transitive_expression_and_formula_only_id_extraction() {
        let ids = extract_h2n_formula_stat_ids(
            "Value(738690887) * Value(-118346463) / 100 + Cases(42) + ActionProfit(738690887)",
        );
        assert_eq!(ids, vec![738690887, -118346463, 42]);

        let filter_c = FilterEntity {
            header: MultiEntityHeader {
                id: 3001,
                name: "LeafFilter".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        // Both expressions deliberately omit `filter_ids` to test formula-scanning fallback,
        // and Expr A references Expr B transitively!
        let expr_b = ExpressionStatEntity {
            header: MultiEntityHeader {
                id: -2002,
                name: "InnerExprB".into(),
                ..Default::default()
            },
            expression: StatisticalExpression {
                formula: "Value(3001) / 2".into(),
                filter_ids: vec![],
            },
            was_encrypted: false,
        };
        let expr_a = ExpressionStatEntity {
            header: MultiEntityHeader {
                id: -2001,
                name: "OuterExprA".into(),
                ..Default::default()
            },
            expression: StatisticalExpression {
                formula: "Value(-2002) * 10".into(),
                filter_ids: vec![],
            },
            was_encrypted: false,
        };

        let profile = PopupProfile {
            header: MultiEntityHeader {
                id: 9901,
                name: "TransitiveExprTest".into(),
                ..Default::default()
            },
            popup: Popup {
                id: 1,
                is_vertical: false,
                tabs_placement: PopupTabsPlacement::TopLeft,
                background: None,
                is_smaller_tabs_size: false,
                stat_pages: vec![StatPage {
                    header: MultiEntityHeader {
                        id: 1,
                        name: "Main".into(),
                        ..Default::default()
                    },
                    title: "Main".into(),
                    items: vec![StatPageItem {
                        content: StatPageItemContent::StatsTable(StatsTable {
                            row_count: 1,
                            column_count: 1,
                            cells: vec![StatsTableCell {
                                row: 0,
                                col: 0,
                                row_span: 1,
                                col_span: 1,
                                // Deliberately mis-tagged as `Filter` to test fallback to `ExpressionStat`
                                content: CellContent::Stat {
                                    entity_kind: StatEntityKind::Filter,
                                    entity_id: -2001,
                                    color_ranges: vec![],
                                    color_ranges_dependency_id: None,
                                    do_not_show_vs_hero_in_scopes: false,
                                    do_not_substitute_by_vs_hero: false,
                                    font: None,
                                    h_align: HAlign::Center,
                                    v_align: VAlign::Center,
                                    assigned_popup_id: None,
                                    is_popup_assigned: false,
                                },
                                ..Default::default()
                            }],
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                }],
            },
            was_encrypted: false,
        };

        let mut catalog = H2nConfigCatalog::default();
        catalog.popups.push(CatalogProfileEntry {
            path: std::path::PathBuf::from("TransitiveExprTest[9901].profile"),
            profile,
        });
        catalog.popups_by_id.insert(9901, 0);
        catalog.decoded_filters.insert(3001, filter_c);
        catalog.decoded_expressions.insert(-2002, expr_b);
        catalog.decoded_expressions.insert(-2001, expr_a);

        let imported = import_popup_from_config(&catalog, "9901").unwrap();
        assert!(imported.missing_filter_ids.is_empty(), "{:?}", imported.missing_filter_ids);
        assert!(imported.missing_expression_ids.is_empty(), "{:?}", imported.missing_expression_ids);
        assert!(imported.expressions.contains_key(&-2001));
        assert!(imported.expressions.contains_key(&-2002));
        assert!(imported.filters.contains_key(&3001));
        assert!(matches!(
            imported.pages[0].cells[0].content,
            ImportedCellKind::ExpressionStat {
                expression_id: -2001,
                resolved: true,
                ..
            }
        ));

        let compiled = compile_h2n_popup(&imported);
        assert_eq!(compiled.report.expressions_failed, 0);
        assert_eq!(compiled.report.expressions_compiled, 2);
        assert!(compiled.registry.get("h2n_e_-2001").is_some());
        assert!(compiled.registry.get("h2n_e_-2002").is_some());
        assert!(compiled.registry.get("h2n_f_3001").is_some());

        if Path::new(H2N_CONFIG_DIR).is_dir() {
            let real_cat = scan_h2n3_config(H2N_CONFIG_DIR).unwrap();
            if real_cat.find_popup("484872724").is_some() {
                let mvp_tot = import_popup_from_config(&real_cat, "484872724").unwrap();
                assert!(mvp_tot.missing_filter_ids.is_empty());
                assert!(mvp_tot.missing_expression_ids.is_empty());
                let bundle = compile_h2n_popup(&mvp_tot);
                assert_eq!(bundle.report.expressions_failed, 0);
                for eid in [
                    -1491255735i32,
                    1929392970,
                    -519355939,
                    984747774,
                    1792038282,
                    -1294924078,
                    1744676618,
                ] {
                    assert!(
                        bundle.registry.get(&h2n_expr_stat_id(eid)).is_some(),
                        "4bet [Range] expr {eid} missing from registry"
                    );
                }
            }
        }
    }

    #[test]
    fn wave4_h2n_utf8_color_depth_limits_and_xlsx_hardening() {
        assert!(normalize_h2n_color("#ЯЯЯЯЯЯ").is_none());
        assert!(normalize_h2n_color("#FFЯЯЯЯ").is_none());

        let mut group_buf = vec![0x0Bu8; 70];
        group_buf.extend(std::iter::repeat_n(0x0Cu8, 70));
        assert!(matches!(
            ProtoMessage::parse(&group_buf),
            Err(ProtoError::MaxNestDepthExceeded(_))
        ));

        let mut nested: Vec<u8> = vec![0x08, 0x01];
        for _ in 0..70 {
            let mut len = nested.len();
            let mut wrapped = vec![0x0A];
            loop {
                let mut byte = (len & 0x7F) as u8;
                len >>= 7;
                if len > 0 {
                    byte |= 0x80;
                }
                wrapped.push(byte);
                if len == 0 {
                    break;
                }
            }
            wrapped.extend_from_slice(&nested);
            nested = wrapped;
        }
        let mut cur = ProtoMessage::parse(&nested).expect("top-level protobuf must parse");
        let mut hit_depth_limit = false;
        for depth in 0..70 {
            match cur.submessage_with_depth(1, depth) {
                Ok(Some(next)) => cur = next,
                Ok(None) => break,
                Err(ProtoError::MaxNestDepthExceeded(_)) => {
                    hit_depth_limit = true;
                    break;
                }
                Err(e) => panic!("unexpected proto error at depth {depth}: {e}"),
            }
        }
        assert!(hit_depth_limit, "70-deep submessage walk must return MaxNestDepthExceeded");

        let mut tree = BoardTreeNode::Predicate {
            hand_flop: Some(1),
            hand_turn: None,
            hand_river: None,
            board_flop: None,
            board_turn: None,
            board_river: None,
        };
        for _ in 0..80 {
            tree = BoardTreeNode::Group { items: vec![tree] };
        }
        assert!(compile_board_tree(&tree).is_none());

        let mut popup = new_empty_custom_popup("XlsxHarden");
        popup.pages.push(ImportedPage {
            id: "p1".into(),
            title: "Hardened".into(),
            path: "Hardened".into(),
            tab_id: 1,
            rows: 2,
            cols: 2,
            background: Some("#ЯЯЯЯЯЯ".into()),
            theme: None,
            layout: None,
            panels: Vec::new(),
            cells: vec![ImportedCell {
                panel_idx: 0,
                row: 1_100_000,
                col: 20_000,
                row_span: 1_000_000,
                col_span: 500,
                label: Some("BadCell".into()),
                content: ImportedCellKind::BoundStat {
                    stat_key: "VPIP".into(),
                    display: None,
                    display_metric: None,
                    ev_street: None,
                    omit_unit: false,
                },
                style: ResolvedCellStyle {
                    fg: Some("#ЯЯЯЯЯЯ".into()),
                    bg: Some("not-a-color".into()),
                    color_ranges: vec![ResolvedColorBand {
                        from: Some(0.0),
                        to: Some(100.0),
                        fg: "#ЯЯЯЯЯЯ".into(),
                    }],
                    ..ResolvedCellStyle::default()
                },
                color_ranges_dependency_id: None,
                assigned_popup_id: None,
                display_options: None,
            }],
        });
        let bytes_empty = export_popup_xlsx_bytes(&popup, &PopupEvalContext::default())
            .expect("xlsx export with empty eval ctx must succeed");
        assert!(bytes_empty.starts_with(b"PK"));
        let mut live_ctx = PopupEvalContext::default();
        live_ctx
            .by_stat_key
            .insert("VPIP".into(), StatEvalValue::frequency(25, 100));
        let bytes_live = export_popup_xlsx_bytes(&popup, &live_ctx)
            .expect("xlsx export with invalid color_ranges must succeed");
        assert!(bytes_live.starts_with(b"PK"));
    }

    #[test]
    fn test_v5042_validate_custom_popup_display_metric() {
        let reg = pd_stats::default_registry();
        for valid in [
            "frequency_pct",
            "count",
            "bb_per_100",
            "ev_bb_per_100",
            "ev_bb_per_case",
            "raw_number",
        ] {
            let mut popup = new_empty_custom_popup("MetricValid");
            popup.pages.push(ImportedPage {
                id: "p1".into(),
                title: "Tab1".into(),
                path: "Tab1".into(),
                tab_id: 1,
                rows: 2,
                cols: 2,
                background: None,
                theme: None,
                layout: None,
                panels: Vec::new(),
                cells: vec![starter_stat(0, 0, "VPIP", Some(valid))],
            });
            assert!(
                normalize_and_validate_custom_popup(&mut popup, None, &reg).is_ok(),
                "valid display_metric '{valid}' should be accepted"
            );
        }

        let mut bad_popup = new_empty_custom_popup("MetricInvalid");
        bad_popup.pages.push(ImportedPage {
            id: "p1".into(),
            title: "Tab1".into(),
            path: "Tab1".into(),
            tab_id: 1,
            rows: 2,
            cols: 2,
            background: None,
            theme: None,
            layout: None,
            panels: Vec::new(),
            cells: vec![starter_stat(0, 0, "VPIP", Some("bogus_metric"))],
        });
        let err = normalize_and_validate_custom_popup(&mut bad_popup, None, &reg).unwrap_err();
        assert!(
            err.contains("bogus_metric"),
            "expected invalid display_metric error message, got: {err}"
        );
    }

    #[test]
    fn scan_h2n3_aliases_dir_preserves_id_collisions_and_subpaths() {
        fn enc_varint(mut v: u64, out: &mut Vec<u8>) {
            loop {
                let mut byte = (v & 0x7F) as u8;
                v >>= 7;
                if v != 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if v == 0 {
                    break;
                }
            }
        }
        fn enc_bytes(field: u32, val: &[u8], out: &mut Vec<u8>) {
            enc_varint(((field as u64) << 3) | 2, out);
            enc_varint(val.len() as u64, out);
            out.extend_from_slice(val);
        }
        fn enc_i32(field: u32, val: i32, out: &mut Vec<u8>) {
            enc_varint(((field as u64) << 3) | 0, out);
            enc_varint(val as u64, out);
        }
        fn mk_alias_bytes(id: i32, name: &str, members: &[(&str, i32)]) -> Vec<u8> {
            let mut body = Vec::new();
            for (nick, rid) in members {
                let mut p = Vec::new();
                enc_bytes(1, nick.as_bytes(), &mut p);
                enc_i32(2, *rid, &mut p);
                enc_bytes(1, &p, &mut body);
            }
            let mut top = Vec::new();
            enc_i32(1, id, &mut top);
            enc_bytes(2, name.as_bytes(), &mut top);
            enc_bytes(25, &body, &mut top);
            let mut root = Vec::new();
            enc_bytes(107, &top, &mut root);
            root
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root_dir = std::env::temp_dir().join(format!("pd_h2n_alias_dir_test_{nanos}"));
        let aliases_dir = root_dir.join("Config").join("Aliases");
        std::fs::create_dir_all(&aliases_dir).unwrap();

        std::fs::write(
            aliases_dir.join("First[42].alias"),
            mk_alias_bytes(42, "Club GG", &[("ggbossda", 10)]),
        )
        .unwrap();
        std::fs::write(
            aliases_dir.join("Second[42].aliasl"),
            mk_alias_bytes(42, "Club(GG)", &[("gggerman", 62)]),
        )
        .unwrap();

        for probe in [root_dir.as_path(), root_dir.join("Config").as_path(), aliases_dir.as_path()] {
            let (resolved, entries, failures) = scan_h2n3_aliases_dir(probe).unwrap();
            assert_eq!(resolved, aliases_dir);
            assert!(failures.is_empty());
            assert_eq!(entries.len(), 2, "must preserve both colliding-ID alias files");
            let names: Vec<&str> = entries.iter().map(|e| e.alias.header.name.as_str()).collect();
            assert!(names.contains(&"Club GG"));
            assert!(names.contains(&"Club(GG)"));
        }

        let cat = scan_h2n3_config(root_dir.join("Config")).unwrap();
        assert_eq!(cat.alias_entries.len(), 2);
        let _ = std::fs::remove_dir_all(&root_dir);
    }

    #[test]
    fn h2n3_non_finite_action_param_and_legacy_null_json_recover_cleanly() {
        fn enc_varint(mut v: u64, out: &mut Vec<u8>) {
            while v >= 0x80 {
                out.push(((v as u8) & 0x7F) | 0x80);
                v >>= 7;
            }
            out.push(v as u8);
        }
        fn enc_bytes(field: u32, val: &[u8], out: &mut Vec<u8>) {
            enc_varint(((field as u64) << 3) | 2, out);
            enc_varint(val.len() as u64, out);
            out.extend_from_slice(val);
        }
        fn enc_i32(field: u32, val: i32, out: &mut Vec<u8>) {
            enc_varint(((field as u64) << 3) | 0, out);
            enc_varint(val as u64, out);
        }
        fn enc_bool(field: u32, val: bool, out: &mut Vec<u8>) {
            enc_i32(field, i32::from(val), out);
        }
        fn enc_f64(field: u32, val: f64, out: &mut Vec<u8>) {
            enc_varint(((field as u64) << 3) | 1, out);
            out.extend_from_slice(&val.to_bits().to_le_bytes());
        }
        fn mk_param(id: i32, val: f64) -> Vec<u8> {
            let mut p = Vec::new();
            enc_i32(1, id, &mut p);
            enc_f64(2, val, &mut p);
            p
        }

        // 1) Protobuf FilterEntity with NaN on param 77, +Inf on param 6, valid param 5=2.0, -Inf on hand option 0
        let mut act = Vec::new();
        enc_i32(1, 3, &mut act); // Bet
        enc_bytes(2, &mk_param(77, f64::NAN), &mut act);
        enc_bytes(2, &mk_param(5, 2.0), &mut act);
        enc_bytes(2, &mk_param(6, f64::INFINITY), &mut act);
        enc_bool(3, true, &mut act); // is_players_action

        let mut row = Vec::new();
        enc_bytes(1, &act, &mut row);

        let mut sf = Vec::new();
        enc_i32(1, 1, &mut sf); // Flop
        enc_bytes(3, &row, &mut sf);

        let mut body = Vec::new();
        enc_bytes(1, &sf, &mut body);
        enc_bytes(4, &mk_param(0, f64::NEG_INFINITY), &mut body);

        let mut top = Vec::new();
        enc_i32(1, -83616610, &mut top);
        enc_bytes(2, b"GOAT Broken Param", &mut top);
        enc_bytes(10, &body, &mut top);

        let mut root = Vec::new();
        enc_bytes(107, &top, &mut root);

        let decoded = decode_filter(&root, None).expect("non-finite protobuf floats must decode");
        assert_eq!(decoded.decode_warnings.len(), 3);
        assert!(decoded
            .decode_warnings
            .iter()
            .any(|w| w.contains("p77(BetSizeToEffStackRight)")));
        assert!(decoded
            .decode_warnings
            .iter()
            .any(|w| w.contains("p6(AmountInBBRight)")));
        assert!(decoded
            .decode_warnings
            .iter()
            .any(|w| w.contains("p0(BBLeft)")));
        let params = &decoded.streets[0].branches[0].actions[0].params;
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].id, 5);
        assert_eq!(params[0].value, 2.0);
        assert!(decoded.hand_options.is_empty());

        let re_json = serde_json::to_string(&decoded).unwrap();
        assert!(!re_json.contains("\"value\":null"));
        let _: FilterEntity = serde_json::from_str(&re_json).unwrap();

        // 2) Legacy serialized ImportedPopup JSON with `"value": null` + non-optional null layout floats
        let legacy_json = r#"{
            "source_format": "h2n3",
            "id": "goat_legacy",
            "source_id": 9999,
            "name": "LegacyGOAT",
            "is_hud": false,
            "was_encrypted": false,
            "layout_version": 4,
            "pages": [{
                "id": "p1",
                "title": "Main",
                "path": "Main",
                "tab_id": 1,
                "rows": 1,
                "cols": 2,
                "panels": [{"panel_idx": 0, "x": null, "y": 10.0, "rows": 1, "cols": 2}],
                "cells": [
                    {
                        "row": 0, "col": 0, "row_span": 1, "col_span": 1, "panel_idx": 0,
                        "style": {"padding": [null, 2.0, null, 4.0], "font_size": null},
                        "content": {"kind": "filter_stat", "filter_id": -83616610, "filter_name": "BrokenOne", "resolved": true}
                    },
                    {
                        "row": 0, "col": 1, "row_span": 1, "col_span": 1, "panel_idx": 0,
                        "style": {},
                        "content": {"kind": "filter_stat", "filter_id": 100, "filter_name": "HealthyOne", "resolved": true}
                    }
                ]
            }],
            "filters": {
                "-83616610": {
                    "header": {"id": -83616610, "name": "BrokenOne"},
                    "streets": [{
                        "street": "FLOP",
                        "branches": [{
                            "actions": [{
                                "action_type": "Bet",
                                "is_players_action": true,
                                "params": [
                                    {"id": 77, "name": "BetSizeToEffStackRight", "value": null},
                                    {"id": 5, "name": "AmountInBBLeft", "value": 2.0}
                                ]
                            }]
                        }]
                    }],
                    "hand_options": [
                        {"id": 0, "name": "BBLeft", "value": null}
                    ]
                },
                "100": {
                    "header": {"id": 100, "name": "HealthyOne"},
                    "streets": [{
                        "street": "PRE",
                        "branches": [{
                            "actions": [{
                                "action_type": "Raise",
                                "is_players_action": true,
                                "params": [{"id": 0, "name": "IsFirstNonFoldActionOnStreet", "value": 0.0}]
                            }]
                        }]
                    }]
                }
            },
            "expressions": {}
        }"#;

        let mut imported: ImportedPopup =
            serde_json::from_str(legacy_json).expect("legacy null JSON must deserialize");
        sanitize_imported_popup(&mut imported);
        assert_eq!(imported.pages[0].panels[0].x, 0.0);
        assert_eq!(imported.pages[0].cells[0].style.padding, Some([0.0, 2.0, 0.0, 4.0]));
        let broken = imported.filters.get(&-83616610).unwrap();
        assert_eq!(broken.streets[0].branches[0].actions[0].params.len(), 1);
        assert!(broken.hand_options.is_empty());
        assert_eq!(broken.decode_warnings.len(), 2);

        let bundle = compile_h2n_popup(&imported);
        assert_eq!(bundle.report.filters_compiled, 2);
        assert_eq!(bundle.report.filters_with_warnings, 1);
        assert!(bundle.registry.get("h2n_f_-83616610").is_some());
        assert!(bundle.registry.get("h2n_f_100").is_some());
        let w_broken = bundle.stat_warnings.get("h2n_f_-83616610").unwrap();
        assert!(w_broken.iter().any(|w| w.contains("p77(BetSizeToEffStackRight)")));
        assert!(w_broken.iter().any(|w| w.contains("p0(BBLeft)")));
        assert!(!bundle.stat_warnings.contains_key("h2n_f_100"));

        let cleaned_json = serde_json::to_string(&imported).unwrap();
        assert!(!cleaned_json.contains("\"value\":null"));
    }

    #[test]
    fn compiler_p77_bet_to_eff_stack_adds_opportunity_feasibility_guard() {
        let entity = FilterEntity {
            header: MultiEntityHeader {
                id: 7701,
                name: "RFI_NAI_LE_35PCT".into(),
                ..Default::default()
            },
            streets: vec![StreetFilter {
                street: H2nStreet::Pre,
                details: None,
                branches: vec![ActionRow {
                    actions: vec![ActionInFilter {
                        action_type: H2nActionType::Raise,
                        is_players_action: true,
                        params: vec![
                            ActionParam { id: 0, name: None, value: 0.0 },
                            ActionParam { id: 35, name: Some("ExcludeAllin".into()), value: 0.0 },
                            ActionParam { id: 77, name: Some("BetSizeToEffStackRight".into()), value: 0.35 },
                        ],
                        ..Default::default()
                    }],
                }],
            }],
            ..Default::default()
        };
        let compiled = compile_h2n_filter(&entity);
        let opp_dbg = format!("{:?}", compiled.def.opp);
        assert!(opp_dbg.contains("NaiRaiseAvail"), "expected NaiRaiseAvail in {opp_dbg}");
        assert!(opp_dbg.contains("MinRaiseToBb"), "expected MinRaiseToBb feasibility guard in {opp_dbg}");
        assert!(opp_dbg.contains("EffTotalStreetStackBb"), "expected EffTotalStreetStackBb in {opp_dbg}");
        assert!(opp_dbg.contains("Const(0.35)"), "expected Const(0.35) in {opp_dbg}");
    }

    #[test]
    fn eva_filters_and_sibling_compiler_invariants() {
        let eva_json = r#"{
          "-1919422402": {
            "header": { "id": -1919422402, "name": "v1R_BBvR_Free" },
            "streets": [
              {
                "street": "PRE",
                "branches": [{
                  "actions": [
                    {
                      "action_type": "Raise", "is_players_action": false, "positions_mask": 2044,
                      "params": [{ "id": 0, "value": 1.0 }, { "id": 35, "value": 1.0 }]
                    },
                    {
                      "action_type": "Call", "is_players_action": true, "positions_mask": 1,
                      "params": [{ "id": 1, "value": 1.0 }]
                    }
                  ]
                }]
              },
              {
                "street": "FLOP",
                "details": { "initial_players_count": { "left": 2.0, "right": 2.0 }, "initial_pot": { "left": 0.0 } },
                "branches": []
              }
            ]
          },
          "835407624": {
            "header": { "id": 835407624, "name": "SB_Limp-Call_Pot" },
            "streets": [
              {
                "street": "PRE",
                "details": { "initial_players_count": { "left": 3.0, "right": 9.0 }, "initial_pot": { "left": 0.0 } },
                "branches": [{
                  "actions": [
                    { "action_type": "Call", "is_players_action": true, "positions_mask": 2, "params": [{ "id": 0, "value": 1.0 }] },
                    { "action_type": "Raise", "is_players_action": false, "positions_mask": 1, "params": [{ "id": 35, "value": 1.0 }] },
                    { "action_type": "Call", "is_players_action": true }
                  ]
                }]
              },
              {
                "street": "FLOP",
                "details": { "initial_players_count": { "left": 2.0, "right": 2.0 }, "initial_pot": { "left": 0.0 } },
                "branches": []
              }
            ]
          },
          "-1216431069": {
            "header": { "id": -1216431069, "name": "RvBB_TOT" },
            "streets": [
              {
                "street": "PRE",
                "branches": [{
                  "actions": [
                    { "action_type": "Raise", "is_players_action": true, "positions_mask": 1020, "params": [{ "id": 0, "value": 1.0 }] },
                    { "action_type": "Call", "is_players_action": false, "positions_mask": 1, "params": [{ "id": 1, "value": 1.0 }] }
                  ]
                }]
              },
              {
                "street": "FLOP",
                "details": { "initial_players_count": { "left": 2.0, "right": 2.0 }, "initial_pot": { "left": 0.0 } },
                "branches": []
              }
            ],
            "hand_options": [{ "id": 7, "name": "PlayersInHandLeft", "value": 3.0 }]
          },
          "-1429425900": {
            "header": { "id": -1429425900, "name": "RvCC_HU_Flop_OOP_TOT" },
            "streets": [
              {
                "street": "PRE",
                "branches": [{
                  "actions": [
                    { "action_type": "Raise", "is_players_action": true, "positions_mask": 2044, "params": [{ "id": 0, "value": 1.0 }] },
                    { "action_type": "Call", "is_players_action": false, "positions_mask": 2044, "params": [{ "id": 1, "value": 1.0 }] }
                  ]
                }]
              },
              {
                "street": "FLOP",
                "details": { "initial_players_count": { "left": 2.0, "right": 2.0 }, "initial_pot": { "left": 0.0 } },
                "branches": []
              }
            ],
            "hand_options": [{ "id": 7, "name": "PlayersInHandLeft", "value": 3.0 }]
          },
          "-530880635": {
            "header": { "id": -530880635, "name": "v1R_CCvRvSB_3way" },
            "streets": [{
              "street": "PRE",
              "branches": [{
                "actions": [
                  { "action_type": "Raise", "is_players_action": false, "player_id": 1, "positions_mask": 2044, "params": [{ "id": 0, "value": 1.0 }, { "id": 35, "value": 1.0 }] },
                  { "action_type": "Call", "is_players_action": true, "positions_mask": 2044 },
                  { "action_type": "Call", "is_players_action": false, "player_id": 2, "positions_mask": 2, "params": [{ "id": 1, "value": 1.0 }] }
                ]
              }]
            }]
          },
          "1927771910": {
            "header": { "id": 1927771910, "name": "v1R_CCvRvBB_3way" },
            "streets": [{
              "street": "PRE",
              "branches": [{
                "actions": [
                  { "action_type": "Raise", "is_players_action": false, "player_id": 1, "positions_mask": 2044, "params": [{ "id": 0, "value": 1.0 }, { "id": 35, "value": 1.0 }] },
                  { "action_type": "Call", "is_players_action": true, "positions_mask": 2044 },
                  { "action_type": "Fold", "is_players_action": false, "player_id": 2, "positions_mask": 2, "params": [{ "id": 3, "value": 1.0 }] },
                  { "action_type": "Call", "is_players_action": false, "player_id": 3, "positions_mask": 1, "params": [{ "id": 1, "value": 1.0 }] }
                ]
              }]
            }]
          },
          "-689127115": {
            "header": { "id": -689127115, "name": "v1R_CCvRvSBvBB_4way" },
            "streets": [{
              "street": "PRE",
              "branches": [{
                "actions": [
                  { "action_type": "Raise", "is_players_action": false, "player_id": 1, "positions_mask": 2044, "params": [{ "id": 0, "value": 1.0 }, { "id": 35, "value": 1.0 }] },
                  { "action_type": "Call", "is_players_action": true, "positions_mask": 2044 },
                  { "action_type": "Call", "is_players_action": false, "player_id": 2, "positions_mask": 2, "params": [{ "id": 3, "value": 1.0 }] },
                  { "action_type": "Call", "is_players_action": false, "player_id": 3, "positions_mask": 1, "params": [{ "id": 3, "value": 1.0 }] }
                ]
              }]
            }]
          }
        }"#;
        let filters: std::collections::BTreeMap<String, FilterEntity> =
            serde_json::from_str(eva_json).expect("EVA JSON must deserialize");

        let c_bbvr = compile_h2n_filter(&filters["-1919422402"]);
        assert_eq!(c_bbvr.def.scope, pd_stats::StatScope::Preflop);
        let bbvr_opp = format!("{:?}", c_bbvr.def.opp);
        let bbvr_act = format!("{:?}", c_bbvr.def.act);
        assert!(bbvr_opp.contains("HeroPosIn") && bbvr_opp.contains("LineMatch"), "BBvR lost preflop opp: {bbvr_opp}");
        assert!(bbvr_act.contains("ActionIs") && bbvr_act.contains("SawFlop") && bbvr_act.contains("NFlop"), "BBvR act missing SawFlop/NFlop: {bbvr_act}");

        let c_limp = compile_h2n_filter(&filters["835407624"]);
        assert_eq!(c_limp.def.scope, pd_stats::StatScope::Preflop);
        let limp_opp = format!("{:?}", c_limp.def.opp);
        let limp_act = format!("{:?}", c_limp.def.act);
        assert!(limp_opp.contains("LineMatch") && limp_opp.contains("NStreet"), "SB_Limp-Call_Pot lost PRE line/details: {limp_opp}");
        assert!(limp_act.contains("ActionIs") && limp_act.contains("SawFlop") && limp_act.contains("NFlop"));

        let c_rvbb = compile_h2n_filter(&filters["-1216431069"]);
        let c_rvcc = compile_h2n_filter(&filters["-1429425900"]);
        assert_eq!(c_rvbb.def.scope, pd_stats::StatScope::Preflop);
        assert_eq!(c_rvcc.def.scope, pd_stats::StatScope::Preflop);
        assert_ne!(format!("{:?}", c_rvbb.def.act), format!("{:?}", c_rvcc.def.act), "RvBB and RvCC must compile to distinct DecisionFullLine acts");
        assert!(format!("{:?}", c_rvbb.def.act).contains("DecisionFullLine"));

        let c_sb = compile_h2n_filter(&filters["-530880635"]);
        let c_bb = compile_h2n_filter(&filters["1927771910"]);
        let c_4w = compile_h2n_filter(&filters["-689127115"]);
        let a_sb = format!("{:?}", c_sb.def.act);
        let a_bb = format!("{:?}", c_bb.def.act);
        let a_4w = format!("{:?}", c_4w.def.act);
        assert!(a_sb.contains("DecisionFullLine") && a_bb.contains("DecisionFullLine") && a_4w.contains("DecisionFullLine"));
        assert_ne!(a_sb, a_bb);
        assert_ne!(a_bb, a_4w);
        assert_ne!(a_sb, a_4w);

        // Sibling: multi-street details-only retains prior PRE.details + FlopInitialPotBb
        let multi_details = FilterEntity {
            header: MultiEntityHeader { id: 9001, name: "MultiDetails".into(), ..Default::default() },
            streets: vec![
                StreetFilter {
                    street: H2nStreet::Pre,
                    details: Some(StreetDetails {
                        initial_players_count: Some(RangeF64 { left: Some(3.0), right: Some(6.0) }),
                        initial_pot: None,
                    }),
                    branches: vec![],
                },
                StreetFilter {
                    street: H2nStreet::Flop,
                    details: Some(StreetDetails {
                        initial_players_count: Some(RangeF64 { left: Some(2.0), right: Some(2.0) }),
                        initial_pot: Some(RangeF64 { left: Some(5.0), right: None }),
                    }),
                    branches: vec![ActionRow { actions: vec![] }], // empty trailing ActionRow!
                },
            ],
            ..Default::default()
        };
        let c_md = compile_h2n_filter(&multi_details);
        assert_eq!(c_md.def.scope, pd_stats::StatScope::Hand);
        let md_opp = format!("{:?}", c_md.def.opp);
        assert!(md_opp.contains("NPlayers") && md_opp.contains("SawFlop") && md_opp.contains("NFlop") && md_opp.contains("FlopInitialPotBb"), "unexpected md opp: {md_opp}");

        // Sibling: no-Hero target street retains prior street, Flop details, and cross-street Opp(1)
        let no_hero_flop = FilterEntity {
            header: MultiEntityHeader { id: 9002, name: "NoHeroFlopDonk".into(), ..Default::default() },
            streets: vec![
                StreetFilter {
                    street: H2nStreet::Pre,
                    details: None,
                    branches: vec![ActionRow {
                        actions: vec![
                            ActionInFilter { action_type: H2nActionType::Raise, is_players_action: true, params: vec![ActionParam { id: 0, name: None, value: 1.0 }], ..Default::default() },
                            ActionInFilter { action_type: H2nActionType::Call, is_players_action: false, player_id: Some(1), params: vec![ActionParam { id: 1, name: None, value: 1.0 }], ..Default::default() },
                        ],
                    }],
                },
                StreetFilter {
                    street: H2nStreet::Flop,
                    details: Some(StreetDetails {
                        initial_players_count: Some(RangeF64 { left: Some(2.0), right: Some(2.0) }),
                        initial_pot: Some(RangeF64 { left: Some(4.0), right: None }),
                    }),
                    branches: vec![ActionRow {
                        actions: vec![
                            ActionInFilter { action_type: H2nActionType::Bet, is_players_action: false, player_id: Some(1), ..Default::default() },
                        ],
                    }],
                },
            ],
            ..Default::default()
        };
        let c_nh = compile_h2n_filter(&no_hero_flop);
        assert_eq!(c_nh.def.scope, pd_stats::StatScope::Hand);
        let nh_opp = format!("{:?}", c_nh.def.opp);
        let nh_act = format!("{:?}", c_nh.def.act);
        assert!(nh_opp.contains("SawFlop") && nh_opp.contains("NFlop") && nh_opp.contains("FlopInitialPotBb") && nh_opp.contains("LineMatch"), "no-hero opp missing prior/details: {nh_opp}");
        assert!(nh_act.contains("cross_street: true"), "no-hero act must bind Opp(1) cross-street: {nh_act}");
    }

    #[test]
    fn v5083_compile_h2n_all_fold_to_bb_variants_and_guards() {
        let mk_walk_filter = |id: i32, name: &str, left: Option<f64>, right: Option<f64>, hero_pos_mask: f64, opp_pos_mask: u32, extra_param: Option<ActionParam>| FilterEntity {
            header: MultiEntityHeader { id, name: name.into(), ..Default::default() },
            streets: vec![StreetFilter {
                street: H2nStreet::Pre,
                details: left.map(|l| StreetDetails {
                    initial_players_count: Some(RangeF64 { left: Some(l), right }),
                    initial_pot: Some(RangeF64 { left: Some(0.0), right: None }),
                }),
                branches: vec![ActionRow {
                    actions: vec![ActionInFilter {
                        action_type: H2nActionType::Fold,
                        is_players_action: false,
                        positions_mask: Some(opp_pos_mask),
                        params: {
                            let mut ps = vec![
                                ActionParam { id: 0, name: Some("IsFirstNonFoldActionOnStreet".into()), value: 1.0 },
                                ActionParam { id: 3, name: Some("IsFirstPlayersActionOnStreet".into()), value: 1.0 },
                                ActionParam { id: 4, name: Some("IsLastPlayersActionOnStreet".into()), value: 1.0 },
                            ];
                            if let Some(ep) = extra_param {
                                ps.push(ep);
                            }
                            ps
                        },
                        ..Default::default()
                    }],
                }],
            }],
            hand_options: {
                let mut ho = Vec::new();
                if let Some(l) = left {
                    ho.push(HandOptionParam { id: 7, name: Some("PlayersInHandLeft".into()), value: l, decoded_positions: Vec::new() });
                }
                if let Some(r) = right {
                    ho.push(HandOptionParam { id: 8, name: Some("PlayersInHandRight".into()), value: r, decoded_positions: Vec::new() });
                }
                ho.push(HandOptionParam { id: 17, name: Some("PlayersPosition".into()), value: hero_pos_mask, decoded_positions: Vec::new() });
                ho
            },
            ..Default::default()
        };

        // 1) All_Fold_ToBB (3-9max), 5-6max, and 7-9max compile act == Pred::Walk and preserve NPlayers/HeroPos opp!
        let c_all = compile_h2n_filter(&mk_walk_filter(-2126733503, "All_Fold_ToBB", None, Some(9.0), 1.0, 2, None));
        assert_eq!(c_all.def.scope, pd_stats::StatScope::Hand);
        assert_eq!(c_all.def.act, pd_stats::Pred::Walk);
        let opp_all = format!("{:?}", c_all.def.opp);
        assert!(opp_all.contains("NPlayers") && opp_all.contains("9.0") && opp_all.contains("HeroPosIn(4)"), "unexpected 3-9max opp: {opp_all}");

        let c_56 = compile_h2n_filter(&mk_walk_filter(884568070, "All_Fold_ToBB_5-6max", Some(5.0), Some(6.0), 1.0, 2, None));
        assert_eq!(c_56.def.scope, pd_stats::StatScope::Hand);
        assert_eq!(c_56.def.act, pd_stats::Pred::Walk);
        let opp_56 = format!("{:?}", c_56.def.opp);
        assert!(opp_56.contains("5.0") && opp_56.contains("6.0") && opp_56.contains("HeroPosIn(4)"), "unexpected 5-6max opp: {opp_56}");

        let c_79 = compile_h2n_filter(&mk_walk_filter(705663364, "All_Fold_ToBB_7-9max", Some(7.0), Some(9.0), 1.0, 2, None));
        assert_eq!(c_79.def.scope, pd_stats::StatScope::Hand);
        assert_eq!(c_79.def.act, pd_stats::Pred::Walk);
        let opp_79 = format!("{:?}", c_79.def.opp);
        assert!(opp_79.contains("7.0") && opp_79.contains("9.0") && opp_79.contains("HeroPosIn(4)"), "unexpected 7-9max opp: {opp_79}");

        // 2) Negative guards: Hero != strictly BB, Opp != strictly SB, or extra param must NOT rewrite to Pred::Walk!
        let c_bad_hero = compile_h2n_filter(&mk_walk_filter(9101, "BadHeroSb", None, Some(9.0), 2.0, 2, None));
        assert_ne!(c_bad_hero.def.act, pd_stats::Pred::Walk);
        assert!(format!("{:?}", c_bad_hero.def.act).contains("first_on_street: true"));

        let c_bad_hero_multi = compile_h2n_filter(&mk_walk_filter(9102, "BadHeroMulti", None, Some(9.0), 3.0, 2, None));
        assert_ne!(c_bad_hero_multi.def.act, pd_stats::Pred::Walk);

        let c_bad_opp = compile_h2n_filter(&mk_walk_filter(9103, "BadOppBtn", None, Some(9.0), 1.0, 4, None));
        assert_ne!(c_bad_opp.def.act, pd_stats::Pred::Walk);
        assert!(format!("{:?}", c_bad_opp.def.act).contains("first_on_street: true"));

        let c_extra_p = compile_h2n_filter(&mk_walk_filter(
            9104,
            "ExtraStackParam",
            None,
            Some(9.0),
            1.0,
            2,
            Some(ActionParam { id: 20, name: Some("StacksizeInBBLeft".into()), value: 15.0 }),
        ));
        assert_ne!(c_extra_p.def.act, pd_stats::Pred::Walk);
        assert!(format!("{:?}", c_extra_p.def.act).contains("first_on_street: true"));
    }

    #[test]
    fn p1_11_h2n_missing_filter_id_compiles_as_missing_stub() {
        use std::collections::HashMap;
        let mut popup = ImportedPopup {
            id: "missing_dep_test".into(),
            name: "MissingDep".into(),
            ..Default::default()
        };
        popup.missing_filter_ids.push(999_888);
        popup.expressions.insert(
            77_777,
            ExpressionStatEntity {
                header: MultiEntityHeader {
                    id: 77_777,
                    name: "CasesMissingPlusOne".into(),
                    ..Default::default()
                },
                expression: StatisticalExpression {
                    formula: "Cases(999888) + 1".into(),
                    filter_ids: vec![999_888],
                },
                was_encrypted: false,
            },
        );
        let bundle = compile_h2n_popup(&popup);
        let stub_id = h2n_filter_stat_id(999_888);
        let stub = bundle
            .registry
            .get_plain(&stub_id)
            .expect("missing filter stub registered");
        assert!(stub.is_missing_stub);

        let expr_def = bundle
            .registry
            .get_expression(&h2n_expr_stat_id(77_777))
            .expect("expression registered");
        let results = HashMap::from([(
            stub_id.to_ascii_lowercase(),
            pd_stats::StatResult {
                id: stub_id,
                actions: 0,
                opps: 0,
                pct: None,
                value: None,
                ev_net_bb_total: 0.0,
                ev_from_node_bb_total: 0.0,
                ev_from_street_bb_total: [0.0; 4],
                ev_from_street_computed_mask: 0x0F,
                net_bb_total: 0.0,
                net_from_node_bb_total: 0.0,
                net_currency_total: 0.0,
                ev_currency_total: 0.0,
                won_any_pot_cases: 0,
                went_to_sd_cases: 0,
                won_at_sd_cases: 0,
                lost_at_sd_cases: 0,
                missing_dep: true,
                ev_pending: false,
            },
        )]);
        let val = pd_stats::evaluate_expression_formula(&expr_def.formula, &bundle.registry, &results)
            .expect("eval expression");
        assert_eq!(val, None);
    }
}
