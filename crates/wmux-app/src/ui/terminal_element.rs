use crate::ui::app_view::WmuxApp;
use crate::ui::theme::Theme;
use gpui::{
    App, Bounds, Element, ElementId, ElementInputHandler, Entity, FocusHandle, Font, FontStyle,
    FontWeight, GlobalElementId, InspectorElementId, IntoElement, LayoutId, Pixels, Point,
    SharedString, Size, Style, TextRun, UnderlineStyle, Window, fill, outline, px,
};
use std::rc::Rc;
use std::sync::Arc;
use wmux_protocol::model::{PaneId, Rgb, TerminalScreen};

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
    selection: Option<GridSelection>,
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
        selection: Option<GridSelection>,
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
            selection,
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
        let cell_width = window
            .text_system()
            .advance(font_id, self.font_size, 'M')
            .map(|s| s.width)
            .unwrap_or_else(|_| px(f32::from(self.font_size) * 0.6));
        let line_height = px((f32::from(self.font_size) * self.line_height_mult).ceil());

        let pad_x = px(8.0);
        let pad_y = px(6.0);
        let usable_w = (bounds.size.width - pad_x * 2.0).max(cell_width * 2.0);
        let usable_h = (bounds.size.height - pad_y * 2.0).max(line_height);
        let cols = (f32::from(usable_w) / f32::from(cell_width).max(1.0))
            .floor()
            .clamp(4.0, 500.0) as u16;
        let rows = (f32::from(usable_h) / f32::from(line_height).max(1.0))
            .floor()
            .clamp(2.0, 200.0) as u16;

        let metrics = TerminalMetrics {
            origin: Point::new(bounds.origin.x + pad_x, bounds.origin.y + pad_y),
            cell_width,
            line_height,
            cols,
            rows,
        };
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

        // 2. Paint text lines with DirectWrite shaping & CJK fallback.
        for (row_idx, row) in screen.rows_data.iter().enumerate() {
            let y = origin.y + line_h * row_idx as f32;
            if y + line_h > bounds.bottom() + px(2.0) {
                break;
            }

            let mut text = String::with_capacity(row.len());
            let mut runs: Vec<TextRun> = Vec::new();
            let mut last_key: Option<(Rgb, bool, bool, bool)> = None;

            for cell in row {
                if cell.flags.wide_spacer {
                    continue;
                }
                let ch = if cell.ch == '\0' { ' ' } else { cell.ch };
                let ch_len = ch.len_utf8();
                text.push(ch);

                let style_key = (
                    cell.fg,
                    cell.flags.bold,
                    cell.flags.italic,
                    cell.flags.underline,
                );
                if last_key == Some(style_key)
                    && let Some(prev_run) = runs.last_mut()
                {
                    prev_run.len += ch_len;
                } else {
                    let font = make_font(
                        self.font_family.clone(),
                        cell.flags.bold,
                        cell.flags.italic,
                    );
                    let underline = if cell.flags.underline {
                        Some(UnderlineStyle {
                            thickness: px(1.0),
                            color: Some(Theme::from_rgb(cell.fg)),
                            wavy: false,
                        })
                    } else {
                        None
                    };
                    runs.push(TextRun {
                        len: ch_len,
                        font,
                        color: Theme::from_rgb(cell.fg),
                        background_color: None,
                        underline,
                        strikethrough: None,
                    });
                    last_key = Some(style_key);
                }
            }

            if text.trim().is_empty() {
                continue;
            }
            let shaped = window.text_system().shape_line(
                SharedString::from(text),
                self.font_size,
                &runs,
                None,
            );
            let _ = shaped.paint(Point::new(origin.x, y), line_h, window, cx);
        }

        // 3. Paint cursor.
        if screen.cursor.visible && screen.display_offset == 0 {
            let cx_px = origin.x + cell_w * screen.cursor.col as f32;
            let cy_px = origin.y + line_h * screen.cursor.row as f32;
            if self.is_active {
                let cursor_bounds = Bounds::new(
                    Point::new(cx_px, cy_px + px(1.0)),
                    Size::new(px(2.5), line_h - px(2.0)),
                );
                window.paint_quad(fill(cursor_bounds, Theme::accent_blue()));
            } else {
                let cursor_bounds = Bounds::new(
                    Point::new(cx_px, cy_px + px(1.0)),
                    Size::new(cell_w, line_h - px(2.0)),
                );
                window.paint_quad(outline(cursor_bounds, Theme::text_muted(), gpui::BorderStyle::Solid));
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
