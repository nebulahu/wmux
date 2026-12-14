use crate::ui::app_view::WmuxApp;
use crate::ui::search_bar::VisibleSearchHighlight;
use crate::ui::terminal_links::DetectedUrl;
use crate::ui::theme::Theme;
use gpui::{
    AnyElement, App, Bounds, Display, Element, ElementId, ElementInputHandler, Entity, FlexDirection,
    FocusHandle, Font, FontStyle, FontWeight, GlobalElementId, InspectorElementId, IntoElement,
    LayoutId, Pixels, Point, SharedString, Size, Style, TextRun, UnderlineStyle, Window, fill,
    outline, px,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use wmux_protocol::model::{PaneId, Rgb, TerminalCell, TerminalScreen};

/// Shared horizontal outer inset (each side, in logical px) around `TerminalCanvas`
/// across Prompt Dock (`8px` margin + `1px` border), Running Card (`8px` list padding + `1px` border),
/// and Alt-Screen/Classic pane body (`9px` horizontal padding), ensuring identical PTY `cols`
/// across idle -> running -> alt-screen transitions with zero resize thrashing.
pub const PANE_CANVAS_OUTER_INSET_X_PX: f32 = 9.0;

const MONOSPACE_FONT_FALLBACKS: &[&str] = &[
    "Cascadia Mono",
    "Cascadia Code",
    "Consolas",
    "JetBrains Mono",
    "Fira Code",
    "Sarasa Mono SC",
    "Courier New",
    "Lucida Console",
];

/// Resolves the preferred terminal font against actually-installed system fonts,
/// falling back to a known Windows monospace font so GPUI never silently falls
/// back to a proportional UI font like `Segoe UI`.
pub fn resolve_terminal_font_family(preferred: &str, available_fonts: &[String]) -> String {
    let trimmed = preferred.trim();
    if !trimmed.is_empty()
        && let Some(matched) = available_fonts
            .iter()
            .find(|name| name.eq_ignore_ascii_case(trimmed))
    {
        return matched.clone();
    }

    for candidate in MONOSPACE_FONT_FALLBACKS {
        if let Some(matched) = available_fonts
            .iter()
            .find(|name| name.eq_ignore_ascii_case(candidate))
        {
            return matched.clone();
        }
    }

    if trimmed.is_empty() {
        "Consolas".to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowStyleRun {
    pub byte_len: usize,
    pub fg: Rgb,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowSegment {
    pub start_col: usize,
    pub wide: bool,
    pub text: String,
    pub runs: Vec<RowStyleRun>,
}

/// Computes terminal grid metrics from viewport geometry and measured glyph advances.
/// Prefers the `'0'` (ch) advance when `'M'` is disproportionately wide (proportional fallback).
#[allow(clippy::too_many_arguments)]
pub fn compute_terminal_metrics(
    origin_x: f32,
    origin_y: f32,
    width: f32,
    height: f32,
    font_size: f32,
    line_height_mult: f32,
    measured_m_advance: Option<f32>,
    measured_zero_advance: Option<f32>,
) -> TerminalMetrics {
    compute_terminal_metrics_scaled(
        origin_x,
        origin_y,
        width,
        height,
        font_size,
        line_height_mult,
        measured_m_advance,
        measured_zero_advance,
        1.0,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn compute_terminal_metrics_scaled(
    origin_x: f32,
    origin_y: f32,
    width: f32,
    height: f32,
    font_size: f32,
    line_height_mult: f32,
    measured_m_advance: Option<f32>,
    measured_zero_advance: Option<f32>,
    scale_factor: f32,
) -> TerminalMetrics {
    let scale = scale_factor.max(1.0);
    let snap = |v: f32| ((v * scale).round() / scale).max(1.0);

    let fallback_cell_w = (font_size * 0.6).max(1.0);
    let raw_cell_w = match (measured_zero_advance, measured_m_advance) {
        (Some(z), Some(m)) if z > 1.0 && m > 1.0 => {
            if (m - z).abs() > 1.0 {
                z
            } else {
                m
            }
        }
        (Some(z), _) if z > 1.0 => z,
        (_, Some(m)) if m > 1.0 => m,
        _ => fallback_cell_w,
    };
    let cell_w_f = raw_cell_w;
    let line_h_f = snap((font_size * line_height_mult).ceil());
    let cell_width = px(cell_w_f);
    let line_height = px(line_h_f);

    let pad_x = 8.0;
    let pad_y = 6.0;
    let usable_w = (width - pad_x * 2.0).max(cell_w_f * 2.0);
    let usable_h = (height - pad_y * 2.0).max(line_h_f);
    let cols = (usable_w / cell_w_f.max(1.0)).floor().clamp(4.0, 500.0) as u16;
    let rows = (usable_h / line_h_f.max(1.0)).floor().clamp(2.0, 200.0) as u16;

    TerminalMetrics {
        origin: Point::new(px(snap(origin_x + pad_x)), px(snap(origin_y + pad_y))),
        cell_width,
        line_height,
        cols,
        rows,
    }
}

pub type PaneViewportMap = Rc<RefCell<HashMap<PaneId, Size<Pixels>>>>;

/// Measures `'M'` and `'0'` glyph advances for the resolved monospace font in GPUI.
pub fn measure_terminal_font_advances(
    font_family: SharedString,
    font_size: Pixels,
    window: &mut Window,
) -> (Option<f32>, Option<f32>) {
    let base_font = make_font(font_family, false, false);
    let font_id = window.text_system().resolve_font(&base_font);
    let measured_m = window
        .text_system()
        .advance(font_id, font_size, 'M')
        .ok()
        .map(|s| f32::from(s.width));
    let measured_zero = window
        .text_system()
        .advance(font_id, font_size, '0')
        .ok()
        .map(|s| f32::from(s.width));
    (measured_m, measured_zero)
}

/// Computes the pane's true PTY `(cols, rows)` from the full pane body viewport dimensions
/// (subtracting `PANE_CANVAS_OUTER_INSET_X_PX` on both sides) so Blocks mode (Prompt Dock /
/// Running Card) and Alt-Screen / Classic mode always compute identical PTY grid sizes.
#[allow(clippy::too_many_arguments)]
pub fn compute_pty_grid_from_viewport(
    viewport_width: f32,
    viewport_height: f32,
    font_size: f32,
    line_height_mult: f32,
    measured_m_advance: Option<f32>,
    measured_zero_advance: Option<f32>,
    scale_factor: f32,
) -> (u16, u16) {
    let canvas_width = (viewport_width - PANE_CANVAS_OUTER_INSET_X_PX * 2.0).max(16.0);
    let m = compute_terminal_metrics_scaled(
        0.0,
        0.0,
        canvas_width,
        viewport_height,
        font_size,
        line_height_mult,
        measured_m_advance,
        measured_zero_advance,
        scale_factor,
    );
    (m.cols, m.rows)
}

/// Lightweight wrapper element that reports its laid-out `Bounds<Pixels>` during `prepaint`
/// *before* prepainting its child, used both to measure the full pane viewport for PTY sizing
/// and to measure actual rendered heights of virtualized Block cards.
pub struct BoundsObserverElement {
    child: AnyElement,
    fill_height: bool,
    on_bounds: Box<dyn FnMut(Bounds<Pixels>)>,
}

impl BoundsObserverElement {
    pub fn fill(
        child: impl IntoElement,
        on_bounds: impl FnMut(Bounds<Pixels>) + 'static,
    ) -> Self {
        Self {
            child: child.into_any_element(),
            fill_height: true,
            on_bounds: Box::new(on_bounds),
        }
    }

    pub fn auto_height(
        child: impl IntoElement,
        on_bounds: impl FnMut(Bounds<Pixels>) + 'static,
    ) -> Self {
        Self {
            child: child.into_any_element(),
            fill_height: false,
            on_bounds: Box::new(on_bounds),
        }
    }
}

impl IntoElement for BoundsObserverElement {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for BoundsObserverElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let child_layout = self.child.request_layout(window, cx);
        let mut style = Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_shrink: if self.fill_height { 1.0 } else { 0.0 },
            ..Style::default()
        };
        style.size.width = gpui::relative(1.0).into();
        if self.fill_height {
            style.size.height = gpui::relative(1.0).into();
        }
        (window.request_layout(style, [child_layout], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        (self.on_bounds)(bounds);
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

/// Hosts the Warp Command Input Editor dock in GPUI when no live `TerminalCanvas` is mounted:
/// 1. Registers `ElementInputHandler` during `paint` (when `is_active`) so printable keys and
///    Win32 CJK IME compositions deliver into `WmuxApp::replace_text_in_range` / `bounds_for_range`.
/// 2. Computes true PTY `(cols, rows)` from `pty_viewport_sizes` during `prepaint` and reports
///    `on_metrics` so resizing the window while idle in Warp Editor mode keeps ConPTY sized
///    identically to Running Card and Alt-Screen views without resize thrashing.
pub struct WarpInputHostElement {
    child: AnyElement,
    pane_id: PaneId,
    font_family: SharedString,
    font_size: Pixels,
    line_height_mult: f32,
    is_active: bool,
    focus_handle: FocusHandle,
    app_entity: Entity<WmuxApp>,
    pty_viewport_sizes: PaneViewportMap,
    on_metrics: Rc<dyn Fn(PaneId, TerminalMetrics)>,
}

impl WarpInputHostElement {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        child: impl IntoElement,
        pane_id: PaneId,
        font_family: SharedString,
        font_size: Pixels,
        line_height_mult: f32,
        is_active: bool,
        focus_handle: FocusHandle,
        app_entity: Entity<WmuxApp>,
        pty_viewport_sizes: PaneViewportMap,
        on_metrics: Rc<dyn Fn(PaneId, TerminalMetrics)>,
    ) -> Self {
        Self {
            child: child.into_any_element(),
            pane_id,
            font_family,
            font_size,
            line_height_mult,
            is_active,
            focus_handle,
            app_entity,
            pty_viewport_sizes,
            on_metrics,
        }
    }
}

impl IntoElement for WarpInputHostElement {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for WarpInputHostElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let child_layout = self.child.request_layout(window, cx);
        let mut style = Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_shrink: 0.0,
            ..Style::default()
        };
        style.size.width = gpui::relative(1.0).into();
        (window.request_layout(style, [child_layout], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        if let Some(vp_size) = self.pty_viewport_sizes.borrow().get(&self.pane_id).copied()
            && f32::from(vp_size.width) > 1.0
            && f32::from(vp_size.height) > 1.0
        {
            let (measured_m, measured_zero) =
                measure_terminal_font_advances(self.font_family.clone(), self.font_size, window);
            let canvas_width =
                (f32::from(vp_size.width) - PANE_CANVAS_OUTER_INSET_X_PX * 2.0).max(16.0);
            let metrics = compute_terminal_metrics_scaled(
                f32::from(bounds.origin.x),
                f32::from(bounds.origin.y),
                canvas_width,
                f32::from(vp_size.height),
                f32::from(self.font_size),
                self.line_height_mult,
                measured_m,
                measured_zero,
                window.scale_factor(),
            );
            (self.on_metrics)(self.pane_id, metrics);
        }
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.is_active {
            window.handle_input(
                &self.focus_handle,
                ElementInputHandler::new(bounds, self.app_entity.clone()),
                cx,
            );
        }
        self.child.paint(window, cx);
    }
}

/// Stroke weights (`0` = none, `1` = light, `2` = heavy) along the four arms of a box-drawing cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxStrokes {
    pub left: u8,
    pub right: u8,
    pub up: u8,
    pub down: u8,
}

impl BoxStrokes {
    pub const fn new(left: u8, right: u8, up: u8, down: u8) -> Self {
        Self {
            left,
            right,
            up,
            down,
        }
    }
}

/// Maps common Unicode box-drawing characters (`U+2500..=U+257F`) to pixel-exact stroke segments
/// so borders in TUI apps (Claude Code, btop, lazygit, tmux) render without subpixel gaps.
pub fn box_drawing_strokes(ch: char) -> Option<BoxStrokes> {
    Some(match ch {
        '─' | '╌' | '┄' | '┈' => BoxStrokes::new(1, 1, 0, 0),
        '━' | '╍' | '┅' | '┉' | '═' => BoxStrokes::new(2, 2, 0, 0),
        '│' | '╎' | '┆' | '┊' => BoxStrokes::new(0, 0, 1, 1),
        '┃' | '╏' | '┇' | '┋' | '║' => BoxStrokes::new(0, 0, 2, 2),
        '┌' | '╭' => BoxStrokes::new(0, 1, 0, 1),
        '┍' => BoxStrokes::new(0, 2, 0, 1),
        '┎' => BoxStrokes::new(0, 1, 0, 2),
        '┏' | '╔' => BoxStrokes::new(0, 2, 0, 2),
        '┐' | '╮' => BoxStrokes::new(1, 0, 0, 1),
        '┑' => BoxStrokes::new(2, 0, 0, 1),
        '┒' => BoxStrokes::new(1, 0, 0, 2),
        '┓' | '╗' => BoxStrokes::new(2, 0, 0, 2),
        '└' | '╰' => BoxStrokes::new(0, 1, 1, 0),
        '┕' => BoxStrokes::new(0, 2, 1, 0),
        '┖' => BoxStrokes::new(0, 1, 2, 0),
        '┗' | '╚' => BoxStrokes::new(0, 2, 2, 0),
        '┘' | '╯' => BoxStrokes::new(1, 0, 1, 0),
        '┙' => BoxStrokes::new(2, 0, 1, 0),
        '┚' => BoxStrokes::new(1, 0, 2, 0),
        '┛' | '╝' => BoxStrokes::new(2, 0, 2, 0),
        '├' => BoxStrokes::new(0, 1, 1, 1),
        '┝' => BoxStrokes::new(0, 2, 1, 1),
        '┠' => BoxStrokes::new(0, 1, 2, 2),
        '┣' | '╠' => BoxStrokes::new(0, 2, 2, 2),
        '┤' => BoxStrokes::new(1, 0, 1, 1),
        '┥' => BoxStrokes::new(2, 0, 1, 1),
        '┨' => BoxStrokes::new(1, 0, 2, 2),
        '┫' | '╣' => BoxStrokes::new(2, 0, 2, 2),
        '┬' => BoxStrokes::new(1, 1, 0, 1),
        '┯' => BoxStrokes::new(2, 2, 0, 1),
        '┰' => BoxStrokes::new(1, 1, 0, 2),
        '┳' | '╦' => BoxStrokes::new(2, 2, 0, 2),
        '┴' => BoxStrokes::new(1, 1, 1, 0),
        '┷' => BoxStrokes::new(2, 2, 1, 0),
        '┸' => BoxStrokes::new(1, 1, 2, 0),
        '┻' | '╩' => BoxStrokes::new(2, 2, 2, 0),
        '┼' => BoxStrokes::new(1, 1, 1, 1),
        '┿' => BoxStrokes::new(2, 2, 1, 1),
        '╂' => BoxStrokes::new(1, 1, 2, 2),
        '╋' | '╬' => BoxStrokes::new(2, 2, 2, 2),
        '╴' => BoxStrokes::new(1, 0, 0, 0),
        '╵' => BoxStrokes::new(0, 0, 1, 0),
        '╶' => BoxStrokes::new(0, 1, 0, 0),
        '╷' => BoxStrokes::new(0, 0, 0, 1),
        '╸' => BoxStrokes::new(2, 0, 0, 0),
        '╹' => BoxStrokes::new(0, 0, 2, 0),
        '╺' => BoxStrokes::new(0, 2, 0, 0),
        '╻' => BoxStrokes::new(0, 0, 0, 2),
        _ => return None,
    })
}

/// Sanitizes control characters, BiDi/zero-width formatters, and self-painted box-drawing glyphs
/// so DirectWrite never hits control-char newlines or non-monotonic cluster panics in `gpui`.
fn sanitize_terminal_cell_char(ch: char) -> char {
    if ch == '\0'
        || ch.is_control()
        || matches!(
            ch,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
        )
        || box_drawing_strokes(ch).is_some()
    {
        ' '
    } else {
        ch
    }
}

/// Splits a terminal row into cell-anchored narrow and wide segments so every
/// narrow glyph aligns to `origin.x + col * cell_width` and CJK/non-ASCII glyphs
/// never shift subsequent columns or trigger multi-char DirectWrite cluster panics.
pub fn build_row_segments(row: &[TerminalCell]) -> Vec<RowSegment> {
    let mut segments: Vec<RowSegment> = Vec::new();
    let mut current: Option<RowSegment> = None;

    for (col, cell) in row.iter().enumerate() {
        if cell.flags.wide_spacer {
            continue;
        }
        let ch = sanitize_terminal_cell_char(cell.ch);
        let ch_len = ch.len_utf8();

        if cell.flags.wide || !ch.is_ascii() {
            if let Some(seg) = current.take() {
                segments.push(seg);
            }
            segments.push(RowSegment {
                start_col: col,
                wide: cell.flags.wide,
                text: ch.to_string(),
                runs: vec![RowStyleRun {
                    byte_len: ch_len,
                    fg: cell.fg,
                    bold: cell.flags.bold,
                    italic: cell.flags.italic,
                    underline: cell.flags.underline,
                }],
            });
            continue;
        }

        let seg = current.get_or_insert_with(|| RowSegment {
            start_col: col,
            wide: false,
            text: String::new(),
            runs: Vec::new(),
        });
        seg.text.push(ch);
        if let Some(last) = seg.runs.last_mut()
            && last.fg == cell.fg
            && last.bold == cell.flags.bold
            && last.italic == cell.flags.italic
            && last.underline == cell.flags.underline
        {
            last.byte_len += ch_len;
        } else {
            seg.runs.push(RowStyleRun {
                byte_len: ch_len,
                fg: cell.fg,
                bold: cell.flags.bold,
                italic: cell.flags.italic,
                underline: cell.flags.underline,
            });
        }
    }

    if let Some(seg) = current.take() {
        segments.push(seg);
    }

    segments
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorBlinkState {
    visible: bool,
    focused: bool,
    interval_ms: u64,
    last_change_ms: u64,
}

impl CursorBlinkState {
    pub fn new(now_ms: u64, interval_ms: u64) -> Self {
        Self {
            visible: true,
            focused: true,
            interval_ms: interval_ms.max(50),
            last_change_ms: now_ms,
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn is_focused(&self) -> bool {
        self.focused
    }

    pub fn reset(&mut self, now_ms: u64) {
        self.visible = true;
        self.last_change_ms = now_ms;
    }

    pub fn set_focused(&mut self, focused: bool, now_ms: u64) {
        self.focused = focused;
        self.visible = true;
        self.last_change_ms = now_ms;
    }

    /// Advances the blink timer; returns `true` when cursor visibility flipped.
    pub fn advance(&mut self, now_ms: u64) -> bool {
        if !self.focused {
            return false;
        }
        if now_ms.saturating_sub(self.last_change_ms) >= self.interval_ms {
            self.visible = !self.visible;
            self.last_change_ms = now_ms;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridSelection {
    pub pane_id: PaneId,
    pub start: (usize, usize),
    pub end: (usize, usize),
}

impl GridSelection {
    pub fn normalized(&self) -> ((usize, usize), (usize, usize)) {
        if self.start.1 < self.end.1 || (self.start.1 == self.end.1 && self.start.0 <= self.end.0)
        {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }

    pub fn contains(&self, col: usize, row: usize) -> bool {
        let ((sc, sr), (ec, er)) = self.normalized();
        if row < sr || row > er {
            return false;
        }
        if sr == er {
            col >= sc && col <= ec
        } else if row == sr {
            col >= sc
        } else if row == er {
            col <= ec
        } else {
            true
        }
    }
}

fn is_terminal_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '/' | '.' | ':' | '\\' | '@' | '~')
}

/// Computes inclusive `(start_col, end_col)` bounds of the token under `col` for double-click selection
/// (supports Git branch names like `codex/fix-azyv-1489-supergroup`, paths, and identifiers).
pub fn select_word_bounds_in_row(row: &[TerminalCell], col: usize) -> Option<(usize, usize)> {
    if row.is_empty() {
        return None;
    }
    let mut idx = col.min(row.len() - 1);
    if row[idx].flags.wide_spacer && idx > 0 {
        idx -= 1;
    }
    let ch = row[idx].ch;
    if ch == '\0' || ch.is_whitespace() {
        return None;
    }
    let match_word = is_terminal_word_char(ch);
    let matches_kind = |c: char| -> bool {
        if c == '\0' || c.is_whitespace() {
            false
        } else if match_word {
            is_terminal_word_char(c)
        } else {
            !is_terminal_word_char(c)
        }
    };

    let mut start = idx;
    while start > 0 {
        let prev = start - 1;
        if row[prev].flags.wide_spacer {
            if prev > 0 && matches_kind(row[prev - 1].ch) {
                start = prev - 1;
                continue;
            }
            break;
        }
        if matches_kind(row[prev].ch) {
            start = prev;
        } else {
            break;
        }
    }

    let mut end = idx;
    if row[end].flags.wide && end + 1 < row.len() && row[end + 1].flags.wide_spacer {
        end += 1;
    }
    while end + 1 < row.len() {
        let next = end + 1;
        if row[next].flags.wide_spacer {
            end = next;
            continue;
        }
        if matches_kind(row[next].ch) {
            end = next;
            if row[end].flags.wide && end + 1 < row.len() && row[end + 1].flags.wide_spacer {
                end += 1;
            }
        } else {
            break;
        }
    }

    Some((start, end))
}

/// Computes inclusive `(start_col, end_col)` bounds of non-whitespace content in `row` for triple-click selection.
pub fn select_line_bounds_in_row(row: &[TerminalCell]) -> Option<(usize, usize)> {
    let first = row
        .iter()
        .position(|c| !c.flags.wide_spacer && c.ch != '\0' && !c.ch.is_whitespace())?;
    let last = row
        .iter()
        .rposition(|c| !c.flags.wide_spacer && c.ch != '\0' && !c.ch.is_whitespace())?;
    let end = if row[last].flags.wide && last + 1 < row.len() && row[last + 1].flags.wide_spacer {
        last + 1
    } else {
        last
    };
    Some((first, end))
}

#[derive(Clone, Copy, Debug)]
pub struct TerminalMetrics {
    pub origin: Point<Pixels>,
    pub cell_width: Pixels,
    pub line_height: Pixels,
    pub cols: u16,
    pub rows: u16,
}

pub struct TerminalCanvas {
    pane_id: PaneId,
    screen: Option<Arc<TerminalScreen>>,
    font_family: SharedString,
    font_size: Pixels,
    line_height_mult: f32,
    is_active: bool,
    cursor_blink_visible: bool,
    selection: Option<GridSelection>,
    search_highlights: Vec<VisibleSearchHighlight>,
    hovered_link: Option<DetectedUrl>,
    ime_preedit: Option<String>,
    focus_handle: FocusHandle,
    app_entity: Entity<WmuxApp>,
    on_metrics: Rc<dyn Fn(PaneId, TerminalMetrics)>,
    row_slice_start: Option<usize>,
    pty_viewport_sizes: Option<PaneViewportMap>,
    canvas_bg: Option<gpui::Hsla>,
}

impl TerminalCanvas {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pane_id: PaneId,
        screen: Option<Arc<TerminalScreen>>,
        font_family: SharedString,
        font_size: Pixels,
        line_height_mult: f32,
        is_active: bool,
        cursor_blink_visible: bool,
        selection: Option<GridSelection>,
        hovered_link: Option<DetectedUrl>,
        ime_preedit: Option<String>,
        focus_handle: FocusHandle,
        app_entity: Entity<WmuxApp>,
        on_metrics: Rc<dyn Fn(PaneId, TerminalMetrics)>,
    ) -> Self {
        Self {
            pane_id,
            screen,
            font_family,
            font_size,
            line_height_mult,
            is_active,
            cursor_blink_visible,
            selection,
            search_highlights: Vec::new(),
            hovered_link,
            ime_preedit,
            focus_handle,
            app_entity,
            on_metrics,
            row_slice_start: None,
            pty_viewport_sizes: None,
            canvas_bg: None,
        }
    }

    pub fn with_search_highlights(mut self, highlights: Vec<VisibleSearchHighlight>) -> Self {
        self.search_highlights = highlights;
        self
    }

    /// Renders only the live slice starting at `start_row` (used for Warp Block Running Body
    /// and Bottom Native PTY Prompt Dock) while deriving true PTY `cols`/`rows` from the
    /// pane's full viewport dimensions in `pty_viewport_sizes`.
    pub fn with_live_slice(
        mut self,
        start_row: usize,
        canvas_bg: gpui::Hsla,
        pty_viewport_sizes: PaneViewportMap,
    ) -> Self {
        self.row_slice_start = Some(start_row);
        self.canvas_bg = Some(canvas_bg);
        self.pty_viewport_sizes = Some(pty_viewport_sizes);
        self
    }
}

impl IntoElement for TerminalCanvas {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TerminalCanvas {
    type RequestLayoutState = ();
    type PrepaintState = Option<TerminalMetrics>;

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::Name(format!("term-{}", self.pane_id).into()))
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.0).into();
        style.size.height = gpui::relative(1.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let (measured_m, measured_zero) =
            measure_terminal_font_advances(self.font_family.clone(), self.font_size, window);

        let mut metrics = compute_terminal_metrics_scaled(
            f32::from(bounds.origin.x),
            f32::from(bounds.origin.y),
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            f32::from(self.font_size),
            self.line_height_mult,
            measured_m,
            measured_zero,
            window.scale_factor(),
        );
        if let Some(vp_map) = &self.pty_viewport_sizes
            && let Some(vp_size) = vp_map.borrow().get(&self.pane_id).copied()
            && f32::from(vp_size.width) > 1.0
            && f32::from(vp_size.height) > 1.0
        {
            let (pty_cols, pty_rows) = compute_pty_grid_from_viewport(
                f32::from(vp_size.width),
                f32::from(vp_size.height),
                f32::from(self.font_size),
                self.line_height_mult,
                measured_m,
                measured_zero,
                window.scale_factor(),
            );
            metrics.cols = pty_cols;
            metrics.rows = pty_rows;
        }
        (self.on_metrics)(self.pane_id, metrics);
        Some(metrics)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Paint terminal background canvas.
        window.paint_quad(fill(
            bounds,
            self.canvas_bg.unwrap_or_else(Theme::bg_canvas),
        ));

        if self.is_active {
            window.handle_input(
                &self.focus_handle,
                ElementInputHandler::new(bounds, self.app_entity.clone()),
                cx,
            );
        }

        let Some(metrics) = *prepaint else {
            return;
        };
        let Some(screen) = &self.screen else {
            return;
        };

        let default_bg = Rgb::new(15, 18, 25);
        let cell_w = metrics.cell_width;
        let line_h = metrics.line_height;
        let origin = metrics.origin;
        let start_row = self
            .row_slice_start
            .unwrap_or(0)
            .min(screen.rows_data.len());

        // 1. Paint non-default cell backgrounds and active selection highlights.
        for (vis_idx, row) in screen.rows_data[start_row..].iter().enumerate() {
            let row_idx = start_row + vis_idx;
            let y = origin.y + line_h * vis_idx as f32;
            if y + line_h > bounds.bottom() + px(2.0) {
                break;
            }
            let mut col = 0;
            while col < row.len() {
                let cell = &row[col];
                let selected = self
                    .selection
                    .as_ref()
                    .is_some_and(|sel| sel.pane_id == self.pane_id && sel.contains(col, row_idx));

                if selected {
                    let rect = Bounds::new(
                        Point::new(origin.x + cell_w * col as f32, y),
                        Size::new(cell_w, line_h),
                    );
                    window.paint_quad(fill(rect, Theme::selection_bg()));
                    col += 1;
                    continue;
                }

                if cell.bg != default_bg {
                    let bg_color = cell.bg;
                    let start_col = col;
                    col += 1;
                    while col < row.len() && row[col].bg == bg_color {
                        col += 1;
                    }
                    let rect = Bounds::new(
                        Point::new(origin.x + cell_w * start_col as f32, y),
                        Size::new(cell_w * (col - start_col) as f32, line_h),
                    );
                    window.paint_quad(fill(rect, Theme::from_rgb(bg_color)));
                } else {
                    col += 1;
                }
            }
        }

        // 1b. Paint visible search match highlights across matched cells.
        for hl in &self.search_highlights {
            if (hl.row as usize) < start_row {
                continue;
            }
            let vis_row = hl.row as usize - start_row;
            let y = origin.y + line_h * vis_row as f32;
            if y + line_h > bounds.bottom() + px(2.0) || hl.end_col <= hl.start_col {
                continue;
            }
            let rect = Bounds::new(
                Point::new(origin.x + cell_w * hl.start_col as f32, y),
                Size::new(cell_w * (hl.end_col - hl.start_col) as f32, line_h),
            );
            let color = if hl.is_current {
                Theme::search_active_bg()
            } else {
                Theme::search_match_bg()
            };
            window.paint_quad(fill(rect, color));
        }

        // 2. Paint text lines with cell-anchored DirectWrite shaping & CJK fallback.
        for (vis_idx, row) in screen.rows_data[start_row..].iter().enumerate() {
            let row_idx = start_row + vis_idx;
            let y = origin.y + line_h * vis_idx as f32;
            if y + line_h > bounds.bottom() + px(2.0) {
                break;
            }

            for segment in build_row_segments(row) {
                let has_underline = segment.runs.iter().any(|r| r.underline);
                if segment.text.chars().all(|c| c == ' ') && !has_underline {
                    continue;
                }
                let runs: Vec<TextRun> = segment
                    .runs
                    .iter()
                    .map(|r| TextRun {
                        len: r.byte_len,
                        font: make_font(self.font_family.clone(), r.bold, r.italic),
                        color: Theme::terminal_fg(r.fg),
                        background_color: None,
                        underline: if r.underline {
                            Some(UnderlineStyle {
                                thickness: px(1.0),
                                color: Some(Theme::terminal_fg(r.fg)),
                                wavy: false,
                            })
                        } else {
                            None
                        },
                        strikethrough: None,
                    })
                    .collect();
                let force_width = if segment.wide { None } else { Some(cell_w) };
                let shaped = window.text_system().shape_line(
                    SharedString::from(segment.text),
                    self.font_size,
                    &runs,
                    force_width,
                );
                let x = origin.x + cell_w * segment.start_col as f32;
                let _ = shaped.paint(Point::new(x, y), line_h, window, cx);
            }

            // 2b. Paint seamless pixel-aligned box-drawing strokes across cell boundaries.
            let cw_f = f32::from(cell_w);
            let lh_f = f32::from(line_h);
            for (col_idx, cell) in row.iter().enumerate() {
                let Some(strokes) = box_drawing_strokes(cell.ch) else {
                    continue;
                };
                let color = Theme::terminal_fg(cell.fg);
                let x0 = f32::from(origin.x) + cw_f * col_idx as f32;
                let y0 = f32::from(y);
                let mid_x = x0 + cw_f * 0.5;
                let mid_y = y0 + lh_f * 0.5;

                let stroke_px = |w: u8| if w >= 2 { 2.0f32 } else { 1.0f32 };
                if strokes.left > 0 && strokes.right > 0 && strokes.left == strokes.right {
                    let th = stroke_px(strokes.left);
                    window.paint_quad(fill(
                        Bounds::new(Point::new(px(x0), px(mid_y - th * 0.5)), Size::new(px(cw_f), px(th))),
                        color,
                    ));
                } else {
                    if strokes.left > 0 {
                        let th = stroke_px(strokes.left);
                        window.paint_quad(fill(
                            Bounds::new(
                                Point::new(px(x0), px(mid_y - th * 0.5)),
                                Size::new(px(cw_f * 0.5 + th * 0.5), px(th)),
                            ),
                            color,
                        ));
                    }
                    if strokes.right > 0 {
                        let th = stroke_px(strokes.right);
                        window.paint_quad(fill(
                            Bounds::new(
                                Point::new(px(mid_x - th * 0.5), px(mid_y - th * 0.5)),
                                Size::new(px(cw_f * 0.5 + th * 0.5), px(th)),
                            ),
                            color,
                        ));
                    }
                }

                if strokes.up > 0 && strokes.down > 0 && strokes.up == strokes.down {
                    let th = stroke_px(strokes.up);
                    window.paint_quad(fill(
                        Bounds::new(Point::new(px(mid_x - th * 0.5), px(y0)), Size::new(px(th), px(lh_f))),
                        color,
                    ));
                } else {
                    if strokes.up > 0 {
                        let th = stroke_px(strokes.up);
                        window.paint_quad(fill(
                            Bounds::new(
                                Point::new(px(mid_x - th * 0.5), px(y0)),
                                Size::new(px(th), px(lh_f * 0.5 + th * 0.5)),
                            ),
                            color,
                        ));
                    }
                    if strokes.down > 0 {
                        let th = stroke_px(strokes.down);
                        window.paint_quad(fill(
                            Bounds::new(
                                Point::new(px(mid_x - th * 0.5), px(mid_y - th * 0.5)),
                                Size::new(px(th), px(lh_f * 0.5 + th * 0.5)),
                            ),
                            color,
                        ));
                    }
                }
            }

            if let Some(link) = &self.hovered_link
                && row_idx >= link.start.1
                && row_idx <= link.end.1
            {
                let start_col = if row_idx == link.start.1 {
                    link.start.0
                } else {
                    0
                };
                let end_col = if row_idx == link.end.1 {
                    link.end.0.min(row.len().saturating_sub(1))
                } else {
                    row.len().saturating_sub(1)
                };
                if end_col >= start_col {
                    let ul_bounds = Bounds::new(
                        Point::new(
                            origin.x + cell_w * start_col as f32,
                            y + line_h - px(2.0),
                        ),
                        Size::new(cell_w * (end_col - start_col + 1) as f32, px(1.5)),
                    );
                    window.paint_quad(fill(ul_bounds, Theme::accent_blue()));
                }
            }
        }

        // 3. Paint cursor.
        if screen.cursor.visible
            && screen.display_offset == 0
            && (screen.cursor.row as usize) >= start_row
        {
            let max_col = screen.cols.saturating_sub(1);
            let max_row = screen.rows.saturating_sub(1);
            let cursor_col = screen.cursor.col.min(max_col);
            let cursor_row = screen.cursor.row.min(max_row).saturating_sub(start_row as u16);
            let cx_px = origin.x + cell_w * cursor_col as f32;
            let cy_px = origin.y + line_h * cursor_row as f32;
            if cy_px + line_h <= bounds.bottom() + px(2.0) {
                if self.is_active {
                    if self.cursor_blink_visible {
                        let cursor_bounds = Bounds::new(
                            Point::new(cx_px, cy_px + px(1.0)),
                            Size::new(px(2.5), line_h - px(2.0)),
                        );
                        window.paint_quad(fill(cursor_bounds, Theme::accent_blue()));
                    }
                } else {
                    let cursor_bounds = Bounds::new(
                        Point::new(cx_px, cy_px + px(1.0)),
                        Size::new(cell_w, line_h - px(2.0)),
                    );
                    window.paint_quad(outline(
                        cursor_bounds,
                        Theme::text_muted(),
                        gpui::BorderStyle::Solid,
                    ));
                }
            }
        }

        // 4. Paint active IME composition overlay right at cursor position.
        if self.is_active
            && (screen.cursor.row as usize) >= start_row
            && let Some(raw_preedit) = &self.ime_preedit
        {
            let preedit: String = raw_preedit
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            if preedit.is_empty() {
                return;
            }
            let max_col = screen.cols.saturating_sub(1);
            let max_row = screen.rows.saturating_sub(1);
            let vis_cursor_row = screen.cursor.row.min(max_row).saturating_sub(start_row as u16);
            let cx_px = origin.x + cell_w * screen.cursor.col.min(max_col) as f32;
            let cy_px = origin.y + line_h * vis_cursor_row as f32;
            let run = TextRun {
                len: preedit.len(),
                font: make_font(self.font_family.clone(), false, false),
                color: Theme::text_primary(),
                background_color: None,
                underline: Some(UnderlineStyle {
                    thickness: px(1.5),
                    color: Some(Theme::accent_blue()),
                    wavy: false,
                }),
                strikethrough: None,
            };
            let shaped = window.text_system().shape_line(
                SharedString::from(preedit),
                self.font_size,
                &[run],
                None,
            );
            let box_bounds = Bounds::new(
                Point::new(cx_px, cy_px),
                Size::new(shaped.width + px(6.0), line_h),
            );
            window.paint_quad(fill(box_bounds, Theme::bg_card_active()));
            let _ = shaped.paint(Point::new(cx_px + px(3.0), cy_px), line_h, window, cx);
        }
    }
}

pub(crate) fn make_font(family: SharedString, bold: bool, italic: bool) -> Font {
    Font {
        family,
        features: gpui::FontFeatures::disable_ligatures(),
        fallbacks: Some(gpui::FontFallbacks::from_fonts(vec![
            "Cascadia Mono".to_string(),
            "Consolas".to_string(),
            Theme::UI_FONT_FAMILY.to_string(),
            "Segoe UI Emoji".to_string(),
        ])),
        weight: if bold {
            FontWeight::BOLD
        } else {
            FontWeight::NORMAL
        },
        style: if italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        },
    }
}
