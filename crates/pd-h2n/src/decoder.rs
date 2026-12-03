use crate::crypto::{resolve_h2n_payload, CryptoError};
use crate::proto::{ProtoError, ProtoMessage};
use crate::schema::*;
use std::collections::BTreeMap;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("I/O error reading {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("crypto error: {0}")]
    Crypto(#[from] CryptoError),
    #[error("protobuf wire error: {0}")]
    Proto(#[from] ProtoError),
    #[error("missing expected H2N3 entity container f{0}")]
    MissingEntityContainer(u32),
}

// ============================================================================
// Color Normalization (WPF #AARRGGBB / #RRGGBB / Named Colors -> #rrggbb)
// ============================================================================

/// Normalizes an H2N3 WPF brush string (e.g. `#FF00FF06`, `#F7402E`, `#00FFFFFF`, `White`, `Transparent`)
/// into CSS/Excel `#rrggbb` + alpha. Returns `None` for transparent (`alpha == 0`) or empty strings.
pub fn normalize_h2n_color(raw: &str) -> Option<NormalizedColor> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex_part) = trimmed.strip_prefix('#') {
        if !hex_part.is_ascii() {
            return None;
        }
        let bytes: Vec<u8> = match hex_part.len() {
            3 => {
                let mut out = Vec::with_capacity(4);
                out.push(0xFF);
                for ch in hex_part.chars() {
                    let v = ch.to_digit(16)? as u8;
                    out.push((v << 4) | v);
                }
                out
            }
            6 => {
                let r = u8::from_str_radix(&hex_part[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex_part[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex_part[4..6], 16).ok()?;
                vec![0xFF, r, g, b]
            }
            8 => {
                let a = u8::from_str_radix(&hex_part[0..2], 16).ok()?;
                let r = u8::from_str_radix(&hex_part[2..4], 16).ok()?;
                let g = u8::from_str_radix(&hex_part[4..6], 16).ok()?;
                let b = u8::from_str_radix(&hex_part[6..8], 16).ok()?;
                vec![a, r, g, b]
            }
            _ => return None,
        };
        let (a, r, g, b) = (bytes[0], bytes[1], bytes[2], bytes[3]);
        if a == 0 {
            return None;
        }
        return Some(NormalizedColor {
            raw: trimmed.to_string(),
            hex: format!("#{:02x}{:02x}{:02x}", r, g, b),
            alpha: a,
        });
    }

    let named = match trimmed.to_ascii_lowercase().as_str() {
        "transparent" => return None,
        "black" => "#000000",
        "white" => "#ffffff",
        "red" => "#ff0000",
        "green" => "#008000",
        "lime" => "#00ff00",
        "blue" => "#0000ff",
        "yellow" => "#ffff00",
        "cyan" | "aqua" => "#00ffff",
        "magenta" | "fuchsia" => "#ff00ff",
        "gray" | "grey" => "#808080",
        "darkgray" | "darkgrey" => "#a9a9a9",
        "lightgray" | "lightgrey" => "#d3d3d3",
        "dimgray" | "dimgrey" => "#696969",
        "silver" => "#c0c0c0",
        "orange" => "#ffa500",
        "gold" => "#ffd700",
        "purple" => "#800080",
        "navy" => "#000080",
        "teal" => "#008080",
        "maroon" => "#800000",
        "olive" => "#808000",
        "brown" => "#a52a2a",
        "pink" => "#ffc0cb",
        _ => return None,
    };
    Some(NormalizedColor {
        raw: trimmed.to_string(),
        hex: named.to_string(),
        alpha: 255,
    })
}

/// Extracts trailing `[id]` integer from an H2N3 config filename, e.g. `foo[-1788528492].profile` -> `-1788528492`.
pub fn parse_id_from_filename(path: &Path) -> Option<i32> {
    let stem = path.file_stem()?.to_str()?;
    let open = stem.rfind('[')?;
    let close = stem[open + 1..].find(']')?;
    stem[open + 1..open + 1 + close].parse::<i32>().ok()
}

/// Extracts display name prefix from an H2N3 filename (before the trailing `[id]`).
pub fn parse_name_from_filename(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if let Some(open) = stem.rfind('[') {
        if stem[open..].ends_with(']') {
            return stem[..open].to_string();
        }
    }
    stem.to_string()
}

// ============================================================================
// Common Helper Decoders
// ============================================================================

fn unwrap_multi_entity<'a>(root: &'a ProtoMessage<'a>) -> Result<ProtoMessage<'a>, DecodeError> {
    if let Some(sub) = root.submessage(107)? {
        Ok(sub)
    } else {
        Ok(root.clone())
    }
}

pub fn decode_multi_entity_header(msg: &ProtoMessage<'_>) -> MultiEntityHeader {
    MultiEntityHeader {
        id: msg.i32_or_zero(1),
        name: msg.string_opt(2).unwrap_or_default(),
        is_base: msg.bool_or_false(3),
        description: msg.string_opt(4),
        pack_id: msg.string_opt(5),
        pack_name: msg.string_opt(6),
        is_hidden_in_editor: msg.bool_or_false(7),
        should_be_removed_if_not_purchased: msg.bool_or_false(8),
    }
}

fn decode_range(msg: &ProtoMessage<'_>) -> RangeF64 {
    RangeF64::from_raw(msg.f64_opt(1), msg.f64_opt(2))
}

fn decode_range_field(parent: &ProtoMessage<'_>, field: u32) -> Result<Option<RangeF64>, ProtoError> {
    Ok(parent.submessage(field)?.map(|m| decode_range(&m)))
}

#[inline]
fn finite_f64_or_zero(msg: &ProtoMessage<'_>, field: u32) -> f64 {
    msg.f64_opt(field)
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

fn decode_thickness(msg: &ProtoMessage<'_>) -> Thickness {
    Thickness {
        left: finite_f64_or_zero(msg, 1),
        top: finite_f64_or_zero(msg, 2),
        right: finite_f64_or_zero(msg, 3),
        bottom: finite_f64_or_zero(msg, 4),
    }
}

fn decode_font_options(msg: &ProtoMessage<'_>) -> FontOptions {
    FontOptions {
        font_size: msg.f64_opt(1).filter(|v| v.is_finite()),
        foreground: msg.string_opt(2),
        is_bold: msg.bool_or_false(3),
        is_underlined: msg.bool_or_false(4),
        underline_offset: msg.f64_opt(5).filter(|v| v.is_finite()),
        underline_opacity: msg.f64_opt(6).filter(|v| v.is_finite()),
    }
}

fn decode_border_options(msg: &ProtoMessage<'_>) -> BorderOptions {
    BorderOptions {
        edge_value: finite_f64_or_zero(msg, 1),
        brush: msg.string_opt(2),
        border_type: BorderType::from_i32(msg.i32_or_zero(3)),
    }
}

fn decode_templatable_font(msg: &ProtoMessage<'_>) -> Result<Templatable<FontOptions>, ProtoError> {
    let custom_value = msg.submessage(1)?.map(|m| decode_font_options(&m));
    let template_id = msg.i32_opt(2);
    Ok(Templatable {
        custom_value,
        template_id,
    })
}

fn decode_templatable_background(msg: &ProtoMessage<'_>) -> Result<Templatable<String>, ProtoError> {
    let custom_value = match msg.submessage(1)? {
        Some(bg_msg) => bg_msg.string_opt(1),
        None => None,
    };
    let template_id = msg.i32_opt(2);
    Ok(Templatable {
        custom_value,
        template_id,
    })
}

fn decode_templatable_border(
    msg: &ProtoMessage<'_>,
) -> Result<Templatable<BorderOptions>, ProtoError> {
    let custom_value = msg.submessage(1)?.map(|m| decode_border_options(&m));
    let template_id = msg.i32_opt(2);
    Ok(Templatable {
        custom_value,
        template_id,
    })
}

fn decode_color_ranges(parent: &ProtoMessage<'_>, field: u32) -> Result<Vec<ColorRange>, ProtoError> {
    let mut out = Vec::new();
    for f in parent.all(field) {
        let m = f.as_message()?;
        let range = m
            .submessage(1)?
            .map(|rm| decode_range(&rm))
            .unwrap_or_default();
        let color = m.string_opt(2).unwrap_or_default();
        if !color.is_empty() {
            out.push(ColorRange { range, color });
        }
    }
    Ok(out)
}

fn decode_statistical_expression(msg: &ProtoMessage<'_>) -> StatisticalExpression {
    StatisticalExpression {
        formula: msg.string_opt(1).unwrap_or_default(),
        filter_ids: msg.repeated_i32(2),
    }
}

fn decode_display_options(msg: &ProtoMessage<'_>) -> Result<DisplayOptions, ProtoError> {
    let mut flags = BTreeMap::new();
    let flag_defs: &[(u32, &str)] = &[
        (23, "is_ip_to_hero_preflop"),
        (24, "is_oop_to_hero_preflop"),
        (27, "is_zoom"),
        (28, "is_pacific"),
        (33, "is_not_pacific"),
        (34, "hide_when_player_folded"),
        (38, "is_player_did_open_raise"),
        (39, "is_player_did_3bet"),
        (40, "is_player_did_call_3bet"),
        (41, "is_player_did_call_open_raise"),
        (42, "is_hu_on_flop"),
        (47, "is_eff_stack_on_first_action_in_bb"),
        (48, "is_eff_stack_on_first_action_among_vpiped_in_bb"),
        (54, "is_opportunity_filter_id_set_manually"),
        (57, "player_posted_straddle"),
        (58, "hero_posted_straddle"),
        (59, "hand_has_straddle"),
        (60, "player_not_posted_straddle"),
        (61, "hero_not_posted_straddle"),
        (62, "hand_has_not_straddle"),
        (65, "rollback_on_hotkey_released"),
        (66, "hide_on_hotkey_pressed"),
    ];
    for &(tag, name) in flag_defs {
        if let Some(true) = msg.bool_opt(tag) {
            flags.insert(name.to_string(), true);
        }
    }

    Ok(DisplayOptions {
        initial_players_range: decode_range_field(msg, 1)?,
        bb_range: decode_range_field(msg, 2)?,
        initial_stack_m_range: decode_range_field(msg, 3)?,
        eff_initial_stack_m_range: decode_range_field(msg, 4)?,
        initial_stack_bb_range: decode_range_field(msg, 5)?,
        eff_initial_stack_bb_range: decode_range_field(msg, 6)?,
        hands_range: decode_range_field(msg, 7)?,
        position_mask: msg.u64_opt(10).map(|v| v as u32),
        hero_position_mask: msg.u64_opt(11).map(|v| v as u32),
        is_ip_to_hero: msg.bool_or_false(12),
        is_oop_to_hero: msg.bool_or_false(13),
        is_reg: msg.bool_or_false(14),
        is_fish: msg.bool_or_false(15),
        filters_to_hit: msg.repeated_i32(16),
        show_on_preflop: msg.bool_opt(17),
        show_on_flop: msg.bool_opt(18),
        show_on_turn: msg.bool_opt(19),
        show_on_river: msg.bool_opt(20),
        excluding_filters: msg.repeated_i32(25),
        players_left_range: decode_range_field(msg, 26)?,
        is_including_filters_or: msg.bool_or_false(35),
        is_excluding_filters_or: msg.bool_or_false(36),
        is_ignored: msg.bool_or_false(43),
        opportunities_range: decode_range_field(msg, 49)?,
        opportunities_filter_id: msg.i32_opt(50),
        including_rooms: msg.repeated_i32(55),
        excluding_rooms: msg.repeated_i32(56),
        poker_game: msg.i32_opt(63),
        flags,
    })
}

// ============================================================================
// PopupProfile (.profile/.profilel) & HudProfile (.hprofile/.hprofilel)
// ============================================================================

fn decode_badge_entity_from_msg(msg: &ProtoMessage<'_>) -> Result<BadgeEntity, DecodeError> {
    let top = unwrap_multi_entity(msg)?;
    let header = decode_multi_entity_header(&top);
    let body = match top.submessage(23)? {
        Some(b) => b,
        None => top.clone(),
    };
    Ok(BadgeEntity {
        header,
        expression: body.submessage(1)?.map(|m| decode_statistical_expression(&m)),
        image_file_name: body.string_opt(2),
        is_text: body.bool_or_false(3),
        text: body.string_opt(4),
        border: body.submessage(5)?.map(|m| decode_border_options(&m)),
        background: body.string_opt(6),
        font: body.submessage(7)?.map(|m| decode_font_options(&m)),
    })
}

fn decode_cell_content(holder: &ProtoMessage<'_>) -> Result<CellContent, DecodeError> {
    if let Some(m) = holder.submessage(101)? {
        let (text_kind, max_length) = if let Some(nick) = m.submessage(100)? {
            (TextCellKind::Nickname, nick.i32_opt(1))
        } else if m.has(101) {
            (TextCellKind::CashWinRate, None)
        } else {
            (TextCellKind::Plain, None)
        };
        let font = match m.submessage(2)? {
            Some(fm) => Some(decode_templatable_font(&fm)?),
            None => None,
        };
        return Ok(CellContent::Text {
            text: m.string_opt(1).unwrap_or_default(),
            text_kind,
            max_length,
            font,
            color_ranges: decode_color_ranges(&m, 3)?,
            color_ranges_dependency_id: m.i32_opt(4),
            h_align: HAlign::from_i32(m.i32_or_zero(5)),
            v_align: VAlign::from_i32(m.i32_or_zero(6)),
            assigned_popup_id: m.i32_opt(7),
            is_popup_assigned: m.bool_or_false(8),
        });
    }

    if let Some(m) = holder.submessage(105)? {
        let entity_kind = if m.has(101) {
            StatEntityKind::Expression
        } else if m.has(100) {
            StatEntityKind::Filter
        } else {
            StatEntityKind::Unknown
        };
        let font = match m.submessage(6)? {
            Some(fm) => Some(decode_templatable_font(&fm)?),
            None => None,
        };
        return Ok(CellContent::Stat {
            entity_kind,
            entity_id: m.i32_or_zero(1),
            color_ranges: decode_color_ranges(&m, 2)?,
            color_ranges_dependency_id: m.i32_opt(3),
            do_not_show_vs_hero_in_scopes: m.bool_or_false(4),
            do_not_substitute_by_vs_hero: m.bool_or_false(5),
            font,
            h_align: HAlign::from_i32(m.i32_or_zero(7)),
            v_align: VAlign::from_i32(m.i32_or_zero(8)),
            assigned_popup_id: m.i32_opt(9),
            is_popup_assigned: m.bool_or_false(10),
        });
    }

    if let Some(m) = holder.submessage(111)? {
        return Ok(CellContent::PostflopDiagram {
            filter_id: m.i32_or_zero(1),
            is_vertical: m.bool_or_false(2),
            show_percents: m.bool_or_false(3),
            show_hands_count: m.bool_or_false(4),
            show_weak_hands_percent: m.bool_or_false(5),
            indicators_equal_sizes: m.bool_or_false(6),
            divide_values_by_wtsd: m.bool_or_false(7),
        });
    }

    if let Some(m) = holder.submessage(109)? {
        return Ok(CellContent::PreflopDiagram(PreflopDiagramOptions {
            size_id: m.i32_or_zero(1),
            filter_id: m.i32_or_zero(2),
        }));
    }

    if holder.has(115) {
        return Ok(CellContent::NotesIcon);
    }

    if let Some(m) = holder.submessage(116)? {
        let badge = match m.submessage(1)? {
            Some(bm) => Some(decode_badge_entity_from_msg(&bm)?),
            None => None,
        };
        return Ok(CellContent::Badge {
            badge,
            h_align: HAlign::from_i32(m.i32_or_zero(2)),
            v_align: VAlign::from_i32(m.i32_or_zero(3)),
            assigned_popup_id: m.i32_opt(4),
            is_popup_assigned: m.bool_or_false(5),
        });
    }

    if let Some(m) = holder.submessage(117)? {
        let font = match m.submessage(2)? {
            Some(fm) => Some(decode_templatable_font(&fm)?),
            None => None,
        };
        return Ok(CellContent::HandsCounter {
            filter_id: m.i32_or_zero(1),
            font,
            h_align: HAlign::from_i32(m.i32_or_zero(3)),
            v_align: VAlign::from_i32(m.i32_or_zero(4)),
        });
    }

    if let Some(m) = holder.submessage(118)? {
        let system_kind = if let Some(stack) = m.submessage(200)? {
            if stack.has(301) {
                SystemStatKind::EffStacksizeVsHero
            } else if stack.has(300) {
                SystemStatKind::EffStacksize
            } else {
                SystemStatKind::Stacksize
            }
        } else {
            SystemStatKind::Generic
        };
        let font = match m.submessage(3)? {
            Some(fm) => Some(decode_templatable_font(&fm)?),
            None => None,
        };
        return Ok(CellContent::SystemStat {
            system_kind,
            color_ranges: decode_color_ranges(&m, 1)?,
            color_ranges_dependency_id: m.i32_opt(2),
            font,
            h_align: HAlign::from_i32(m.i32_or_zero(4)),
            v_align: VAlign::from_i32(m.i32_or_zero(5)),
            assigned_popup_id: m.i32_opt(6),
            is_popup_assigned: m.bool_or_false(7),
        });
    }

    if let Some(first) = holder.fields.first() {
        return Ok(CellContent::Unknown {
            tag: first.field_number,
        });
    }

    Ok(CellContent::Empty)
}

fn decode_stats_table_cell(msg: &ProtoMessage<'_>) -> Result<StatsTableCell, DecodeError> {
    let row = msg.i32_or_zero(1).clamp(0, 1_048_575);
    let col = msg.i32_or_zero(2).clamp(0, 16_383);
    let row_span = msg.i32_opt(3).unwrap_or(1).clamp(1, 256);
    let col_span = msg.i32_opt(4).unwrap_or(1).clamp(1, 256);

    let background = match msg.submessage(5)? {
        Some(bm) => Some(decode_templatable_background(&bm)?),
        None => None,
    };
    let border_thickness = msg.submessage(6)?.map(|m| decode_thickness(&m));
    let content = match msg.submessage(8)? {
        Some(cm) => decode_cell_content(&cm)?,
        None => CellContent::Empty,
    };
    let border = match msg.submessage(11)? {
        Some(bm) => Some(decode_templatable_border(&bm)?),
        None => None,
    };
    let display_options = match msg.submessage(13)? {
        Some(dm) => Some(decode_display_options(&dm)?),
        None => None,
    };
    let padding = msg.submessage(14)?.map(|m| decode_thickness(&m));

    Ok(StatsTableCell {
        row,
        col,
        row_span,
        col_span,
        background,
        border_thickness,
        border,
        display_options,
        padding,
        h_align: HAlign::from_i32(msg.i32_or_zero(15)),
        v_align: VAlign::from_i32(msg.i32_or_zero(16)),
        is_display_options_hidden: msg.bool_or_false(17),
        show_only_on_hero: msg.bool_or_false(18),
        content,
    })
}

fn decode_stats_table(msg: &ProtoMessage<'_>) -> Result<StatsTable, DecodeError> {
    let mut cells = Vec::new();
    for cf in msg.all(3) {
        let cm = cf.as_message()?;
        cells.push(decode_stats_table_cell(&cm)?);
    }
    Ok(StatsTable {
        row_count: msg.i32_or_zero(1).clamp(0, 1_048_576),
        column_count: msg.i32_or_zero(2).clamp(0, 16_384),
        cells,
        display_as_table_in_hud: msg.bool_or_false(4),
        show_on_hero: msg.bool_or_false(5),
    })
}

fn decode_rect(msg: &ProtoMessage<'_>) -> RectF64 {
    RectF64 {
        x: finite_f64_or_zero(msg, 1),
        y: finite_f64_or_zero(msg, 2),
        width: finite_f64_or_zero(msg, 3),
        height: finite_f64_or_zero(msg, 4),
    }
}

fn decode_stat_page_item_depth(
    wrapper: &ProtoMessage<'_>,
    depth: usize,
) -> Result<StatPageItem, DecodeError> {
    if depth > crate::proto::MAX_NEST_DEPTH {
        return Err(DecodeError::Proto(ProtoError::MaxNestDepthExceeded(depth)));
    }
    let msg = match wrapper.submessage(103)? {
        Some(inner) => inner,
        None => wrapper.clone(),
    };
    let id_in_page = msg.guid_opt(1);
    let bounds = msg.submessage(2)?.map(|m| decode_rect(&m));
    let display_options = match msg.submessage(3)? {
        Some(dm) => Some(decode_display_options(&dm)?),
        None => None,
    };
    let content = match msg.submessage(4)? {
        Some(c) => {
            if let Some(table_msg) = c.submessage(102)? {
                StatPageItemContent::StatsTable(decode_stats_table(&table_msg)?)
            } else if let Some(popup_msg) = c.submessage(110)? {
                StatPageItemContent::NestedPopup(decode_popup_depth(&popup_msg, depth + 1)?)
            } else if let Some(pd) = c.submessage(109)? {
                StatPageItemContent::PreflopDiagram(PreflopDiagramOptions {
                    size_id: pd.i32_or_zero(1),
                    filter_id: pd.i32_or_zero(2),
                })
            } else if let Some(hc) = c.submessage(108)? {
                StatPageItemContent::HandsContainer {
                    filter_id: hc.i32_or_zero(1),
                }
            } else if let Some(nc) = c.submessage(106)? {
                StatPageItemContent::NotesContainer {
                    title: nc.string_opt(1),
                    id: nc.guid_opt(2),
                }
            } else if let Some(first) = c.fields.first() {
                StatPageItemContent::Unknown {
                    tag: first.field_number,
                }
            } else {
                StatPageItemContent::Empty
            }
        }
        None => StatPageItemContent::Empty,
    };
    let border = msg.submessage(5)?.map(|m| decode_border_options(&m));
    let is_display_options_hidden = msg.bool_or_false(6);

    Ok(StatPageItem {
        id_in_page,
        bounds,
        display_options,
        border,
        is_display_options_hidden,
        content,
    })
}

fn decode_stat_page_depth(wrapper: &ProtoMessage<'_>, depth: usize) -> Result<StatPage, DecodeError> {
    if depth > crate::proto::MAX_NEST_DEPTH {
        return Err(DecodeError::Proto(ProtoError::MaxNestDepthExceeded(depth)));
    }
    let top = unwrap_multi_entity(wrapper)?;
    let header = decode_multi_entity_header(&top);
    let body = match top.submessage(12)? {
        Some(b) => b,
        None => {
            return Ok(StatPage {
                title: header.name.clone(),
                header,
                items: Vec::new(),
            })
        }
    };
    let title = body
        .string_opt(1)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| header.name.clone());

    let mut items = Vec::new();
    for item_f in body.all(3) {
        let item_msg = item_f.as_message_with_depth(depth)?;
        items.push(decode_stat_page_item_depth(&item_msg, depth + 1)?);
    }

    Ok(StatPage {
        header,
        title,
        items,
    })
}

fn decode_popup(msg: &ProtoMessage<'_>) -> Result<Popup, DecodeError> {
    decode_popup_depth(msg, 0)
}

fn decode_popup_depth(msg: &ProtoMessage<'_>, depth: usize) -> Result<Popup, DecodeError> {
    if depth > crate::proto::MAX_NEST_DEPTH {
        return Err(DecodeError::Proto(ProtoError::MaxNestDepthExceeded(depth)));
    }
    let mut stat_pages = Vec::new();
    for page_f in msg.all(1) {
        let page_msg = page_f.as_message_with_depth(depth)?;
        stat_pages.push(decode_stat_page_depth(&page_msg, depth + 1)?);
    }
    Ok(Popup {
        id: msg.i32_or_zero(7),
        is_vertical: msg.bool_or_false(2),
        background: msg.string_opt(5),
        is_smaller_tabs_size: msg.bool_or_false(6),
        tabs_placement: PopupTabsPlacement::from_i32(msg.i32_or_zero(8)),
        stat_pages,
    })
}

/// Decodes a `.profile` or `.profilel` file into a `PopupProfile`.
pub fn decode_popup_profile(raw: &[u8], path: Option<&Path>) -> Result<PopupProfile, DecodeError> {
    let payload = resolve_h2n_payload(raw, path, true)?;
    let root = ProtoMessage::parse(&payload.bytes)?;
    let top = unwrap_multi_entity(&root)?;
    let header = decode_multi_entity_header(&top);
    let holder = top
        .submessage(14)?
        .ok_or(DecodeError::MissingEntityContainer(14))?;
    let popup = match holder.submessage(1)? {
        Some(p_wrap) => match p_wrap.submessage(110)? {
            Some(p_msg) => decode_popup(&p_msg)?,
            None => decode_popup(&p_wrap)?,
        },
        None => Popup::default(),
    };
    Ok(PopupProfile {
        header,
        popup,
        was_encrypted: payload.was_encrypted,
    })
}

/// Decodes a `.hprofile` or `.hprofilel` file into a `HudProfile`.
pub fn decode_hud_profile(raw: &[u8], path: Option<&Path>) -> Result<HudProfile, DecodeError> {
    let payload = resolve_h2n_payload(raw, path, true)?;
    let root = ProtoMessage::parse(&payload.bytes)?;
    let top = unwrap_multi_entity(&root)?;
    let header = decode_multi_entity_header(&top);
    let holder = top
        .submessage(13)?
        .ok_or(DecodeError::MissingEntityContainer(13))?;
    let popup = match holder.submessage(1)? {
        Some(p_wrap) => match p_wrap.submessage(110)? {
            Some(p_msg) => decode_popup(&p_msg)?,
            None => decode_popup(&p_wrap)?,
        },
        None => Popup::default(),
    };
    Ok(HudProfile {
        header,
        popup,
        was_encrypted: payload.was_encrypted,
    })
}

// ============================================================================
// Filter (.filter2 / .filter2l) & ExpressionStat (.exst / .exstl)
// ============================================================================

fn decode_board_tree_item(msg: &ProtoMessage<'_>) -> Result<Option<BoardTreeNode>, ProtoError> {
    decode_board_tree_item_depth(msg, 0)
}

fn decode_board_tree_item_depth(
    msg: &ProtoMessage<'_>,
    depth: usize,
) -> Result<Option<BoardTreeNode>, ProtoError> {
    if depth > crate::proto::MAX_NEST_DEPTH {
        return Err(ProtoError::MaxNestDepthExceeded(depth));
    }
    if let Some(group_msg) = msg.submessage(114)? {
        let mut items = Vec::new();
        for f in group_msg.all(1) {
            let sub = f.as_message_with_depth(depth)?;
            if let Some(node) = decode_board_tree_item_depth(&sub, depth + 1)? {
                items.push(node);
            }
        }
        if items.is_empty() {
            return Ok(None);
        }
        return Ok(Some(BoardTreeNode::Group { items }));
    }
    if let Some(pred_msg) = msg.submessage(112)? {
        let node = BoardTreeNode::Predicate {
            hand_flop: pred_msg.u64_opt(1),
            hand_turn: pred_msg.u64_opt(2),
            hand_river: pred_msg.u64_opt(3),
            board_flop: pred_msg.u64_opt(4),
            board_turn: pred_msg.u64_opt(5),
            board_river: pred_msg.u64_opt(6),
        };
        return Ok(Some(node));
    }
    if let Some(op_msg) = msg.submessage(113)? {
        let code = op_msg.i32_or_zero(1);
        return Ok(Some(BoardTreeNode::Operator {
            op: HandStrengthOperator::from_i32(code),
        }));
    }
    Ok(None)
}

fn decode_hand_strength(msg: &ProtoMessage<'_>) -> Result<HandStrengthFilter, ProtoError> {
    let preflop_range = msg.repeated_bool(1);
    let is_full_preflop_range = msg
        .bool_opt(2)
        .unwrap_or_else(|| !preflop_range.is_empty() && preflop_range.iter().all(|&b| b));
    let board_tree = match msg.submessage(3)? {
        Some(card_msg) => decode_board_tree_item(&card_msg)?,
        None => None,
    };
    Ok(HandStrengthFilter {
        preflop_range,
        is_full_preflop_range,
        board_tree,
    })
}

fn decode_action_in_filter(
    msg: &ProtoMessage<'_>,
    decode_warnings: &mut Vec<String>,
) -> Result<ActionInFilter, ProtoError> {
    let action_type = H2nActionType::from_i32(msg.i32_or_zero(1));
    let mut params = Vec::new();
    for pf in msg.all(2) {
        let pm = pf.as_message()?;
        let id = pm.i32_or_zero(1);
        let name = action_param_name(id).map(str::to_string);
        let value = match pm.f64_opt(2) {
            Some(raw) if !raw.is_finite() => {
                let w = format!(
                    "non_finite:action_param:p{}({})",
                    id,
                    name.as_deref().unwrap_or("param")
                );
                if !decode_warnings.contains(&w) {
                    decode_warnings.push(w);
                }
                continue;
            }
            Some(raw) => raw,
            None => 0.0,
        };
        params.push(ActionParam { id, name, value });
    }
    let is_players_action = msg.bool_or_false(3);
    let mut stat_ranges = Vec::new();
    for sf in msg.all(5) {
        let sm = sf.as_message()?;
        stat_ranges.push(FilterStatRange {
            filter_id: sm.i32_or_zero(1),
            range: decode_range_field(&sm, 2)?.unwrap_or_default(),
            min_opportunities: sm.i32_or_zero(3),
        });
    }
    let is_stat_ranges_applied_to_left_villains = msg.bool_or_false(6);
    let player_id = msg.i32_opt(7);
    let positions_mask = msg
        .u64_opt(8)
        .or_else(|| msg.u64_opt(4).filter(|&v| v != 0))
        .map(|v| v as u32);
    let positions = positions_mask.map(decode_position_mask).unwrap_or_default();

    Ok(ActionInFilter {
        action_type,
        is_players_action,
        player_id,
        positions_mask,
        positions,
        params,
        stat_ranges,
        is_stat_ranges_applied_to_left_villains,
    })
}

fn decode_bet_sizing_option(msg: &ProtoMessage<'_>) -> Result<BetSizingOption, ProtoError> {
    Ok(BetSizingOption {
        id_short: msg.i32_or_zero(1),
        description: msg.string_opt(2).unwrap_or_default(),
        action_type: H2nActionType::from_i32(msg.i32_or_zero(3)),
        hand_stage: HandStage::from_i32(msg.i32_or_zero(5)),
        amount_range: decode_range_field(msg, 6)?.unwrap_or_default(),
        to_pot: msg.bool_or_false(7),
        in_bb: msg.bool_or_false(8),
        to_prev_action: msg.bool_or_false(9),
        stacksize_to_x_range: decode_range_field(msg, 10)?,
        is_allin: msg.bool_or_false(11),
        not_allin: msg.bool_or_false(12),
        in_m: msg.bool_or_false(13),
    })
}

fn decode_bet_sizing_msg(msg: &ProtoMessage<'_>) -> Result<BetSizingConfig, ProtoError> {
    let mut options = Vec::new();
    for f in msg.all(1) {
        let om = f.as_message()?;
        options.push(decode_bet_sizing_option(&om)?);
    }
    Ok(BetSizingConfig {
        options,
        do_not_calculate_bet_sizing_stats: msg.bool_or_false(2),
    })
}

/// Decodes a `.filter2` or `.filter2l` file into a `FilterEntity` (including ALL OR-branches,
/// all 93 `ActionParameters`, all 29 `HandOptionParameters`, 169-hand range, `BoardTree`, `BetSizing`).
pub fn decode_filter(raw: &[u8], path: Option<&Path>) -> Result<FilterEntity, DecodeError> {
    let payload = resolve_h2n_payload(raw, path, true)?;
    let root = ProtoMessage::parse(&payload.bytes)?;
    let top = unwrap_multi_entity(&root)?;
    let header = decode_multi_entity_header(&top);
    let body = top
        .submessage(10)?
        .ok_or(DecodeError::MissingEntityContainer(10))?;

    let mut decode_warnings = Vec::new();
    let mut streets = Vec::new();
    for sf in body.all(1) {
        let sm = sf.as_message()?;
        let street = H2nStreet::from_proto(sm.u64_opt(1).map(|v| v as u32));
        let details = match sm.submessage(2)? {
            Some(dm) => Some(StreetDetails {
                initial_players_count: decode_range_field(&dm, 1)?,
                initial_pot: decode_range_field(&dm, 2)?,
            }),
            None => None,
        };
        let mut branches = Vec::new();
        for rf in sm.all(3) {
            let rm = rf.as_message()?;
            let mut actions = Vec::new();
            for af in rm.all(1) {
                let am = af.as_message()?;
                actions.push(decode_action_in_filter(&am, &mut decode_warnings)?);
            }
            branches.push(ActionRow { actions });
        }
        streets.push(StreetFilter {
            street,
            details,
            branches,
        });
    }

    let groups_ids = body.repeated_i32(2);
    let hand_strength = match body.submessage(3)? {
        Some(hs) => Some(decode_hand_strength(&hs)?),
        None => None,
    };

    let mut hand_options = Vec::new();
    for hf in body.all(4) {
        let hm = hf.as_message()?;
        let id = hm.i32_or_zero(1);
        let name = hand_option_name(id).map(str::to_string);
        let value = match hm.f64_opt(2) {
            Some(raw) if !raw.is_finite() => {
                let w = format!(
                    "non_finite:hand_option:p{}({})",
                    id,
                    name.as_deref().unwrap_or("option")
                );
                if !decode_warnings.contains(&w) {
                    decode_warnings.push(w);
                }
                continue;
            }
            Some(raw) => raw,
            None => 0.0,
        };
        let decoded_positions = if id == 17 && value >= 0.0 {
            decode_position_mask(value as u32)
        } else {
            Vec::new()
        };
        hand_options.push(HandOptionParam {
            id,
            name,
            value,
            decoded_positions,
        });
    }

    let board_groups_ids = body.repeated_i32(5);
    let build_second_diagram = body.bool_or_false(6);
    let bet_sizing = match body.submessage(7)? {
        Some(bs) => {
            let cfg = decode_bet_sizing_msg(&bs)?;
            if cfg.options.is_empty() && !cfg.do_not_calculate_bet_sizing_stats {
                None
            } else {
                Some(cfg)
            }
        }
        None => None,
    };
    let is_streets_or = body.bool_or_false(8);
    let is_auto_description_hidden = body.bool_or_false(9);

    Ok(FilterEntity {
        header,
        streets,
        is_streets_or,
        groups_ids,
        board_groups_ids,
        hand_strength,
        hand_options,
        bet_sizing,
        build_second_diagram,
        is_auto_description_hidden,
        was_encrypted: payload.was_encrypted,
        decode_warnings,
    })
}

/// Decodes an `.exst` or `.exstl` file into an `ExpressionStatEntity`.
pub fn decode_expression_stat(
    raw: &[u8],
    path: Option<&Path>,
) -> Result<ExpressionStatEntity, DecodeError> {
    let payload = resolve_h2n_payload(raw, path, true)?;
    let root = ProtoMessage::parse(&payload.bytes)?;
    let top = unwrap_multi_entity(&root)?;
    let header = decode_multi_entity_header(&top);
    let container = top
        .submessage(22)?
        .ok_or(DecodeError::MissingEntityContainer(22))?;
    let expression = match container.submessage(1)? {
        Some(em) => decode_statistical_expression(&em),
        None => StatisticalExpression::default(),
    };
    Ok(ExpressionStatEntity {
        header,
        expression,
        was_encrypted: payload.was_encrypted,
    })
}

// ============================================================================
// Templates (.tfont, .tbckd, .tborder), FilterGroup (.fgroup2), Alias (.alias), .cg2
// ============================================================================

/// Decodes a `.tfont` file (supports both `Template<FontOptions>` f20 and legacy `TemplatedFont` f18).
pub fn decode_font_template(raw: &[u8], path: Option<&Path>) -> Result<FontTemplate, DecodeError> {
    let payload = resolve_h2n_payload(raw, path, true)?;
    let root = ProtoMessage::parse(&payload.bytes)?;
    let top = unwrap_multi_entity(&root)?;
    let header = decode_multi_entity_header(&top);
    let font = if let Some(t20) = top.submessage(20)? {
        t20.submessage(1)?
            .map(|m| decode_font_options(&m))
            .unwrap_or_default()
    } else if let Some(t18) = top.submessage(18)? {
        t18.submessage(1)?
            .map(|m| decode_font_options(&m))
            .unwrap_or_default()
    } else {
        return Err(DecodeError::MissingEntityContainer(20));
    };
    Ok(FontTemplate { header, font })
}

/// Decodes a `.tbckd` file (supports both `Template<CellBackground>` f21 and legacy `TemplatedBackground` f17).
pub fn decode_background_template(
    raw: &[u8],
    path: Option<&Path>,
) -> Result<BackgroundTemplate, DecodeError> {
    let payload = resolve_h2n_payload(raw, path, true)?;
    let root = ProtoMessage::parse(&payload.bytes)?;
    let top = unwrap_multi_entity(&root)?;
    let header = decode_multi_entity_header(&top);
    let background = if let Some(t21) = top.submessage(21)? {
        t21.submessage(1)?
            .and_then(|cb| cb.string_opt(1))
            .unwrap_or_default()
    } else if let Some(t17) = top.submessage(17)? {
        t17.string_opt(1).unwrap_or_default()
    } else {
        return Err(DecodeError::MissingEntityContainer(21));
    };
    Ok(BackgroundTemplate { header, background })
}

/// Decodes a `.tborder` file (supports both `Template<BorderOptions>` f19 and legacy `TemplatedBorder` f16).
pub fn decode_border_template(
    raw: &[u8],
    path: Option<&Path>,
) -> Result<BorderTemplate, DecodeError> {
    let payload = resolve_h2n_payload(raw, path, true)?;
    let root = ProtoMessage::parse(&payload.bytes)?;
    let top = unwrap_multi_entity(&root)?;
    let header = decode_multi_entity_header(&top);
    let border = if let Some(t19) = top.submessage(19)? {
        t19.submessage(1)?
            .map(|m| decode_border_options(&m))
            .unwrap_or_default()
    } else if let Some(t16) = top.submessage(16)? {
        t16.submessage(1)?
            .map(|m| decode_border_options(&m))
            .unwrap_or_default()
    } else {
        return Err(DecodeError::MissingEntityContainer(19));
    };
    Ok(BorderTemplate { header, border })
}

/// Decodes a `.fgroup2` file (`FilterGroup`, `f107 -> f11`).
pub fn decode_filter_group(
    raw: &[u8],
    path: Option<&Path>,
) -> Result<FilterGroupEntity, DecodeError> {
    let payload = resolve_h2n_payload(raw, path, true)?;
    let root = ProtoMessage::parse(&payload.bytes)?;
    let top = unwrap_multi_entity(&root)?;
    let header = decode_multi_entity_header(&top);
    let body = top
        .submessage(11)?
        .ok_or(DecodeError::MissingEntityContainer(11))?;
    Ok(FilterGroupEntity {
        header,
        filter_id: body.i32_or_zero(1),
        abbreviation: body.string_opt(2).unwrap_or_default(),
        color: body.string_opt(3),
        is_weak: body.bool_or_false(4),
    })
}

/// Decodes an `.alias` file (`PlayerAlias`, `f107 -> f25`).
pub fn decode_player_alias(
    raw: &[u8],
    path: Option<&Path>,
) -> Result<PlayerAliasEntity, DecodeError> {
    let payload = resolve_h2n_payload(raw, path, true)?;
    let root = ProtoMessage::parse(&payload.bytes)?;
    let top = unwrap_multi_entity(&root)?;
    let header = decode_multi_entity_header(&top);
    let body = top
        .submessage(25)?
        .ok_or(DecodeError::MissingEntityContainer(25))?;
    let mut players = Vec::new();
    for pf in body.all(1) {
        let pm = pf.as_message()?;
        let nickname = pm.string_opt(1).unwrap_or_default();
        let room_id = pm.i32_or_zero(2);
        players.push(NicknameRoom {
            nickname,
            room_id,
            room_name: h2n_room_name(room_id).to_string(),
        });
    }
    Ok(PlayerAliasEntity {
        header,
        players,
        integrate_into_hud: body.bool_or_false(2),
    })
}

/// Decodes `BetSizing.cg2` (`ConfigBetSizing`).
pub fn decode_bet_sizing_config(
    raw: &[u8],
    path: Option<&Path>,
) -> Result<BetSizingConfig, DecodeError> {
    let payload = resolve_h2n_payload(raw, path, false)?;
    let root = ProtoMessage::parse(&payload.bytes)?;
    Ok(decode_bet_sizing_msg(&root)?)
}

fn decode_fish_reg_option(msg: &ProtoMessage<'_>) -> Result<FishRegOption, ProtoError> {
    Ok(FishRegOption {
        vpip_range: decode_range_field(msg, 1)?,
        pfr_range: decode_range_field(msg, 2)?,
        vpip_pfr_diff_range: decode_range_field(msg, 3)?,
        limp_range: decode_range_field(msg, 4)?,
        min_hands_count: msg.i32_or_zero(5),
        min_hands_count_to_be_reg: msg.i32_or_zero(6),
    })
}

fn decode_game_types_range(msg: &ProtoMessage<'_>) -> Result<GameTypesRange, ProtoError> {
    Ok(GameTypesRange {
        is_texas_holdem: msg.bool_or_false(1),
        is_omaha: msg.bool_or_false(2),
        is_no_limit: msg.bool_or_false(3),
        is_pot_limit: msg.bool_or_false(4),
        is_limit: msg.bool_or_false(5),
        is_cash: msg.bool_or_false(6),
        is_tourney: msg.bool_or_false(7),
        is_zoom: msg.bool_or_false(9),
        is_cap: msg.bool_or_false(10),
        players_in_hand_range: decode_range_field(msg, 11)?,
        bb_amount_range: decode_range_field(msg, 12)?,
        table_size_range: decode_range_field(msg, 14)?,
        has_straddle_poster: msg.bool_or_false(15),
        ante_range: decode_range_field(msg, 16)?,
        room_id: msg.i32_opt(17),
        is_short_deck_family: msg.bool_or_false(18),
        is_omaha_five: msg.bool_or_false(19),
    })
}

/// Decodes `GameTypes.cg2` (`ConfigGameTypes`).
pub fn decode_game_types_config(
    raw: &[u8],
    path: Option<&Path>,
) -> Result<GameTypesConfig, DecodeError> {
    let payload = resolve_h2n_payload(raw, path, false)?;
    let root = ProtoMessage::parse(&payload.bytes)?;
    let mut profiles = Vec::new();
    for pf in root.all(1) {
        let pm = pf.as_message()?;
        profiles.push(GameTypeProfile {
            name: pm.string_opt(1).unwrap_or_default(),
            id: pm.i32_or_zero(2),
            game_types_range: match pm.submessage(3)? {
                Some(gm) => Some(decode_game_types_range(&gm)?),
                None => None,
            },
            fish_reg_option: match pm.submessage(4)? {
                Some(fm) => Some(decode_fish_reg_option(&fm)?),
                None => None,
            },
            popup_profile_id: pm.i32_or_zero(5),
            default_hud_profile_id: pm.i32_or_zero(6),
        });
    }
    Ok(GameTypesConfig {
        profiles,
        requires_profiles_dialog: root.bool_or_false(2),
    })
}

/// Decodes just the `MultiEntityHeader` (id + name + pack info) from any `f107` H2N3 entity file.
pub fn decode_entity_header(
    raw: &[u8],
    path: Option<&Path>,
) -> Result<(MultiEntityHeader, bool), DecodeError> {
    let payload = resolve_h2n_payload(raw, path, true)?;
    let root = ProtoMessage::parse(&payload.bytes)?;
    let top = unwrap_multi_entity(&root)?;
    Ok((decode_multi_entity_header(&top), payload.was_encrypted))
}

/// Convenience wrapper reading a file from disk and decoding with `f`.
pub fn read_and_decode<T, F>(path: &Path, f: F) -> Result<T, DecodeError>
where
    F: FnOnce(&[u8], Option<&Path>) -> Result<T, DecodeError>,
{
    let raw = std::fs::read(path).map_err(|source| DecodeError::Io {
        path: path.display().to_string(),
        source,
    })?;
    f(&raw, Some(path))
}
