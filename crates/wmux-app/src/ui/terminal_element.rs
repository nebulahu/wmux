use crate::ui::app_view::WmuxApp;
use crate::ui::terminal_links::DetectedUrl;
use crate::ui::theme::Theme;
use gpui::{
    App, Bounds, Element, ElementId, ElementInputHandler, Entity, FocusHandle, Font, FontStyle,
    FontWeight, GlobalElementId, InspectorElementId, IntoElement, LayoutId, Pixels, Point,
    SharedString, Size, Style, TextRun, UnderlineStyle, Window, fill, outline, px,
};
use std::rc::Rc;
use std::sync::Arc;
use wmux_protocol::model::{PaneId, Rgb, TerminalCell, TerminalScreen};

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
    let fallback_cell_w = (font_size * 0.6).max(1.0);
    let cell_w_f = match (measured_zero_advance, measured_m_advance) {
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
    let cell_width = px(cell_w_f);
    let line_height = px((font_size * line_height_mult).ceil().max(1.0));

    let pad_x = 8.0;
    let pad_y = 6.0;
    let usable_w = (width - pad_x * 2.0).max(cell_w_f * 2.0);
    let usable_h = (height - pad_y * 2.0).max(f32::from(line_height));
    let cols = (usable_w / cell_w_f.max(1.0)).floor().clamp(4.0, 500.0) as u16;
    let rows = (usable_h / f32::from(line_height).max(1.0))
        .floor()
        .clamp(2.0, 200.0) as u16;

    TerminalMetrics {
        origin: Point::new(px(origin_x + pad_x), px(origin_y + pad_y)),
        cell_width,
        line_height,
        cols,
        rows,
    }
}

/// Splits a terminal row into cell-anchored narrow and wide segments so every
/// narrow glyph aligns to `origin.x + col * cell_width` and CJK wide glyphs
/// never shift subsequent columns or the cursor.
pub fn build_row_segments(row: &[TerminalCell]) -> Vec<RowSegment> {
    let mut segments: Vec<RowSegment> = Vec::new();
    let mut current: Option<RowSegment> = None;

    for (col, cell) in row.iter().enumerate() {
        if cell.flags.wide_spacer {
            continue;
        }
        let ch = if cell.ch == '\0' { ' ' } else { cell.ch };
        let ch_len = ch.len_utf8();

        if cell.flags.wide {
            if let Some(seg) = current.take() {
                segments.push(seg);
            }
            segments.push(RowSegment {
                start_col: col,
                wide: true,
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
    hovered_link: Option<DetectedUrl>,
    ime_preedit: Option<String>,
    focus_handle: FocusHandle,
    app_entity: Entity<WmuxApp>,
    on_metrics: Rc<dyn Fn(PaneId, TerminalMetrics)>,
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
            hovered_link,
            ime_preedit,
            focus_handle,
            app_entity,
            on_metrics,
        }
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
        let base_font = make_font(self.font_family.clone(), false, false);
        let font_id = window.text_system().resolve_font(&base_font);
        let measured_m = window
            .text_system()
            .advance(font_id, self.font_size, 'M')
            .ok()
            .map(|s| f32::from(s.width));
        let measured_zero = window
            .text_system()
            .advance(font_id, self.font_size, '0')
            .ok()
            .map(|s| f32::from(s.width));

        let metrics = compute_terminal_metrics(
            f32::from(bounds.origin.x),
            f32::from(bounds.origin.y),
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            f32::from(self.font_size),
            self.line_height_mult,
            measured_m,
            measured_zero,
        );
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
        window.paint_quad(fill(bounds, Theme::bg_canvas()));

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

        // 1. Paint non-default cell backgrounds and active selection highlights.
        for (row_idx, row) in screen.rows_data.iter().enumerate() {
            let y = origin.y + line_h * row_idx as f32;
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

        // 2. Paint text lines with cell-anchored DirectWrite shaping & CJK fallback.
        for (row_idx, row) in screen.rows_data.iter().enumerate() {
            let y = origin.y + line_h * row_idx as f32;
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
                        color: Theme::from_rgb(r.fg),
                        background_color: None,
                        underline: if r.underline {
                            Some(UnderlineStyle {
                                thickness: px(1.0),
                                color: Some(Theme::from_rgb(r.fg)),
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
        if screen.cursor.visible && screen.display_offset == 0 {
            let max_col = screen.cols.saturating_sub(1);
            let cursor_col = screen.cursor.col.min(max_col);
            let cx_px = origin.x + cell_w * cursor_col as f32;
            let cy_px = origin.y + line_h * screen.cursor.row as f32;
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

        // 4. Paint active IME composition overlay right at cursor position.
        if self.is_active
            && let Some(preedit) = &self.ime_preedit
            && !preedit.is_empty()
        {
            let cx_px = origin.x + cell_w * screen.cursor.col as f32;
            let cy_px = origin.y + line_h * screen.cursor.row as f32;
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
                SharedString::from(preedit.clone()),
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

fn make_font(family: SharedString, bold: bool, italic: bool) -> Font {
    Font {
        family,
        features: Default::default(),
        fallbacks: Some(gpui::FontFallbacks::from_fonts(vec![
            "Cascadia Mono".to_string(),
            "Consolas".to_string(),
            "Microsoft YaHei UI".to_string(),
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
