//! Shared custom popup normalization, validation, NUL sanitization, stat resolution,
//! and 1-click `add_stat_to_popup` helpers shared identically by `pd-server` and `pd-ffi`.

use crate::compiler::{h2n_expr_stat_id, h2n_filter_stat_id};
use crate::popupstudio::DerivedCellSpec;
use crate::schema::{
    CURRENT_POPUP_LAYOUT_VERSION, HAlign, ImportedCell, ImportedCellKind, ImportedPage,
    ImportedPopup, PopupTabsPlacement, ResolvedCellStyle, TextCellKind,
};
use pd_stats::{StatDef, StatRegistry, StatValueMode};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

/// Strip stray NUL (`\0`) bytes that occasionally appear in H2N3 XML/binary labels.
pub fn strip_nul(s: &str) -> String {
    if s.contains('\0') {
        s.replace('\0', "")
    } else {
        s.to_string()
    }
}

/// Strip stray NUL (`\0`) bytes in-place.
pub fn strip_nul_in_place(s: &mut String) {
    if s.contains('\0') {
        s.retain(|c| c != '\0');
    }
}

/// Recursively strips stray NUL (`\0`) bytes from all user-visible strings inside an `ImportedPopup`.
pub fn sanitize_imported_popup(popup: &mut ImportedPopup) {
    strip_nul_in_place(&mut popup.id);
    strip_nul_in_place(&mut popup.name);
    if let Some(ref mut d) = popup.description {
        strip_nul_in_place(d);
    }
    for sub in popup.sub_popups.values_mut() {
        strip_nul_in_place(&mut sub.name);
    }
    for page in &mut popup.pages {
        strip_nul_in_place(&mut page.id);
        strip_nul_in_place(&mut page.title);
        strip_nul_in_place(&mut page.path);
        if let Some(ref mut bg) = page.background {
            strip_nul_in_place(bg);
        }
        for cell in &mut page.cells {
            if let Some(ref mut lbl) = cell.label {
                strip_nul_in_place(lbl);
            }
            if let Some(ref mut s) = cell.style.bg {
                strip_nul_in_place(s);
            }
            if let Some(ref mut s) = cell.style.fg {
                strip_nul_in_place(s);
            }
            if let Some(ref mut s) = cell.style.font_family {
                strip_nul_in_place(s);
            }
            if let Some(ref mut s) = cell.style.border_color {
                strip_nul_in_place(s);
            }
            if let Some(ref mut s) = cell.style.border_sides {
                strip_nul_in_place(s);
            }
            match &mut cell.content {
                ImportedCellKind::Text { text, .. } => strip_nul_in_place(text),
                ImportedCellKind::FilterStat { filter_name, .. } => {
                    if let Some(n) = filter_name {
                        strip_nul_in_place(n);
                    }
                }
                ImportedCellKind::ExpressionStat {
                    expression_name,
                    formula,
                    ..
                } => {
                    if let Some(n) = expression_name {
                        strip_nul_in_place(n);
                    }
                    if let Some(f) = formula {
                        strip_nul_in_place(f);
                    }
                }
                ImportedCellKind::BoundStat {
                    stat_key,
                    display,
                    display_metric,
                    ev_street,
                    ..
                } => {
                    strip_nul_in_place(stat_key);
                    if let Some(d) = display {
                        strip_nul_in_place(d);
                    }
                    if let Some(m) = display_metric {
                        strip_nul_in_place(m);
                    }
                    if let Some(s) = ev_street {
                        strip_nul_in_place(s);
                    }
                }
                ImportedCellKind::Badge {
                    name,
                    text,
                    image_file_name,
                    formula,
                } => {
                    strip_nul_in_place(name);
                    if let Some(t) = text {
                        strip_nul_in_place(t);
                    }
                    if let Some(img) = image_file_name {
                        strip_nul_in_place(img);
                    }
                    if let Some(f) = formula {
                        strip_nul_in_place(f);
                    }
                }
                _ => {}
            }
            if cell.style.font_size.is_some_and(|v| !v.is_finite()) {
                cell.style.font_size = None;
            }
            if cell.style.border_width.is_some_and(|v| !v.is_finite()) {
                cell.style.border_width = None;
            }
            if let Some(ref mut pad) = cell.style.padding {
                for p in pad.iter_mut() {
                    if !p.is_finite() {
                        *p = 0.0;
                    }
                }
            }
            for band in &mut cell.style.color_ranges {
                if band.from.is_some_and(|v| !v.is_finite()) {
                    band.from = None;
                }
                if band.to.is_some_and(|v| !v.is_finite()) {
                    band.to = None;
                }
            }
        }
        for panel in &mut page.panels {
            if !panel.x.is_finite() {
                panel.x = 0.0;
            }
            if !panel.y.is_finite() {
                panel.y = 0.0;
            }
        }
    }
    let clean_range = |r: &mut crate::schema::RangeF64| {
        if r.left.is_some_and(|v| !v.is_finite()) {
            r.left = None;
        }
        if r.right.is_some_and(|v| !v.is_finite()) {
            r.right = None;
        }
    };
    for filter in popup.filters.values_mut() {
        for st in &mut filter.streets {
            if let Some(ref mut d) = st.details {
                if let Some(ref mut r) = d.initial_players_count {
                    clean_range(r);
                }
                if let Some(ref mut r) = d.initial_pot {
                    clean_range(r);
                }
            }
            for br in &mut st.branches {
                for act in &mut br.actions {
                    act.params.retain(|p| {
                        if p.value.is_finite() {
                            true
                        } else {
                            let w = format!(
                                "non_finite:action_param:p{}({})",
                                p.id,
                                p.name.as_deref().unwrap_or("param")
                            );
                            if !filter.decode_warnings.contains(&w) {
                                filter.decode_warnings.push(w);
                            }
                            false
                        }
                    });
                    for sr in &mut act.stat_ranges {
                        clean_range(&mut sr.range);
                    }
                }
            }
        }
        filter.hand_options.retain(|opt| {
            if opt.value.is_finite() {
                true
            } else {
                let w = format!(
                    "non_finite:hand_option:p{}({})",
                    opt.id,
                    opt.name.as_deref().unwrap_or("option")
                );
                if !filter.decode_warnings.contains(&w) {
                    filter.decode_warnings.push(w);
                }
                false
            }
        });
        if let Some(ref mut bs) = filter.bet_sizing {
            for opt in &mut bs.options {
                clean_range(&mut opt.amount_range);
                if let Some(ref mut r) = opt.stacksize_to_x_range {
                    clean_range(r);
                }
            }
        }
    }
}

/// Resolves canonical, custom, AND H2N3 stat identifiers (`h2n_f_<id>`, `h2n_e_<id>`,
/// `h2n:<id>`, `h2n:f:<id>`, `h2n:e:<id>`, or raw integer `<id>`) against `registry`.
pub fn resolve_stat_id_in_registry(registry: &StatRegistry, raw_id: &str) -> Option<String> {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(def) = registry.get(trimmed) {
        return Some(match def {
            StatDef::Plain(p) => p.id.clone(),
            StatDef::Expression(e) => e.id.clone(),
        });
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("h2n:") {
        if let Some(fid_s) = rest.strip_prefix("f:") {
            if let Ok(fid) = fid_s.parse::<i32>() {
                let cand = h2n_filter_stat_id(fid);
                if registry.get(&cand).is_some() {
                    return Some(cand);
                }
            }
        } else if let Some(eid_s) = rest.strip_prefix("e:") {
            if let Ok(eid) = eid_s.parse::<i32>() {
                let cand = h2n_expr_stat_id(eid);
                if registry.get(&cand).is_some() {
                    return Some(cand);
                }
            }
        } else if let Ok(num) = rest.parse::<i32>() {
            let f_cand = h2n_filter_stat_id(num);
            if registry.get(&f_cand).is_some() {
                return Some(f_cand);
            }
            let e_cand = h2n_expr_stat_id(num);
            if registry.get(&e_cand).is_some() {
                return Some(e_cand);
            }
        }
    }
    if let Ok(num) = trimmed.parse::<i32>() {
        let f_cand = h2n_filter_stat_id(num);
        if registry.get(&f_cand).is_some() {
            return Some(f_cand);
        }
        let e_cand = h2n_expr_stat_id(num);
        if registry.get(&e_cand).is_some() {
            return Some(e_cand);
        }
    }
    None
}

/// Builds a clean styled label cell for starter & custom popups.
pub fn starter_text(row: u32, col: u32, col_span: u32, text: &str, header: bool) -> ImportedCell {
    ImportedCell {
        panel_idx: 0,
        row,
        col,
        row_span: 1,
        col_span,
        label: Some(text.to_string()),
        content: ImportedCellKind::Text {
            text: text.to_string(),
            text_kind: TextCellKind::Plain,
        },
        style: ResolvedCellStyle {
            bg: None,
            fg: None,
            bold: header,
            align: Some(if header && col_span > 1 {
                HAlign::Center
            } else if col == 0 {
                HAlign::Left
            } else {
                HAlign::Center
            }),
            border_color: None,
            border_sides: Some("trbl".to_string()),
            border_width: Some(1.0),
            ..ResolvedCellStyle::default()
        },
        color_ranges_dependency_id: None,
        assigned_popup_id: None,
        display_options: None,
    }
}

/// Builds a clean styled bound-stat cell for starter & custom popups.
pub fn starter_stat(row: u32, col: u32, stat_key: &str, metric: Option<&str>) -> ImportedCell {
    ImportedCell {
        panel_idx: 0,
        row,
        col,
        row_span: 1,
        col_span: 1,
        label: Some(stat_key.to_string()),
        content: ImportedCellKind::BoundStat {
            stat_key: stat_key.to_string(),
            display: None,
            display_metric: metric.map(String::from),
            ev_street: None,
            omit_unit: true,
        },
        style: ResolvedCellStyle {
            bg: None,
            fg: None,
            align: Some(HAlign::Center),
            border_color: None,
            border_sides: Some("trbl".to_string()),
            border_width: Some(1.0),
            decimals: Some(match metric {
                Some("count") => 0,
                Some("bb_per_100") | Some("ev_bb_per_100") | Some("ev_bb_per_case") => 2,
                _ => 1,
            }),
            ..ResolvedCellStyle::default()
        },
        color_ranges_dependency_id: None,
        assigned_popup_id: None,
        display_options: None,
    }
}

/// Returns the default `display_metric` override (`Some("raw_number")` / `Some("count")` / `None`)
/// for a stat registered in `reg`.
pub fn default_metric_for_stat(reg: &StatRegistry, canonical_id: &str) -> Option<&'static str> {
    match reg.get(canonical_id) {
        Some(StatDef::Expression(_)) => Some("raw_number"),
        Some(StatDef::Plain(p)) => match p.value_mode {
            StatValueMode::Frequency => None,
            StatValueMode::Mean { .. } => Some("raw_number"),
            StatValueMode::Count => Some("count"),
        },
        None => None,
    }
}

/// Normalizes, validates grid limits, and checks bound stat references on a custom popup.
/// Returns non-fatal warnings for unknown stat keys.
pub fn normalize_and_validate_custom_popup(
    popup: &mut ImportedPopup,
    name_override: Option<&str>,
    reg: &StatRegistry,
) -> std::result::Result<Vec<String>, String> {
    if let Some(ov) = name_override.map(str::trim).filter(|s| !s.is_empty()) {
        popup.name = ov.to_string();
    }
    popup.name = strip_nul(popup.name.trim());
    if popup.name.is_empty() {
        return Err("popup name cannot be empty".to_string());
    }
    if popup.pages.is_empty() {
        return Err("popup must contain at least one page".to_string());
    }
    if popup.pages.len() > 200 {
        return Err("popup exceeds maximum limit of 200 pages".to_string());
    }
    if popup.source_format.trim().is_empty() {
        popup.source_format = "custom_api".to_string();
    }
    if popup.id.trim().is_empty() {
        let mut slug = String::new();
        let mut prev_dash = false;
        for c in popup.name.chars() {
            if c.is_ascii_alphanumeric() {
                slug.push(c.to_ascii_lowercase());
                prev_dash = false;
            } else if !prev_dash && !slug.is_empty() {
                slug.push('-');
                prev_dash = true;
            }
            if slug.len() >= 40 {
                break;
            }
        }
        let clean_slug = slug.trim_matches('-');
        let needs_hash = clean_slug.is_empty() || !popup.name.is_ascii();
        if needs_hash {
            let digest = Sha256::digest(popup.name.as_bytes());
            let short_hash = format!(
                "{:02x}{:02x}{:02x}{:02x}",
                digest[0], digest[1], digest[2], digest[3]
            );
            popup.id = if clean_slug.is_empty() {
                format!("custom-{short_hash}")
            } else {
                format!("custom-{clean_slug}-{short_hash}")
            };
        } else {
            popup.id = format!("custom-{clean_slug}");
        }
    }
    popup.layout_version = CURRENT_POPUP_LAYOUT_VERSION;

    const MAX_GRID_DIM: u32 = 200;
    let mut warnings: Vec<String> = Vec::new();
    let mut warned_keys: HashSet<String> = HashSet::new();

    for (idx, page) in popup.pages.iter_mut().enumerate() {
        if page.title.trim().is_empty() {
            page.title = format!("Tab {}", idx + 1);
        }
        if page.id.trim().is_empty() {
            page.id = format!("page_{}", idx + 1);
        }
        if page.path.trim().is_empty() {
            page.path = page.title.clone();
        }
        if page.tab_id == 0 {
            page.tab_id = (idx + 1) as i32;
        }
        if page.rows > MAX_GRID_DIM || page.cols > MAX_GRID_DIM {
            return Err(format!(
                "page '{}' dimensions ({}x{}) exceed maximum {}x{} grid limit",
                page.title, page.rows, page.cols, MAX_GRID_DIM, MAX_GRID_DIM
            ));
        }
        let mut max_r = page.rows;
        let mut max_c = page.cols;
        let page_title = page.title.clone();
        let mut check_stat_key = |raw_key: &str| {
            let k = raw_key.trim();
            if !k.is_empty()
                && resolve_stat_id_in_registry(reg, k).is_none()
                && warned_keys.insert(k.to_ascii_lowercase())
            {
                warnings.push(format!(
                    "stat '{k}' on page '{page_title}' is not in built-in or custom stats registry"
                ));
            }
        };
        for cell in &mut page.cells {
            if cell.row_span == 0 {
                cell.row_span = 1;
            }
            if cell.col_span == 0 {
                cell.col_span = 1;
            }
            if cell.row >= MAX_GRID_DIM
                || cell.col >= MAX_GRID_DIM
                || cell.row.saturating_add(cell.row_span) > MAX_GRID_DIM
                || cell.col.saturating_add(cell.col_span) > MAX_GRID_DIM
            {
                return Err(format!(
                    "cell at ({},{}) span ({}x{}) on page '{}' exceeds {}x{} grid limit",
                    cell.row,
                    cell.col,
                    cell.row_span,
                    cell.col_span,
                    page_title,
                    MAX_GRID_DIM,
                    MAX_GRID_DIM
                ));
            }
            max_r = max_r.max(cell.row.saturating_add(cell.row_span));
            max_c = max_c.max(cell.col.saturating_add(cell.col_span));
            match &cell.content {
                ImportedCellKind::BoundStat {
                    stat_key,
                    display_metric,
                    ..
                } => {
                    check_stat_key(stat_key);
                    if let Some(raw_m) = display_metric.as_deref() {
                        let m = raw_m.trim();
                        if !m.is_empty()
                            && !matches!(
                                m,
                                "frequency_pct"
                                    | "count"
                                    | "bb_per_100"
                                    | "ev_bb_per_100"
                                    | "ev_bb_per_case"
                                    | "raw_number"
                            )
                        {
                            return Err(format!(
                                "invalid display_metric '{m}' on page '{page_title}' (allowed: frequency_pct, count, bb_per_100, ev_bb_per_100, ev_bb_per_case, raw_number)"
                            ));
                        }
                    }
                }
                ImportedCellKind::Derived { spec } => match spec {
                    DerivedCellSpec::Argmin { binds, tie_order } => {
                        if binds.is_empty() {
                            return Err(format!(
                                "derived argmin cell on page '{page_title}' requires non-empty binds"
                            ));
                        }
                        if tie_order.len() != binds.len()
                            || tie_order.iter().any(|&ti| ti >= binds.len())
                        {
                            return Err(format!(
                                "derived argmin cell on page '{page_title}' has invalid tieOrder"
                            ));
                        }
                        for b in binds {
                            check_stat_key(b);
                        }
                    }
                    DerivedCellSpec::Sum { binds } => {
                        if binds.is_empty() {
                            return Err(format!(
                                "derived sum cell on page '{page_title}' requires non-empty binds"
                            ));
                        }
                        for b in binds {
                            check_stat_key(b);
                        }
                    }
                    DerivedCellSpec::Score { scale, terms } => {
                        if !scale.is_finite() || *scale <= 0.0 || terms.is_empty() {
                            return Err(format!(
                                "derived score cell on page '{page_title}' requires positive scale and non-empty terms"
                            ));
                        }
                        for t in terms {
                            for b in &t.binds {
                                check_stat_key(b);
                            }
                            if let Some(ref p) = t.presence {
                                check_stat_key(p);
                            }
                        }
                    }
                },
                _ => {}
            }
        }
        page.rows = max_r.max(1);
        page.cols = max_c.max(1);
    }

    sanitize_imported_popup(popup);
    Ok(warnings)
}

/// Inserts or updates a stat row on `page`, returning `(row, already_present)`.
pub fn upsert_stat_cell_on_page(
    page: &mut ImportedPage,
    stat_id: &str,
    label: &str,
    metric: Option<&str>,
) -> std::result::Result<(u32, bool), String> {
    let existing = page.cells.iter().position(|c| match &c.content {
        ImportedCellKind::BoundStat { stat_key, .. } => stat_key.eq_ignore_ascii_case(stat_id),
        _ => false,
    });
    if let Some(idx) = existing {
        let (row, col, panel_idx) = {
            let cell = &mut page.cells[idx];
            cell.label = Some(label.to_string());
            if let ImportedCellKind::BoundStat { display_metric, .. } = &mut cell.content {
                *display_metric = metric.map(String::from);
            }
            (cell.row, cell.col, cell.panel_idx)
        };
        if col > 0 {
            if let Some(lbl_cell) = page.cells.iter_mut().find(|c| {
                c.panel_idx == panel_idx
                    && c.row == row
                    && c.col + c.col_span == col
                    && matches!(c.content, ImportedCellKind::Text { .. })
            }) {
                lbl_cell.label = Some(label.to_string());
                if let ImportedCellKind::Text { text, .. } = &mut lbl_cell.content {
                    *text = label.to_string();
                }
            }
        }
        return Ok((row, true));
    }

    let target_row = if page.cells.is_empty() {
        page.cells.push(starter_text(0, 0, 1, "Стат", true));
        page.cells.push(starter_text(0, 1, 1, "Значение", true));
        1
    } else {
        page.cells
            .iter()
            .filter(|c| c.panel_idx == 0)
            .map(|c| c.row.saturating_add(c.row_span.max(1)))
            .max()
            .unwrap_or(0)
    };
    if target_row >= 200 {
        return Err("popup page exceeds maximum 200 rows limit".to_string());
    }

    page.cells.push(starter_text(target_row, 0, 1, label, false));
    page.cells.push(starter_stat(target_row, 1, stat_id, metric));
    page.rows = page.rows.max(target_row + 1);
    page.cols = page.cols.max(2);
    if let Some(ref mut layout) = page.layout {
        if !layout.row_heights.is_empty() {
            while layout.row_heights.len() < page.rows as usize {
                let h = *layout.row_heights.last().unwrap_or(&24);
                layout.row_heights.push(h);
            }
        }
        if !layout.col_widths.is_empty() {
            while layout.col_widths.len() < page.cols as usize {
                layout.col_widths.push(96);
            }
        }
    }
    Ok((target_row, false))
}

/// Applies the shared 1-click "add stat to popup" mutation onto `popup` (finding or creating
/// the target page, upserting the stat cell, and normalizing/sanitizing the popup).
pub fn apply_stat_to_popup(
    popup: &mut ImportedPopup,
    is_new_popup: bool,
    page_id: Option<&str>,
    new_page_title: Option<&str>,
    canonical_id: &str,
    label: &str,
    metric: Option<&str>,
    reg: &StatRegistry,
) -> std::result::Result<(String, String, u32, bool), String> {
    let page_idx = if let Some(req_pid) = page_id.map(str::trim).filter(|s| !s.is_empty()) {
        popup
            .pages
            .iter()
            .position(|p| p.id == req_pid)
            .ok_or_else(|| format!("page '{req_pid}' not found in popup"))?
    } else {
        let page_title = new_page_title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Мои статы");
        if let Some(idx) = popup
            .pages
            .iter()
            .position(|p| p.title.eq_ignore_ascii_case(page_title))
        {
            idx
        } else {
            let next_tab_id = popup.pages.iter().map(|p| p.tab_id).max().unwrap_or(0) + 1;
            let pid_str = format!("custom_tab_{next_tab_id}");
            popup.pages.push(ImportedPage {
                id: pid_str,
                title: page_title.to_string(),
                path: page_title.to_string(),
                tab_id: next_tab_id,
                rows: 2,
                cols: 2,
                ..ImportedPage::default()
            });
            popup.pages.len() - 1
        }
    };

    let (row, already_present) =
        upsert_stat_cell_on_page(&mut popup.pages[page_idx], canonical_id, label, metric)?;
    let out_page_id = popup.pages[page_idx].id.clone();
    let out_page_title = popup.pages[page_idx].title.clone();

    if is_new_popup {
        let _ = normalize_and_validate_custom_popup(popup, None, reg)?;
    } else {
        sanitize_imported_popup(popup);
    }

    Ok((out_page_id, out_page_title, row, already_present))
}

/// Builds a fresh empty `ImportedPopup` shell for `"custom"` popups.
pub fn new_empty_custom_popup(name: &str) -> ImportedPopup {
    ImportedPopup {
        source_format: "custom".to_string(),
        id: String::new(),
        name: name.to_string(),
        layout_version: CURRENT_POPUP_LAYOUT_VERSION,
        tabs_placement: PopupTabsPlacement::TopLeft,
        ..ImportedPopup::default()
    }
}
