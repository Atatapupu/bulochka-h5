//! Runtime `tao::window::Icon` construction using the shared programmatic PokerDesk emblem.

#[path = "icon_gen.rs"]
mod icon_gen;

use tao::window::Icon;

/// Builds a `tao::window::Icon` of `size x size` pixels (e.g. 32 for titlebar, 64 for taskbar).
pub fn build_window_icon(size: u32) -> Option<Icon> {
    let rgba = icon_gen::render_pokerdesk_icon_rgba(size);
    Icon::from_rgba(rgba, size, size).ok()
}

#[cfg(test)]
pub fn render_icon_rgba_for_test(size: u32) -> Vec<u8> {
    icon_gen::render_pokerdesk_icon_rgba(size)
}
