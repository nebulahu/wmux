//! Shared high-leverage GPUI primitives and compact UI formatting helpers.
//!
//! Centralizes repeated modal shells, badges, keycap chips, section headers,
//! floating banners, and compact path/branch labels so visual craft stays
//! consistent across the titlebar, sidebar, block timeline, AI cards, and modals.

use crate::ui::theme::Theme;
use gpui::{
    Div, FontWeight, Hsla, InteractiveElement, MouseButton, ParentElement, SharedString, Stateful,
    Styled, div, px,
};

/// Extracts just the leaf folder name for ultra-compact block headers and input docks.
pub(crate) fn leaf_cwd_label(cwd: Option<&str>) -> Option<String> {
    let raw = cwd?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(name) = std::path::Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
    {
        return Some(name.to_string());
    }
    Some(raw.to_string())
}

/// Formats a directory path with a `"~"` fallback for sidebar workspace rows and dashboards.
pub(crate) fn format_compact_cwd(cwd: Option<&str>) -> String {
    let Some(raw) = cwd else {
        return "~".to_string();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "~".to_string();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 30 {
        return trimmed.to_string();
    }
    let tail: String = chars[chars.len() - 28..].iter().collect();
    format!("…{tail}")
}

/// Truncates a long Git branch name cleanly with an ellipsis for compact pills.
pub(crate) fn format_compact_branch(branch: &str) -> String {
    let trimmed = branch.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 26 {
        return trimmed.to_string();
    }
    let head: String = chars[..14].iter().collect();
    let tail: String = chars[chars.len() - 10..].iter().collect();
    format!("{head}…{tail}")
}

/// Full-viewport modal overlay backdrop using consistent theme dim & centered layout.
pub(crate) fn modal_backdrop(id: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .bg(Theme::overlay_backdrop())
        .flex()
        .items_center()
        .justify_center()
}

/// Consistent Warp/Zed elevated modal card shell that blocks click-through to the backdrop.
pub(crate) fn modal_card(id: &'static str, width: f32) -> Stateful<Div> {
    div()
        .id(id)
        .w(px(width))
        .rounded(px(14.0))
        .bg(Theme::bg_modal())
        .border_1()
        .border_color(Theme::border_strong())
        .shadow(Theme::shadow_modal())
        .font_family(Theme::UI_FONT_FAMILY)
        .text_color(Theme::text_primary())
        .overflow_hidden()
        .flex()
        .flex_col()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
}

/// Consistent shortcut keycap chip (`Ctrl+K`, `Enter`, `Esc`, etc.).
pub(crate) fn kbd_chip(text: impl Into<SharedString>, mono_font: impl Into<SharedString>) -> Div {
    div()
        .px(px(6.0))
        .py(px(2.0))
        .rounded(px(4.5))
        .bg(Theme::bg_kbd())
        .border_1()
        .border_color(Theme::border_kbd())
        .font_family(mono_font.into())
        .text_xs()
        .text_color(Theme::text_primary())
        .whitespace_nowrap()
        .child(text.into())
}

/// Subtle muted section header label used across sidebars and modals.
pub(crate) fn section_eyebrow(label: impl Into<SharedString>) -> Div {
    div()
        .font_family(Theme::UI_FONT_FAMILY)
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(Theme::text_muted())
        .child(label.into())
}

/// Floating elevated notification card (toasts and inline error banners).
pub(crate) fn floating_banner(id: &'static str, accent: Hsla) -> Stateful<Div> {
    div()
        .id(id)
        .px(px(12.0))
        .py(px(8.0))
        .rounded(px(10.0))
        .bg(Theme::bg_surface_elevated())
        .border_1()
        .border_color(accent)
        .shadow(Theme::shadow_floating())
        .font_family(Theme::UI_FONT_FAMILY)
        .text_xs()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
}
