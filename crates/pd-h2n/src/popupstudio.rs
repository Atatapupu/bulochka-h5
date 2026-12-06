use crate::schema::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PopupStudioError {
    #[error("I/O error reading {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid PopupStudio project: {0}")]
    Validation(String),
}

// ============================================================================
// VisualTheme & VisualCellStyle (canonical PopupStudio `visual-theme.mjs`)
// ============================================================================

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisualTheme {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_size: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub axis_size: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_size: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_size: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub axis_bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub axis_fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell_bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell_fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt_bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder_fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canvas_bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panel_bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grid_lines: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_weight: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_align: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number_style: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColorBandRange {
    pub from: Option<f64>,
    pub to: Option<f64>,
    pub fg: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisualCellStyle {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_size: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub align: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border_color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border_sides: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ranges: Vec<ColorBandRange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decimals: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_sample: Option<u64>,
}

// ============================================================================
// Derived Cell Specs (`argmin` / `sum` / `score`, matching `derived-cell.cjs`)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScoreOp {
    #[serde(rename = ">=")]
    Gte,
    #[serde(rename = ">")]
    Gt,
    #[serde(rename = "<=")]
    Lte,
    #[serde(rename = "<")]
    Lt,
}

impl ScoreOp {
    pub fn meets(self, value: f64, target: f64) -> bool {
        match self {
            Self::Gte => value >= target,
            Self::Gt => value > target,
            Self::Lte => value <= target,
            Self::Lt => value < target,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScoreTerm {
    #[serde(alias = "statIds")]
    pub binds: Vec<String>,
    pub op: ScoreOp,
    pub target: f64,
    #[serde(default, alias = "presenceStatId", skip_serializing_if = "Option::is_none")]
    pub presence: Option<String>,
    pub on_empty_num: u8,
    pub on_empty_den: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum DerivedCellSpec {
    Argmin {
        #[serde(alias = "statIds")]
        binds: Vec<String>,
        #[serde(rename = "tieOrder")]
        tie_order: Vec<usize>,
    },
    Sum {
        #[serde(alias = "statIds")]
        binds: Vec<String>,
    },
    Score {
        scale: f64,
        terms: Vec<ScoreTerm>,
    },
}

/// Evaluates a `DerivedCellSpec` with strict `--` / `NO_DATA` honesty:
/// `lookup(bind_key)` returns `Some((Some(value), Some(opps)))` if computed, or `None` if not computed.
/// If any required component is missing, `NO_DATA`, or has `opps == 0`, returns `None` (`--`) — NEVER `0`!
pub fn evaluate_derived_cell<F>(spec: &DerivedCellSpec, lookup: F) -> Option<f64>
where
    F: Fn(&str) -> Option<(Option<f64>, Option<u64>)>,
{
    let component_value = |key: &str| -> Option<f64> {
        let (val_opt, opps_opt) = lookup(key)?;
        if let Some(0) = opps_opt {
            return None;
        }
        val_opt.filter(|v| v.is_finite())
    };

    match spec {
        DerivedCellSpec::Argmin { binds, tie_order } => {
            if binds.is_empty() || tie_order.len() != binds.len() {
                return None;
            }
            let mut vals = Vec::with_capacity(binds.len());
            for b in binds {
                vals.push(component_value(b)?);
            }
            let mut selected = *tie_order.first()?;
            if selected >= vals.len() {
                return None;
            }
            for &idx in &tie_order[1..] {
                let val_idx = *vals.get(idx)?;
                let val_sel = *vals.get(selected)?;
                if val_idx < val_sel {
                    selected = idx;
                }
            }
            Some(selected as f64)
        }
        DerivedCellSpec::Sum { binds } => {
            if binds.is_empty() {
                return None;
            }
            let mut total = 0.0;
            for b in binds {
                total += component_value(b)?;
            }
            Some(total)
        }
        DerivedCellSpec::Score { scale, terms } => {
            if !scale.is_finite() || *scale <= 0.0 || terms.is_empty() {
                return None;
            }
            let mut num = 0.0;
            let mut den = 0.0;
            for term in terms {
                let presence_key = term
                    .presence
                    .as_deref()
                    .or_else(|| term.binds.first().map(String::as_str))?;
                // Must be computed (lookup returns Some); if absent (val None or opps == 0), apply onEmptyNum/Den.
                let (p_val, p_opps) = lookup(presence_key)?;
                let presence_absent =
                    matches!(p_opps, Some(0)) || p_val.map(|v| !v.is_finite()).unwrap_or(true);
                if presence_absent {
                    num += term.on_empty_num as f64;
                    den += term.on_empty_den as f64;
                    continue;
                }
                let mut sum = 0.0;
                for b in &term.binds {
                    sum += component_value(b)?;
                }
                if term.op.meets(sum, term.target) {
                    num += 1.0;
                }
                den += 1.0;
            }
            if den <= 0.0 {
                return None;
            }
            Some((scale * num) / den)
        }
    }
}

// ============================================================================
// PopupStudio Project JSON Structures & Importer
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PopupStudioProvenance {
    #[serde(default)]
    pub evidence: Vec<String>,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PopupStudioStat {
    pub stable_name: String,
    pub mode: String,
    pub pokerlens_id: String,
    pub display_metric: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ev_street: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reread_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<PopupStudioProvenance>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PopupStudioGrid {
    pub rows: u32,
    pub cols: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PopupStudioLayout {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub col_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub col_widths: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_heights: Vec<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PopupStudioCell {
    pub row: u32,
    pub col: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_span: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub col_span: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_metric: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ev_street: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omit_unit: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derive: Option<DerivedCellSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<VisualCellStyle>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PopupStudioPage {
    pub page_id: String,
    pub title: String,
    pub grid: PopupStudioGrid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<VisualTheme>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<PopupStudioLayout>,
    #[serde(default)]
    pub cells: Vec<PopupStudioCell>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PopupStudioProject {
    pub schema_version: String,
    pub project_id: String,
    pub kind: String,
    pub title: String,
    pub created_by: String,
    pub created_at: String,
    pub request: String,
    #[serde(default)]
    pub stats: Vec<PopupStudioStat>,
    pub pages: Vec<PopupStudioPage>,
}

fn validate_hex_color(value: &str, label: &str) -> Result<String, PopupStudioError> {
    let bytes = value.as_bytes();
    let valid = (bytes.len() == 4 || bytes.len() == 7)
        && bytes[0] == b'#'
        && bytes[1..].iter().all(|b| b.is_ascii_hexdigit());
    if !valid {
        return Err(PopupStudioError::Validation(format!(
            "{label} must be #rgb or #rrggbb, got '{value}'"
        )));
    }
    // Expand #rgb to #rrggbb for uniform downstream CSS/Excel compatibility.
    if bytes.len() == 4 {
        let r = value.chars().nth(1).unwrap();
        let g = value.chars().nth(2).unwrap();
        let b = value.chars().nth(3).unwrap();
        return Ok(format!("#{r}{r}{g}{g}{b}{b}").to_ascii_lowercase());
    }
    Ok(value.to_ascii_lowercase())
}

/// Parses a PopupStudio `VisualTheme` JSON value (accepting both flat keys and nested `font`/`colors` objects).
pub fn parse_visual_theme_value(v: &Value, label: &str) -> Result<VisualTheme, PopupStudioError> {
    let obj = v.as_object().ok_or_else(|| {
        PopupStudioError::Validation(format!("{label} must be a JSON object"))
    })?;
    let mut theme = VisualTheme::default();

    let read_size = |val: &Value, field: &str, min: u32, max: u32| -> Result<u32, PopupStudioError> {
        let n = val.as_u64().ok_or_else(|| {
            PopupStudioError::Validation(format!("{label}.{field} must be an integer"))
        })? as u32;
        if n < min || n > max {
            return Err(PopupStudioError::Validation(format!(
                "{label}.{field} must be {min}-{max}, got {n}"
            )));
        }
        Ok(n)
    };

    if let Some(font_v) = obj.get("font") {
        if let Some(s) = font_v.as_str() {
            if s.trim().is_empty() || s.len() > 80 {
                return Err(PopupStudioError::Validation(format!(
                    "{label}.font must be 1..80 chars"
                )));
            }
            theme.font = Some(s.trim().to_string());
        } else if let Some(fo) = font_v.as_object() {
            if let Some(fam) = fo.get("family").and_then(Value::as_str) {
                theme.font = Some(fam.trim().to_string());
            }
            if let Some(x) = fo.get("title") {
                theme.title_size = Some(read_size(x, "font.title", 10, 22)?);
            }
            if let Some(x) = fo.get("axis") {
                theme.axis_size = Some(read_size(x, "font.axis", 9, 18)?);
            }
            if let Some(x) = fo.get("value") {
                theme.value_size = Some(read_size(x, "font.value", 10, 22)?);
            }
            if let Some(x) = fo.get("sample") {
                theme.sample_size = Some(read_size(x, "font.sample", 7, 14)?);
            }
        }
    }

    if let Some(colors) = obj.get("colors").and_then(Value::as_object) {
        let set_c = |k: &str, dst: &mut Option<String>| -> Result<(), PopupStudioError> {
            if let Some(s) = colors.get(k).and_then(Value::as_str) {
                *dst = Some(validate_hex_color(s, &format!("{label}.colors.{k}"))?);
            }
            Ok(())
        };
        set_c("panel", &mut theme.panel_bg)?;
        set_c("title", &mut theme.title_bg)?;
        set_c("axis", &mut theme.axis_bg)?;
        set_c("label", &mut theme.label_bg)?;
        set_c("total", &mut theme.total_bg)?;
        set_c("cell", &mut theme.cell_bg)?;
        set_c("alt", &mut theme.alt_bg)?;
        set_c("accent", &mut theme.accent)?;
        set_c("border", &mut theme.border)?;
        set_c("placeholder", &mut theme.placeholder_fg)?;
        set_c("canvas", &mut theme.canvas_bg)?;
        set_c("titleFg", &mut theme.title_fg)?;
        set_c("axisFg", &mut theme.axis_fg)?;
        set_c("labelFg", &mut theme.label_fg)?;
        set_c("cellFg", &mut theme.cell_fg)?;
        set_c("totalFg", &mut theme.total_fg)?;
        if let Some(txt) = colors.get("text").and_then(Value::as_str) {
            let hex = validate_hex_color(txt, &format!("{label}.colors.text"))?;
            theme.cell_fg.get_or_insert_with(|| hex.clone());
            theme.title_fg.get_or_insert_with(|| hex.clone());
            theme.axis_fg.get_or_insert_with(|| hex.clone());
            theme.label_fg.get_or_insert(hex);
        }
    }

    // Flat keys override nested `font` / `colors` just like `visual-theme.mjs`.
    if let Some(x) = obj.get("titleSize") {
        theme.title_size = Some(read_size(x, "titleSize", 10, 22)?);
    }
    if let Some(x) = obj.get("axisSize") {
        theme.axis_size = Some(read_size(x, "axisSize", 9, 18)?);
    }
    if let Some(x) = obj.get("valueSize") {
        theme.value_size = Some(read_size(x, "valueSize", 10, 22)?);
    }
    if let Some(x) = obj.get("sampleSize") {
        theme.sample_size = Some(read_size(x, "sampleSize", 7, 14)?);
    }

    let set_flat = |k: &str, dst: &mut Option<String>| -> Result<(), PopupStudioError> {
        if let Some(s) = obj.get(k).and_then(Value::as_str) {
            *dst = Some(validate_hex_color(s, &format!("{label}.{k}"))?);
        }
        Ok(())
    };
    set_flat("titleBg", &mut theme.title_bg)?;
    set_flat("titleFg", &mut theme.title_fg)?;
    set_flat("axisBg", &mut theme.axis_bg)?;
    set_flat("axisFg", &mut theme.axis_fg)?;
    set_flat("labelBg", &mut theme.label_bg)?;
    set_flat("labelFg", &mut theme.label_fg)?;
    set_flat("cellBg", &mut theme.cell_bg)?;
    set_flat("cellFg", &mut theme.cell_fg)?;
    set_flat("totalBg", &mut theme.total_bg)?;
    set_flat("totalFg", &mut theme.total_fg)?;
    set_flat("altBg", &mut theme.alt_bg)?;
    set_flat("accent", &mut theme.accent)?;
    set_flat("border", &mut theme.border)?;
    set_flat("placeholderFg", &mut theme.placeholder_fg)?;
    set_flat("canvasBg", &mut theme.canvas_bg)?;
    set_flat("panelBg", &mut theme.panel_bg)?;

    if let Some(gl) = obj.get("gridLines") {
        theme.grid_lines = Some(gl.as_bool().ok_or_else(|| {
            PopupStudioError::Validation(format!("{label}.gridLines must be boolean"))
        })?);
    }
    if let Some(fw) = obj.get("fontWeight").and_then(Value::as_str) {
        if fw != "normal" && fw != "bold" {
            return Err(PopupStudioError::Validation(format!(
                "{label}.fontWeight must be normal or bold"
            )));
        }
        theme.font_weight = Some(fw.to_string());
    }
    if let Some(va) = obj.get("valueAlign").and_then(Value::as_str) {
        if !matches!(va, "left" | "center" | "right") {
            return Err(PopupStudioError::Validation(format!(
                "{label}.valueAlign must be left, center, or right"
            )));
        }
        theme.value_align = Some(va.to_string());
    }
    if let Some(ns) = obj.get("numberStyle").and_then(Value::as_str) {
        theme.number_style = Some(ns.to_string());
    }

    Ok(theme)
}

fn validate_cell_style(style: &mut VisualCellStyle, label: &str) -> Result<(), PopupStudioError> {
    if let Some(bg) = &style.bg {
        style.bg = Some(validate_hex_color(bg, &format!("{label}.bg"))?);
    }
    if let Some(fg) = &style.fg {
        style.fg = Some(validate_hex_color(fg, &format!("{label}.fg"))?);
    }
    if let Some(sz) = style.font_size {
        if !(7..=28).contains(&sz) {
            return Err(PopupStudioError::Validation(format!(
                "{label}.fontSize must be 7-28, got {sz}"
            )));
        }
    }
    if let Some(al) = &style.align {
        if !matches!(al.as_str(), "left" | "center" | "right") {
            return Err(PopupStudioError::Validation(format!(
                "{label}.align must be left, center, or right"
            )));
        }
    }
    if style.border_color.is_some() != style.border_sides.is_some() {
        return Err(PopupStudioError::Validation(format!(
            "{label}.borderColor and borderSides must appear together"
        )));
    }
    if let Some(bc) = &style.border_color {
        style.border_color = Some(validate_hex_color(bc, &format!("{label}.borderColor"))?);
    }
    if let Some(sides) = &style.border_sides {
        let mut seen = HashSet::new();
        if sides.is_empty()
            || sides.len() > 4
            || !sides
                .chars()
                .all(|c| matches!(c, 't' | 'r' | 'b' | 'l') && seen.insert(c))
        {
            return Err(PopupStudioError::Validation(format!(
                "{label}.borderSides must be distinct letters of 'trbl', got '{sides}'"
            )));
        }
    }
    if style.ranges.len() > 12 {
        return Err(PopupStudioError::Validation(format!(
            "{label}.ranges may have at most 12 entries"
        )));
    }
    for (idx, band) in style.ranges.iter_mut().enumerate() {
        band.fg = validate_hex_color(&band.fg, &format!("{label}.ranges[{idx}].fg"))?;
    }
    if let Some(dec) = style.decimals {
        if dec > 3 {
            return Err(PopupStudioError::Validation(format!(
                "{label}.decimals must be 0-3, got {dec}"
            )));
        }
    }
    if let Some(ms) = style.min_sample {
        if !(1..=1_000_000).contains(&ms) {
            return Err(PopupStudioError::Validation(format!(
                "{label}.minSample must be 1-1000000, got {ms}"
            )));
        }
    }
    Ok(())
}

/// Parses and validates a PopupStudio `project.json` string (supporting both flat and nested `theme.font`/`theme.colors`).
pub fn parse_popupstudio_project(json_str: &str) -> Result<PopupStudioProject, PopupStudioError> {
    let mut raw_val: Value = serde_json::from_str(json_str)?;

    // Pre-normalize page themes so nested `font: { family, ... }` and `colors: { ... }` deserialize cleanly.
    if let Some(pages) = raw_val.get_mut("pages").and_then(Value::as_array_mut) {
        for (pi, p) in pages.iter_mut().enumerate() {
            if let Some(theme_v) = p.get("theme") {
                if !theme_v.is_null() {
                    let parsed_theme = parse_visual_theme_value(theme_v, &format!("pages[{pi}].theme"))?;
                    p["theme"] = serde_json::to_value(parsed_theme)?;
                }
            }
        }
    }

    let mut project: PopupStudioProject = serde_json::from_value(raw_val)?;
    validate_popupstudio_project(&mut project)?;
    Ok(project)
}

/// Loads and validates a PopupStudio `project.json` file from disk.
pub fn load_popupstudio_project(path: impl AsRef<Path>) -> Result<PopupStudioProject, PopupStudioError> {
    let p = path.as_ref();
    let text = std::fs::read_to_string(p).map_err(|source| PopupStudioError::Io {
        path: p.display().to_string(),
        source,
    })?;
    parse_popupstudio_project(&text)
}

pub const MAX_POPUPSTUDIO_GRID_DIM: u32 = 200;

pub fn validate_popupstudio_project(project: &mut PopupStudioProject) -> Result<(), PopupStudioError> {
    if project.schema_version != "1.0" {
        return Err(PopupStudioError::Validation(format!(
            "unsupported schemaVersion '{}'",
            project.schema_version
        )));
    }
    if project.pages.is_empty() {
        return Err(PopupStudioError::Validation(
            "pages must be non-empty".to_string(),
        ));
    }

    let mut page_ids = HashSet::new();
    for (pi, page) in project.pages.iter_mut().enumerate() {
        if !page_ids.insert(page.page_id.clone()) {
            return Err(PopupStudioError::Validation(format!(
                "duplicate pageId '{}'",
                page.page_id
            )));
        }
        if page.grid.rows == 0
            || page.grid.cols == 0
            || page.grid.rows > MAX_POPUPSTUDIO_GRID_DIM
            || page.grid.cols > MAX_POPUPSTUDIO_GRID_DIM
        {
            return Err(PopupStudioError::Validation(format!(
                "pages[{pi}].grid must be 1..={MAX_POPUPSTUDIO_GRID_DIM} x 1..={MAX_POPUPSTUDIO_GRID_DIM}, got {}x{}",
                page.grid.rows, page.grid.cols
            )));
        }

        let mut occupied: HashSet<(u32, u32)> = HashSet::new();
        for (ci, cell) in page.cells.iter_mut().enumerate() {
            let label = format!("pages[{pi}].cells[{ci}]");
            let r_span = cell.row_span.unwrap_or(1);
            let c_span = cell.col_span.unwrap_or(1);
            if r_span == 0
                || c_span == 0
                || r_span > MAX_POPUPSTUDIO_GRID_DIM
                || c_span > MAX_POPUPSTUDIO_GRID_DIM
            {
                return Err(PopupStudioError::Validation(format!(
                    "{label} span must be within 1..={MAX_POPUPSTUDIO_GRID_DIM}, got {r_span}x{c_span}"
                )));
            }
            let Some(row_end) = cell.row.checked_add(r_span) else {
                return Err(PopupStudioError::Validation(format!(
                    "{label} row + rowSpan overflows u32"
                )));
            };
            let Some(col_end) = cell.col.checked_add(c_span) else {
                return Err(PopupStudioError::Validation(format!(
                    "{label} col + colSpan overflows u32"
                )));
            };
            if row_end > page.grid.rows || col_end > page.grid.cols {
                return Err(PopupStudioError::Validation(format!(
                    "{label} ({}:{} span {}x{}) exceeds grid {}x{}",
                    cell.row, cell.col, r_span, c_span, page.grid.rows, page.grid.cols
                )));
            }
            for r in cell.row..row_end {
                for c in cell.col..col_end {
                    if !occupied.insert((r, c)) {
                        return Err(PopupStudioError::Validation(format!(
                            "{label} overlaps cell at {r}:{c}"
                        )));
                    }
                }
            }
            if cell.bind.is_some() && cell.derive.is_some() {
                return Err(PopupStudioError::Validation(format!(
                    "{label} cannot have both bind and derive"
                )));
            }
            if let Some(DerivedCellSpec::Argmin { binds, tie_order }) = &cell.derive {
                if binds.is_empty() {
                    return Err(PopupStudioError::Validation(format!(
                        "{label}.derive.binds must be non-empty"
                    )));
                }
                if tie_order.len() != binds.len() {
                    return Err(PopupStudioError::Validation(format!(
                        "{label}.derive.tieOrder length ({}) must equal binds length ({})",
                        tie_order.len(),
                        binds.len()
                    )));
                }
                let mut seen_tie = HashSet::with_capacity(tie_order.len());
                for &idx in tie_order {
                    if idx >= binds.len() || !seen_tie.insert(idx) {
                        return Err(PopupStudioError::Validation(format!(
                            "{label}.derive.tieOrder index {idx} is out of range or duplicated (binds len {})",
                            binds.len()
                        )));
                    }
                }
            }
            if let Some(style) = &mut cell.style {
                validate_cell_style(style, &format!("{label}.style"))?;
            }
        }
    }

    Ok(())
}

/// Converts a validated `PopupStudioProject` into the unified PokerDesk `ImportedPopup` model
/// ready for `pd-storage`, UI rendering, and `.xlsx` export.
pub fn import_popupstudio_project(project: &PopupStudioProject) -> ImportedPopup {
    let mut stat_metric_by_name: BTreeMap<String, &str> = BTreeMap::new();
    for s in &project.stats {
        stat_metric_by_name.insert(s.stable_name.clone(), s.display_metric.as_str());
    }

    let pages = project
        .pages
        .iter()
        .enumerate()
        .map(|(pi, page)| {
            let theme_bg = page
                .theme
                .as_ref()
                .and_then(|t| t.canvas_bg.clone().or_else(|| t.panel_bg.clone()));
            let layout = page.layout.as_ref().map(|l| ImportedPageLayout {
                col_width: l.col_width,
                row_height: l.row_height,
                col_widths: l.col_widths.clone(),
                row_heights: l.row_heights.clone(),
            });

            let cells = page
                .cells
                .iter()
                .map(|c| {
                    let mut style = ResolvedCellStyle::default();
                    if let Some(st) = &c.style {
                        style.bg = st.bg.clone();
                        style.fg = st.fg.clone();
                        style.font_family = st.font.clone();
                        style.font_size = st.font_size.map(f64::from);
                        style.align = st.align.as_deref().map(|a| match a {
                            "center" => HAlign::Center,
                            "right" => HAlign::Right,
                            _ => HAlign::Left,
                        });
                        style.border_color = st.border_color.clone();
                        style.border_sides = st.border_sides.clone();
                        style.color_ranges = st
                            .ranges
                            .iter()
                            .map(|r| ResolvedColorBand {
                                from: r.from,
                                to: r.to,
                                fg: r.fg.clone(),
                            })
                            .collect();
                        style.decimals = st.decimals;
                        style.min_sample = st.min_sample;
                    }
                    if let Some(theme) = &page.theme {
                        if theme.font_weight.as_deref() == Some("bold") {
                            style.bold = true;
                        }
                        if style.align.is_none() && (c.bind.is_some() || c.derive.is_some()) {
                            style.align = theme.value_align.as_deref().map(|a| match a {
                                "center" => HAlign::Center,
                                "right" => HAlign::Right,
                                _ => HAlign::Left,
                            });
                        }
                    }

                    let content = if let Some(derive_spec) = &c.derive {
                        ImportedCellKind::Derived {
                            spec: derive_spec.clone(),
                        }
                    } else if let Some(bind) = &c.bind {
                        let clean_key = bind.strip_prefix("snapshot:").unwrap_or(bind).to_string();
                        let display_metric = c.display_metric.clone().or_else(|| {
                            stat_metric_by_name
                                .get(&clean_key)
                                .map(|&m| m.to_string())
                        });
                        ImportedCellKind::BoundStat {
                            stat_key: clean_key,
                            display: c.display.clone(),
                            display_metric,
                            ev_street: c.ev_street.clone(),
                            omit_unit: c.omit_unit.unwrap_or(false),
                        }
                    } else if let Some(lbl) = &c.label {
                        ImportedCellKind::Text {
                            text: lbl.clone(),
                            text_kind: TextCellKind::Plain,
                        }
                    } else {
                        ImportedCellKind::Empty
                    };

                    ImportedCell {
                        panel_idx: 0,
                        row: c.row,
                        col: c.col,
                        row_span: c.row_span.unwrap_or(1).max(1),
                        col_span: c.col_span.unwrap_or(1).max(1),
                        label: c.label.clone(),
                        content,
                        style,
                        color_ranges_dependency_id: None,
                        assigned_popup_id: None,
                        display_options: None,
                    }
                })
                .collect();

            ImportedPage {
                id: page.page_id.clone(),
                title: page.title.clone(),
                path: page.title.clone(),
                tab_id: pi as i32,
                rows: page.grid.rows,
                cols: page.grid.cols,
                background: theme_bg,
                theme: page.theme.clone(),
                layout,
                panels: Vec::new(),
                cells,
            }
        })
        .collect();

    ImportedPopup {
        source_format: "popupstudio".to_string(),
        id: format!("popupstudio:{}", project.project_id),
        source_id: None,
        name: project.title.clone(),
        description: Some(project.request.clone()),
        is_hud: false,
        was_encrypted: false,
        layout_version: CURRENT_POPUP_LAYOUT_VERSION,
        tabs_placement: PopupTabsPlacement::TopLeft,
        group_tabs_placement: BTreeMap::new(),
        tab_dividers_before: Vec::new(),
        pages,
        filters: BTreeMap::new(),
        expressions: BTreeMap::new(),
        sub_popups: BTreeMap::new(),
        missing_filter_ids: Vec::new(),
        missing_expression_ids: Vec::new(),
        missing_template_ids: Vec::new(),
    }
}
