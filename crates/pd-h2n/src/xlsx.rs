use crate::popupstudio::evaluate_derived_cell;
use crate::schema::*;
use rust_xlsxwriter::{Color, Format, FormatAlign, FormatBorder, Workbook, Worksheet, XlsxError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ExportXlsxError {
    #[error("Excel writer error: {0}")]
    Xlsx(#[from] XlsxError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

// ============================================================================
// Evaluation Context & Honest Value Representation (`--` for NO_DATA, never 0)
// ============================================================================

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricKind {
    #[default]
    FrequencyPct,
    Count,
    EvBbPerCase,
    EvBbPer100,
    BbPer100,
    RawNumber,
}

impl MetricKind {
    pub fn from_str_opt(s: Option<&str>) -> Self {
        match s {
            Some("frequency_pct") => Self::FrequencyPct,
            Some("count") => Self::Count,
            Some("ev_bb_per_case") => Self::EvBbPerCase,
            Some("ev_bb_per_100") => Self::EvBbPer100,
            Some("bb_per_100") => Self::BbPer100,
            _ => Self::FrequencyPct,
        }
    }

    pub fn excel_num_fmt(self, decimals: Option<u8>, omit_unit: bool) -> String {
        match self {
            Self::Count => "#,##0".to_string(),
            Self::FrequencyPct => {
                let d = decimals.unwrap_or(1);
                let base = match d {
                    0 => "0",
                    1 => "0.0",
                    2 => "0.00",
                    _ => "0.000",
                };
                if omit_unit {
                    base.to_string()
                } else {
                    format!("{base}\"%\"")
                }
            }
            Self::EvBbPerCase | Self::EvBbPer100 | Self::BbPer100 | Self::RawNumber => {
                let d = decimals.unwrap_or(2);
                match d {
                    0 => "0".to_string(),
                    1 => "0.0".to_string(),
                    2 => "0.00".to_string(),
                    _ => "0.000".to_string(),
                }
            }
        }
    }
}

/// Evaluated stat result with strict honesty:
/// `value == None` OR `!value.is_finite()` OR `opportunities == Some(0)` ALWAYS renders as `"--"`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatEvalValue {
    pub value: Option<f64>,
    pub actions: Option<u64>,
    pub opportunities: Option<u64>,
    #[serde(default)]
    pub metric: MetricKind,
}

impl StatEvalValue {
    pub fn no_data() -> Self {
        Self {
            value: None,
            actions: None,
            opportunities: Some(0),
            metric: MetricKind::FrequencyPct,
        }
    }

    pub fn frequency(actions: u64, opportunities: u64) -> Self {
        let value = if opportunities == 0 {
            None
        } else {
            Some((actions as f64) * 100.0 / (opportunities as f64))
        };
        Self {
            value,
            actions: Some(actions),
            opportunities: Some(opportunities),
            metric: MetricKind::FrequencyPct,
        }
    }

    pub fn numeric(value: f64, opportunities: u64, metric: MetricKind) -> Self {
        Self {
            value: if opportunities == 0 || !value.is_finite() {
                None
            } else {
                Some(value)
            },
            actions: None,
            opportunities: Some(opportunities),
            metric,
        }
    }

    pub fn is_no_data(&self) -> bool {
        if matches!(self.opportunities, Some(0)) {
            return true;
        }
        match self.value {
            Some(v) => !v.is_finite(),
            None => true,
        }
    }

    pub fn sample_count(&self) -> Option<u64> {
        self.opportunities.or(self.actions)
    }

    pub fn sample_label(&self) -> String {
        if self.is_no_data() {
            return String::new();
        }
        match (self.actions, self.opportunities) {
            (Some(a), Some(o)) => format!("{a} / {o}"),
            (None, Some(o)) => format!("n = {o}"),
            (Some(a), None) => format!("n = {a}"),
            (None, None) => String::new(),
        }
    }
}

/// Optional live stat values supplied when exporting an `ImportedPopup` to `.xlsx`.
#[derive(Debug, Clone, Default)]
pub struct PopupEvalContext {
    pub by_filter_id: BTreeMap<i32, StatEvalValue>,
    pub by_expression_id: BTreeMap<i32, StatEvalValue>,
    pub by_stat_key: BTreeMap<String, StatEvalValue>,
    /// When `true` and no values exist for a stat cell, prints `"--"` (honest NO_DATA).
    /// When `false` (template preview mode), prints `"--"` for missing stats too (never `0`!).
    pub show_stat_names_when_empty: bool,
}

// ============================================================================
// Research Matrix Export Input (mean / n / min..max / sigma — NEVER median!)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResearchMatrixSubject {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResearchMatrixRow {
    pub stat_key: String,
    pub label: String,
    #[serde(default)]
    pub metric: MetricKind,
    #[serde(default)]
    pub is_total: bool,
    #[serde(default)]
    pub min_sample: Option<u64>,
    #[serde(default)]
    pub color_ranges: Vec<ResolvedColorBand>,
    #[serde(default)]
    pub decimals: Option<u8>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResearchMatrixExport {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub database_tag: Option<String>,
    pub subjects: Vec<ResearchMatrixSubject>,
    pub rows: Vec<ResearchMatrixRow>,
    /// `values[subject_id][stat_key] = StatEvalValue`
    pub values: BTreeMap<String, BTreeMap<String, StatEvalValue>>,
    #[serde(default = "default_true")]
    pub show_sample_rows: bool,
    #[serde(default = "default_true")]
    pub show_summary_columns: bool,
}

fn default_true() -> bool {
    true
}

// ============================================================================
// Helpers: Hex Colors, Sheet Names, Color Ranges & minSample Dimming
// ============================================================================

const DEFAULT_MUTED_FG: &str = "#89939f";
const DEFAULT_PAPER_BG: &str = "#ffffff";
const DEFAULT_INK_FG: &str = "#1f2933";
const DEFAULT_BORDER: &str = "#424951";
const DEFAULT_HEADER_BG: &str = "#202427";
const DEFAULT_HEADER_FG: &str = "#efebe4";
const DEFAULT_TOTAL_BG: &str = "#26332c";
const DEFAULT_TOTAL_FG: &str = "#e8b873";

fn parse_rgb_u32(hex: &str) -> Option<u32> {
    let h = hex.trim().strip_prefix('#')?;
    if !h.is_ascii() {
        return None;
    }
    if h.len() == 6 {
        u32::from_str_radix(h, 16).ok()
    } else if h.len() == 3 {
        let mut chars = h.chars();
        let r = chars.next()?.to_digit(16)?;
        let g = chars.next()?.to_digit(16)?;
        let b = chars.next()?.to_digit(16)?;
        Some((((r << 4) | r) << 16) | (((g << 4) | g) << 8) | ((b << 4) | b))
    } else if h.len() == 8 {
        // #AARRGGBB -> RGB
        u32::from_str_radix(&h[2..8], 16).ok()
    } else {
        None
    }
}

fn color_from_hex(hex: &str) -> Option<Color> {
    parse_rgb_u32(hex).map(Color::RGB)
}

fn color_from_hex_or(raw: &str, fallback_rgb: u32) -> Color {
    color_from_hex(raw)
        .or_else(|| crate::decoder::normalize_h2n_color(raw).and_then(|c| color_from_hex(&c.hex)))
        .unwrap_or(Color::RGB(fallback_rgb))
}

/// Sanitizes an Excel worksheet name (<= 31 chars, strips forbidden chars, ensures uniqueness).
pub fn sanitize_excel_sheet_name(raw: &str, used: &mut HashSet<String>) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '\\' | '/' | '?' | '*' | '[' | ']' | ':' => ' ',
            _ if c.is_control() => ' ',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('\'').trim();
    let base = if trimmed.is_empty() { "Sheet" } else { trimmed };

    let take_chars = |s: &str, max_len: usize| -> String {
        s.chars().take(max_len).collect::<String>().trim().to_string()
    };

    let candidate = take_chars(base, 31);
    let candidate = if candidate.is_empty() {
        "Sheet".to_string()
    } else {
        candidate
    };
    if used.insert(candidate.to_lowercase()) {
        return candidate;
    }

    for n in 2..=9999 {
        let suffix = format!(" ({n})");
        let prefix_max = 31usize.saturating_sub(suffix.len());
        let name = format!("{}{}", take_chars(base, prefix_max), suffix);
        if used.insert(name.to_lowercase()) {
            return name;
        }
    }
    "Sheet_Overflow".to_string()
}

fn match_color_range(value: f64, ranges: &[ResolvedColorBand]) -> Option<&str> {
    for band in ranges {
        let ge_lo = band.from.map(|lo| value >= lo).unwrap_or(true);
        let le_hi = band.to.map(|hi| value <= hi).unwrap_or(true);
        if ge_lo && le_hi {
            return Some(band.fg.as_str());
        }
    }
    None
}

fn apply_borders(mut fmt: Format, color_hex: &str, sides: &str) -> Format {
    let Some(c) = color_from_hex(color_hex) else {
        return fmt;
    };
    for ch in sides.chars() {
        fmt = match ch {
            't' => fmt.set_border_top(FormatBorder::Thin).set_border_top_color(c),
            'r' => fmt
                .set_border_right(FormatBorder::Thin)
                .set_border_right_color(c),
            'b' => fmt
                .set_border_bottom(FormatBorder::Thin)
                .set_border_bottom_color(c),
            'l' => fmt
                .set_border_left(FormatBorder::Thin)
                .set_border_left_color(c),
            _ => fmt,
        };
    }
    fmt
}

// ============================================================================
// Popup `.xlsx` Exporter
// ============================================================================

/// Builds an Excel `.xlsx` workbook for any `ImportedPopup` (H2N3 or PopupStudio) and writes to `dest_path`.
pub fn export_popup_xlsx(
    popup: &ImportedPopup,
    eval: &PopupEvalContext,
    dest_path: impl AsRef<Path>,
) -> Result<(), ExportXlsxError> {
    let mut wb = build_popup_workbook(popup, eval)?;
    wb.save(dest_path)?;
    Ok(())
}

/// Builds an Excel `.xlsx` workbook for any `ImportedPopup` and returns the raw `.xlsx` bytes.
pub fn export_popup_xlsx_bytes(
    popup: &ImportedPopup,
    eval: &PopupEvalContext,
) -> Result<Vec<u8>, ExportXlsxError> {
    let mut wb = build_popup_workbook(popup, eval)?;
    Ok(wb.save_to_buffer()?)
}

fn build_popup_workbook(
    popup: &ImportedPopup,
    eval: &PopupEvalContext,
) -> Result<Workbook, ExportXlsxError> {
    let mut wb = Workbook::new();
    let mut used_names = HashSet::new();

    if popup.pages.is_empty() {
        let ws = wb.add_worksheet();
        let name = sanitize_excel_sheet_name(&popup.name, &mut used_names);
        ws.set_name(&name)?;
        ws.write_string(0, 0, "--")?;
        return Ok(wb);
    }

    for page in &popup.pages {
        let ws = wb.add_worksheet();
        let sheet_name = sanitize_excel_sheet_name(&page.path, &mut used_names);
        ws.set_name(&sheet_name)?;
        render_popup_page_to_worksheet(ws, page, eval)?;
    }

    Ok(wb)
}

enum EvaluatedRenderCell {
    Text(String),
    Number {
        value: f64,
        metric: MetricKind,
        decimals: Option<u8>,
        omit_unit: bool,
        dimmed: bool,
        range_fg: Option<String>,
    },
    NoData,
    Blank,
}

fn evaluate_imported_cell(
    cell: &ImportedCell,
    eval: &PopupEvalContext,
) -> EvaluatedRenderCell {
    let finish_stat = |ev: Option<&StatEvalValue>,
                       metric_override: Option<MetricKind>,
                       display_opps: bool,
                       omit_unit: bool|
     -> EvaluatedRenderCell {
        let Some(ev) = ev else {
            return EvaluatedRenderCell::NoData;
        };
        if ev.is_no_data() {
            return EvaluatedRenderCell::NoData;
        }
        if display_opps {
            return match ev.opportunities {
                Some(o) if o > 0 => EvaluatedRenderCell::Number {
                    value: o as f64,
                    metric: MetricKind::Count,
                    decimals: Some(0),
                    omit_unit: true,
                    dimmed: false,
                    range_fg: None,
                },
                _ => EvaluatedRenderCell::NoData,
            };
        }
        let val = ev.value.unwrap();
        let sample = ev.sample_count();
        let dimmed = cell
            .style
            .min_sample
            .map(|ms| sample.map(|s| s < ms).unwrap_or(true))
            .unwrap_or(false);
        let range_fg = if dimmed {
            None
        } else {
            match_color_range(val, &cell.style.color_ranges).map(str::to_string)
        };
        EvaluatedRenderCell::Number {
            value: val,
            metric: metric_override.unwrap_or(ev.metric),
            decimals: cell.style.decimals,
            omit_unit,
            dimmed,
            range_fg,
        }
    };

    match &cell.content {
        ImportedCellKind::Empty => {
            if let Some(lbl) = &cell.label {
                EvaluatedRenderCell::Text(lbl.clone())
            } else {
                EvaluatedRenderCell::Blank
            }
        }
        ImportedCellKind::Text { text, .. } => EvaluatedRenderCell::Text(text.clone()),
        ImportedCellKind::FilterStat {
            filter_id,
            filter_name,
            ..
        } => {
            if let Some(ev) = eval.by_filter_id.get(filter_id) {
                finish_stat(Some(ev), None, false, true)
            } else if eval.show_stat_names_when_empty {
                EvaluatedRenderCell::Text(
                    filter_name
                        .clone()
                        .unwrap_or_else(|| format!("F[{filter_id}]")),
                )
            } else {
                EvaluatedRenderCell::NoData
            }
        }
        ImportedCellKind::ExpressionStat {
            expression_id,
            expression_name,
            ..
        } => {
            if let Some(ev) = eval.by_expression_id.get(expression_id) {
                finish_stat(Some(ev), None, false, true)
            } else if eval.show_stat_names_when_empty {
                EvaluatedRenderCell::Text(
                    expression_name
                        .clone()
                        .unwrap_or_else(|| format!("E[{expression_id}]")),
                )
            } else {
                EvaluatedRenderCell::NoData
            }
        }
        ImportedCellKind::BoundStat {
            stat_key,
            display,
            display_metric,
            omit_unit,
            ..
        } => {
            let metric_override = display_metric
                .as_deref()
                .map(|m| MetricKind::from_str_opt(Some(m)));
            let display_opps = display.as_deref() == Some("opportunities");
            finish_stat(
                eval.by_stat_key.get(stat_key),
                metric_override,
                display_opps,
                *omit_unit,
            )
        }
        ImportedCellKind::Derived { spec } => {
            let val_opt = evaluate_derived_cell(spec, |key| {
                let ev = eval.by_stat_key.get(key)?;
                Some((ev.value, ev.opportunities))
            });
            match val_opt {
                Some(v) => {
                    let range_fg =
                        match_color_range(v, &cell.style.color_ranges).map(str::to_string);
                    EvaluatedRenderCell::Number {
                        value: v,
                        metric: MetricKind::RawNumber,
                        decimals: cell.style.decimals.or(Some(1)),
                        omit_unit: true,
                        dimmed: false,
                        range_fg,
                    }
                }
                None => EvaluatedRenderCell::NoData,
            }
        }
        ImportedCellKind::HandsCounter { filter_id } => {
            if let Some(ev) = eval.by_filter_id.get(filter_id) {
                finish_stat(Some(ev), Some(MetricKind::Count), true, true)
            } else {
                EvaluatedRenderCell::NoData
            }
        }
        ImportedCellKind::Badge { name, text, .. } => {
            EvaluatedRenderCell::Text(text.clone().unwrap_or_else(|| name.clone()))
        }
        ImportedCellKind::PostflopDiagram { filter_id, .. } => {
            EvaluatedRenderCell::Text(format!("[PostflopDiagram:{filter_id}]"))
        }
        ImportedCellKind::PreflopDiagram { filter_id, .. } => {
            EvaluatedRenderCell::Text(format!("[PreflopDiagram:{filter_id}]"))
        }
        ImportedCellKind::SystemStat { system_kind } => {
            EvaluatedRenderCell::Text(format!("[{:?}]", system_kind))
        }
        ImportedCellKind::NotesIcon => EvaluatedRenderCell::Text("[Notes]".to_string()),
    }
}

fn render_popup_page_to_worksheet(
    ws: &mut Worksheet,
    page: &ImportedPage,
    eval: &PopupEvalContext,
) -> Result<(), ExportXlsxError> {
    let theme = page.theme.as_ref();
    let default_font = theme
        .and_then(|t| t.font.as_deref())
        .unwrap_or("Segoe UI");
    let canvas_bg = theme
        .and_then(|t| t.canvas_bg.as_deref().or(t.cell_bg.as_deref()))
        .or(page.background.as_deref())
        .unwrap_or(DEFAULT_PAPER_BG);
    let default_fg = theme
        .and_then(|t| t.cell_fg.as_deref())
        .unwrap_or(DEFAULT_INK_FG);
    let muted_fg = theme
        .and_then(|t| t.placeholder_fg.as_deref())
        .unwrap_or(DEFAULT_MUTED_FG);
    let grid_lines = theme.and_then(|t| t.grid_lines).unwrap_or(false);
    ws.set_screen_gridlines(grid_lines);

    // Apply layout column widths & row heights when present (clamped to Excel sheet bounds).
    const EXCEL_MAX_ROWS: u32 = 1_048_576;
    const EXCEL_MAX_COLS: u32 = 16_384;
    const MAX_MERGE_CELLS: u64 = 4_096;

    if let Some(layout) = &page.layout {
        let max_layout_cols = page.cols.min(EXCEL_MAX_COLS);
        for col in 0..max_layout_cols {
            let px = layout
                .col_widths
                .get(col as usize)
                .copied()
                .or(layout.col_width)
                .unwrap_or(70);
            let width = ((px as f64) / 6.5).clamp(4.0, 64.0);
            ws.set_column_width(col as u16, width)?;
        }
        let max_layout_rows = page.rows.min(EXCEL_MAX_ROWS);
        for row in 0..max_layout_rows {
            let px = layout
                .row_heights
                .get(row as usize)
                .copied()
                .or(layout.row_height)
                .unwrap_or(20);
            let height = ((px as f64) * 0.85).clamp(10.0, 120.0);
            ws.set_row_height(row, height)?;
        }
    }

    // Compute non-overlapping (row_offset, col_offset) per panel when an H2N3 page holds 2+ tables.
    let mut panel_offsets: BTreeMap<u16, (u32, u32)> = BTreeMap::new();
    if page.panels.len() > 1 {
        let mut sorted: Vec<&ImportedPanelMeta> = page.panels.iter().collect();
        sorted.sort_by(|a, b| {
            a.y.partial_cmp(&b.y)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
        });
        let min_x = sorted.iter().map(|p| p.x).fold(f64::INFINITY, f64::min);
        let min_y = sorted.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
        // Approximate cell grid placement from (x, y), then push cleanly past any overlap.
        let mut placed: Vec<(u16, u32, u32, u32, u32, f64, f64)> = Vec::with_capacity(sorted.len());
        for p in sorted {
            let rx = (p.x - min_x).max(0.0);
            let ry = (p.y - min_y).max(0.0);
            let mut r_off = (ry / 18.0).round() as u32;
            let mut c_off = (rx / 36.0).round() as u32;
            let pr = p.rows.max(1);
            let pc = p.cols.max(1);
            for _ in 0..8 {
                let mut moved = false;
                for &(_, jr, jc, jh, jw, jrx, jry) in &placed {
                    let h_ov = c_off < jc + jw + 1 && jc < c_off + pc + 1;
                    let v_ov = r_off < jr + jh + 1 && jr < r_off + pr + 1;
                    if h_ov && v_ov {
                        let dx = (rx - jrx).abs();
                        let dy = (ry - jry).abs();
                        if dx >= dy {
                            c_off = c_off.max(jc + jw + 1);
                        } else {
                            r_off = r_off.max(jr + jh + 1);
                        }
                        moved = true;
                    }
                }
                if !moved {
                    break;
                }
            }
            placed.push((p.panel_idx, r_off, c_off, pr, pc, rx, ry));
            panel_offsets.insert(p.panel_idx, (r_off, c_off));
        }
    }

    // Track covered merged coordinates so overlapping cells never corrupt Excel XML.
    let mut merged_covered: HashSet<(u32, u32)> = HashSet::new();

    for cell in &page.cells {
        let (row_off, col_off) = panel_offsets.get(&cell.panel_idx).copied().unwrap_or((0, 0));
        let Some(abs_row) = cell.row.checked_add(row_off) else {
            continue;
        };
        let Some(abs_col) = cell.col.checked_add(col_off) else {
            continue;
        };
        if abs_row >= EXCEL_MAX_ROWS || abs_col >= EXCEL_MAX_COLS {
            continue;
        }
        if merged_covered.contains(&(abs_row, abs_col)) {
            continue;
        }
        let r0 = abs_row;
        let c0 = abs_col as u16;
        let raw_r_span = cell.row_span.max(1).min(EXCEL_MAX_ROWS - abs_row);
        let raw_c_span = cell.col_span.max(1).min(EXCEL_MAX_COLS - abs_col);
        let (r_span, c_span) =
            if (raw_r_span as u64).saturating_mul(raw_c_span as u64) > MAX_MERGE_CELLS {
                (1, 1)
            } else {
                (raw_r_span, raw_c_span)
            };
        let r1 = r0 + r_span - 1;
        let c1 = (abs_col + c_span - 1) as u16;
        let is_merged = r_span > 1 || c_span > 1;
        if is_merged {
            for r in r0..=r1 {
                for c in abs_col..=(abs_col + c_span - 1) {
                    if r != r0 || c != abs_col {
                        merged_covered.insert((r, c));
                    }
                }
            }
        }

        let rendered = evaluate_imported_cell(cell, eval);

        let mut fmt = Format::new();
        let font_name = cell.style.font_family.as_deref().unwrap_or(default_font);
        fmt = fmt.set_font_name(font_name);
        let font_size = cell
            .style
            .font_size
            .or_else(|| theme.and_then(|t| t.value_size.map(f64::from)))
            .unwrap_or(10.0)
            .clamp(6.0, 36.0);
        fmt = fmt.set_font_size(font_size);
        if cell.style.bold {
            fmt = fmt.set_bold();
        }
        if cell.style.underline {
            fmt = fmt.set_underline(rust_xlsxwriter::FormatUnderline::Single);
        }

        let bg_hex = cell.style.bg.as_deref().unwrap_or(canvas_bg);
        if let Some(c) = color_from_hex(bg_hex) {
            fmt = fmt.set_background_color(c);
        }

        let fg_hex: &str = match &rendered {
            EvaluatedRenderCell::NoData => muted_fg,
            EvaluatedRenderCell::Number {
                dimmed, range_fg, ..
            } => {
                if *dimmed {
                    muted_fg
                } else if let Some(rfg) = range_fg.as_deref() {
                    rfg
                } else {
                    cell.style.fg.as_deref().unwrap_or(default_fg)
                }
            }
            _ => cell.style.fg.as_deref().unwrap_or(default_fg),
        };
        if let Some(c) = color_from_hex(fg_hex) {
            fmt = fmt.set_font_color(c);
        }

        let h_align = match &rendered {
            EvaluatedRenderCell::NoData => FormatAlign::Center,
            _ => match cell.style.align.unwrap_or(HAlign::Center) {
                HAlign::Left => FormatAlign::Left,
                HAlign::Center | HAlign::Stretch => FormatAlign::Center,
                HAlign::Right => FormatAlign::Right,
            },
        };
        let v_align = match cell.style.valign.unwrap_or(VAlign::Center) {
            VAlign::Top => FormatAlign::Top,
            VAlign::Center | VAlign::Stretch => FormatAlign::VerticalCenter,
            VAlign::Bottom => FormatAlign::Bottom,
        };
        fmt = fmt.set_align(h_align).set_align(v_align);

        if let (Some(bc), Some(sides)) = (&cell.style.border_color, &cell.style.border_sides) {
            fmt = apply_borders(fmt, bc, sides);
        }

        match rendered {
            EvaluatedRenderCell::Text(txt) => {
                if is_merged {
                    ws.merge_range(r0, c0, r1, c1, &txt, &fmt)?;
                } else {
                    ws.write_string_with_format(r0, c0, &txt, &fmt)?;
                }
            }
            EvaluatedRenderCell::NoData => {
                if is_merged {
                    ws.merge_range(r0, c0, r1, c1, "--", &fmt)?;
                } else {
                    ws.write_string_with_format(r0, c0, "--", &fmt)?;
                }
            }
            EvaluatedRenderCell::Number {
                value,
                metric,
                decimals,
                omit_unit,
                ..
            } => {
                let num_fmt = metric.excel_num_fmt(decimals, omit_unit);
                fmt = fmt.set_num_format(&num_fmt);
                if is_merged {
                    ws.merge_range(r0, c0, r1, c1, "", &fmt)?;
                }
                ws.write_number_with_format(r0, c0, value, &fmt)?;
            }
            EvaluatedRenderCell::Blank => {
                if is_merged {
                    ws.merge_range(r0, c0, r1, c1, "", &fmt)?;
                } else {
                    ws.write_blank(r0, c0, &fmt)?;
                }
            }
        }
    }

    Ok(())
}

// ============================================================================
// Research Matrix `.xlsx` Exporter (Mean / n / min..max / σ — ZERO Medians!)
// ============================================================================

/// Exports a research comparison matrix to an `.xlsx` file with honest `--` for `NO_DATA`,
/// `minSample` dimming, color ranges, and summary statistics (`Mean`, `n`, `Min`, `Max`, `σ` — never median).
pub fn export_research_matrix_xlsx(
    matrix: &ResearchMatrixExport,
    dest_path: impl AsRef<Path>,
) -> Result<(), ExportXlsxError> {
    let mut wb = build_research_matrix_workbook(matrix)?;
    wb.save(dest_path)?;
    Ok(())
}

/// Exports a research comparison matrix to raw `.xlsx` bytes.
pub fn export_research_matrix_xlsx_bytes(
    matrix: &ResearchMatrixExport,
) -> Result<Vec<u8>, ExportXlsxError> {
    let mut wb = build_research_matrix_workbook(matrix)?;
    Ok(wb.save_to_buffer()?)
}

fn build_research_matrix_workbook(
    matrix: &ResearchMatrixExport,
) -> Result<Workbook, ExportXlsxError> {
    let mut wb = Workbook::new();
    let mut used = HashSet::new();
    let ws = wb.add_worksheet();
    let sheet_name = sanitize_excel_sheet_name(&matrix.title, &mut used);
    ws.set_name(&sheet_name)?;
    ws.set_screen_gridlines(false);

    let summary_cols: u16 = if matrix.show_summary_columns { 5 } else { 0 };
    let total_cols = 1 + (matrix.subjects.len() as u16) + summary_cols;

    let title_fmt = Format::new()
        .set_font_name("Segoe UI")
        .set_font_size(14.0)
        .set_bold()
        .set_font_color(color_from_hex_or("#e8b873", 0xe8b873))
        .set_background_color(color_from_hex_or("#111315", 0x111315))
        .set_align(FormatAlign::Left)
        .set_align(FormatAlign::VerticalCenter);

    let sub_fmt = Format::new()
        .set_font_name("Segoe UI")
        .set_font_size(9.5)
        .set_font_color(color_from_hex_or("#aaa8a3", 0xaaa8a3))
        .set_background_color(color_from_hex_or("#1a1d20", 0x1a1d20))
        .set_align(FormatAlign::Left)
        .set_align(FormatAlign::VerticalCenter);

    let header_fmt = apply_borders(
        Format::new()
            .set_font_name("Segoe UI")
            .set_font_size(10.0)
            .set_bold()
            .set_font_color(color_from_hex_or(DEFAULT_HEADER_FG, 0xefebe4))
            .set_background_color(color_from_hex_or(DEFAULT_HEADER_BG, 0x202427))
            .set_align(FormatAlign::Center)
            .set_align(FormatAlign::VerticalCenter),
        DEFAULT_BORDER,
        "trbl",
    );

    if total_cols > 1 {
        ws.merge_range(0, 0, 0, total_cols - 1, &matrix.title, &title_fmt)?;
    } else {
        ws.write_string_with_format(0, 0, &matrix.title, &title_fmt)?;
    }
    ws.set_row_height(0, 26.0)?;

    let mut cur_row: u32 = 1;
    let subtitle = matrix.subtitle.clone().unwrap_or_else(|| {
        let db = matrix.database_tag.as_deref().unwrap_or("local .pddb");
        format!("PokerDesk · {db} · '--' = NO_DATA (never 0) · Mean / n / Min / Max / σ")
    });
    if total_cols > 1 {
        ws.merge_range(cur_row, 0, cur_row, total_cols - 1, &subtitle, &sub_fmt)?;
    } else {
        ws.write_string_with_format(cur_row, 0, &subtitle, &sub_fmt)?;
    }
    ws.set_row_height(cur_row, 18.0)?;
    cur_row += 1;

    // Header row
    ws.write_string_with_format(cur_row, 0, "Stat", &header_fmt)?;
    for (i, subj) in matrix.subjects.iter().enumerate() {
        ws.write_string_with_format(cur_row, (i + 1) as u16, &subj.label, &header_fmt)?;
    }
    if matrix.show_summary_columns {
        let base_c = (matrix.subjects.len() + 1) as u16;
        for (offset, label) in ["Mean", "n", "Min", "Max", "σ"].iter().enumerate() {
            ws.write_string_with_format(cur_row, base_c + offset as u16, *label, &header_fmt)?;
        }
    }
    ws.set_row_height(cur_row, 22.0)?;
    cur_row += 1;

    ws.set_column_width(0, 28.0)?;
    for c in 1..total_cols {
        ws.set_column_width(c, 14.0)?;
    }

    for (row_idx, row_def) in matrix.rows.iter().enumerate() {
        let row_bg = if row_def.is_total {
            DEFAULT_TOTAL_BG
        } else if row_idx % 2 == 1 {
            "#1e2226"
        } else {
            "#1a1d20"
        };
        let label_fg = if row_def.is_total {
            DEFAULT_TOTAL_FG
        } else {
            "#efebe4"
        };

        let mut lbl_fmt = apply_borders(
            Format::new()
                .set_font_name("Segoe UI")
                .set_font_size(10.0)
                .set_font_color(color_from_hex_or(label_fg, 0xefebe4))
                .set_background_color(color_from_hex_or(row_bg, 0x1a1d20))
                .set_align(FormatAlign::Left)
                .set_align(FormatAlign::VerticalCenter),
            DEFAULT_BORDER,
            "trbl",
        );
        if row_def.is_total {
            lbl_fmt = lbl_fmt.set_bold();
        }
        ws.write_string_with_format(cur_row, 0, &row_def.label, &lbl_fmt)?;

        let mut valid_vals: Vec<f64> = Vec::new();
        let mut sample_texts: Vec<String> = Vec::with_capacity(matrix.subjects.len());

        for (si, subj) in matrix.subjects.iter().enumerate() {
            let col = (si + 1) as u16;
            let eval_val = matrix
                .values
                .get(&subj.id)
                .and_then(|m| m.get(&row_def.stat_key));

            match eval_val {
                Some(ev) if !ev.is_no_data() => {
                    let v = ev.value.unwrap();
                    valid_vals.push(v);
                    sample_texts.push(ev.sample_label());
                    let sample = ev.sample_count();
                    let dimmed = row_def
                        .min_sample
                        .map(|ms| sample.map(|s| s < ms).unwrap_or(true))
                        .unwrap_or(false);
                    let fg = if dimmed {
                        DEFAULT_MUTED_FG
                    } else if let Some(rfg) = match_color_range(v, &row_def.color_ranges) {
                        rfg
                    } else if row_def.is_total {
                        DEFAULT_TOTAL_FG
                    } else {
                        "#efebe4"
                    };
                    let num_fmt = row_def.metric.excel_num_fmt(row_def.decimals, false);
                    let mut vfmt = apply_borders(
                        Format::new()
                            .set_font_name("Segoe UI")
                            .set_font_size(10.0)
                            .set_font_color(color_from_hex_or(fg, 0xefebe4))
                            .set_background_color(color_from_hex_or(row_bg, 0x1a1d20))
                            .set_align(FormatAlign::Right)
                            .set_align(FormatAlign::VerticalCenter)
                            .set_num_format(&num_fmt),
                        DEFAULT_BORDER,
                        "trbl",
                    );
                    if row_def.is_total {
                        vfmt = vfmt.set_bold();
                    }
                    ws.write_number_with_format(cur_row, col, v, &vfmt)?;
                }
                _ => {
                    sample_texts.push(String::new());
                    let no_data_fmt = apply_borders(
                        Format::new()
                            .set_font_name("Segoe UI")
                            .set_font_size(10.0)
                            .set_font_color(color_from_hex_or(DEFAULT_MUTED_FG, 0x8d8b86))
                            .set_background_color(color_from_hex_or(row_bg, 0x1a1d20))
                            .set_align(FormatAlign::Center)
                            .set_align(FormatAlign::VerticalCenter),
                        DEFAULT_BORDER,
                        "trbl",
                    );
                    ws.write_string_with_format(cur_row, col, "--", &no_data_fmt)?;
                }
            }
        }

        if matrix.show_summary_columns {
            let base_c = (matrix.subjects.len() + 1) as u16;
            let num_fmt = row_def.metric.excel_num_fmt(row_def.decimals, false);
            let sum_fmt = apply_borders(
                Format::new()
                    .set_font_name("Segoe UI")
                    .set_font_size(10.0)
                    .set_font_color(color_from_hex_or("#e8b873", 0xe8b873))
                    .set_background_color(color_from_hex_or(row_bg, 0x1a1d20))
                    .set_align(FormatAlign::Right)
                    .set_align(FormatAlign::VerticalCenter)
                    .set_num_format(&num_fmt),
                DEFAULT_BORDER,
                "trbl",
            );
            let n_fmt = apply_borders(
                Format::new()
                    .set_font_name("Segoe UI")
                    .set_font_size(10.0)
                    .set_font_color(color_from_hex_or("#aaa8a3", 0xaaa8a3))
                    .set_background_color(color_from_hex_or(row_bg, 0x1a1d20))
                    .set_align(FormatAlign::Right)
                    .set_align(FormatAlign::VerticalCenter)
                    .set_num_format("#,##0"),
                DEFAULT_BORDER,
                "trbl",
            );
            let absent_fmt = apply_borders(
                Format::new()
                    .set_font_name("Segoe UI")
                    .set_font_size(10.0)
                    .set_font_color(color_from_hex_or(DEFAULT_MUTED_FG, 0x8d8b86))
                    .set_background_color(color_from_hex_or(row_bg, 0x1a1d20))
                    .set_align(FormatAlign::Center)
                    .set_align(FormatAlign::VerticalCenter),
                DEFAULT_BORDER,
                "trbl",
            );

            let n = valid_vals.len();
            if n == 0 {
                for off in 0..5u16 {
                    ws.write_string_with_format(cur_row, base_c + off, "--", &absent_fmt)?;
                }
            } else {
                let mean = valid_vals.iter().sum::<f64>() / (n as f64);
                let min_v = valid_vals.iter().copied().fold(f64::INFINITY, f64::min);
                let max_v = valid_vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                let variance = valid_vals
                    .iter()
                    .map(|v| {
                        let d = v - mean;
                        d * d
                    })
                    .sum::<f64>()
                    / (n as f64);
                let sigma = variance.sqrt();
                ws.write_number_with_format(cur_row, base_c, mean, &sum_fmt)?;
                ws.write_number_with_format(cur_row, base_c + 1, n as f64, &n_fmt)?;
                ws.write_number_with_format(cur_row, base_c + 2, min_v, &sum_fmt)?;
                ws.write_number_with_format(cur_row, base_c + 3, max_v, &sum_fmt)?;
                ws.write_number_with_format(cur_row, base_c + 4, sigma, &sum_fmt)?;
            }
        }
        ws.set_row_height(cur_row, 20.0)?;
        cur_row += 1;

        if matrix.show_sample_rows {
            let sfmt = apply_borders(
                Format::new()
                    .set_font_name("Segoe UI")
                    .set_font_size(8.0)
                    .set_font_color(color_from_hex_or(DEFAULT_MUTED_FG, 0x8d8b86))
                    .set_background_color(color_from_hex_or(row_bg, 0x1a1d20))
                    .set_align(FormatAlign::Right)
                    .set_align(FormatAlign::Top),
                DEFAULT_BORDER,
                "lr",
            );
            ws.write_string_with_format(cur_row, 0, "", &sfmt)?;
            for (si, stxt) in sample_texts.iter().enumerate() {
                ws.write_string_with_format(cur_row, (si + 1) as u16, stxt, &sfmt)?;
            }
            if matrix.show_summary_columns {
                let base_c = (matrix.subjects.len() + 1) as u16;
                for off in 0..5u16 {
                    ws.write_string_with_format(cur_row, base_c + off, "", &sfmt)?;
                }
            }
            ws.set_row_height(cur_row, 13.0)?;
            cur_row += 1;
        }
    }

    Ok(wb)
}
