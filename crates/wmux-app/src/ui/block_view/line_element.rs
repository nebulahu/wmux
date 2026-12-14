//! Custom GPUI element shaping & painting terminal `BlockLine` spans with exact selection geometry.

use crate::ui::block_state::BlockLineGeometry;
use crate::ui::terminal_element::make_font;
use crate::ui::theme::Theme;
use gpui::{
    App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, IntoElement, LayoutId,
    Pixels, Point, ShapedLine, SharedString, Size, Style, TextRun, UnderlineStyle, Window, fill,
    px,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use wmux_protocol::model::{BlockId, BlockLine, Rgb};

pub(super) struct BlockLineElement {
    pub(super) block_id: BlockId,
    pub(super) line_idx: usize,
    pub(super) line: BlockLine,
    pub(super) font_family: SharedString,
    pub(super) font_size: Pixels,
    pub(super) line_height: Pixels,
    pub(super) selection_chars: Option<(usize, usize)>,
    pub(super) geometries: Rc<RefCell<HashMap<(BlockId, usize), BlockLineGeometry>>>,
}

pub(super) struct PreparedBlockLine {
    shaped: ShapedLine,
    char_byte_offsets: Vec<usize>,
}

impl IntoElement for BlockLineElement {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for BlockLineElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<PreparedBlockLine>;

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
        let mut style = Style::default();
        style.size.width = gpui::relative(1.0).into();
        style.size.height = self.line_height.into();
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
        if self.line.spans.is_empty() {
            self.geometries.borrow_mut().insert(
                (self.block_id, self.line_idx),
                BlockLineGeometry {
                    origin_x: f32::from(bounds.origin.x),
                    char_x: vec![0.0],
                },
            );
            return None;
        }
        let default_bg = Rgb::new(15, 18, 25);
        let mut full_text = String::new();
        let mut runs = Vec::with_capacity(self.line.spans.len());
        for span in &self.line.spans {
            if span.text.is_empty() {
                continue;
            }
            let fg_color = if span.flags.dim {
                Theme::text_muted()
            } else {
                Theme::terminal_fg(span.fg)
            };
            let bg_color = if span.bg != default_bg {
                Some(Theme::from_rgb(span.bg))
            } else {
                None
            };
            full_text.push_str(&span.text);
            runs.push(TextRun {
                len: span.text.len(),
                font: make_font(
                    self.font_family.clone(),
                    span.flags.bold,
                    span.flags.italic,
                ),
                color: fg_color,
                background_color: bg_color,
                underline: if span.flags.underline {
                    Some(UnderlineStyle {
                        thickness: px(1.0),
                        color: Some(fg_color),
                        wavy: false,
                    })
                } else {
                    None
                },
                strikethrough: None,
            });
        }
        if full_text.is_empty() {
            return None;
        }
        let mut char_byte_offsets: Vec<usize> =
            full_text.char_indices().map(|(idx, _)| idx).collect();
        char_byte_offsets.push(full_text.len());
        let shaped = window.text_system().shape_line(
            SharedString::from(full_text),
            self.font_size,
            &runs,
            None,
        );
        let char_x: Vec<f32> = char_byte_offsets
            .iter()
            .map(|&b_idx| f32::from(shaped.x_for_index(b_idx)))
            .collect();
        self.geometries.borrow_mut().insert(
            (self.block_id, self.line_idx),
            BlockLineGeometry {
                origin_x: f32::from(bounds.origin.x),
                char_x,
            },
        );
        Some(PreparedBlockLine {
            shaped,
            char_byte_offsets,
        })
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
        let Some(prepared) = prepaint.as_ref() else {
            return;
        };
        if let Some((sc, ec)) = self.selection_chars
            && ec > sc
        {
            let max_idx = prepared.char_byte_offsets.len().saturating_sub(1);
            let b0 = prepared.char_byte_offsets[sc.min(max_idx)];
            let b1 = prepared.char_byte_offsets[ec.min(max_idx)];
            let x0 = prepared.shaped.x_for_index(b0);
            let x1 = prepared.shaped.x_for_index(b1);
            if x1 > x0 {
                let rect = Bounds::new(
                    Point::new(bounds.origin.x + x0, bounds.origin.y),
                    Size::new(x1 - x0, self.line_height),
                );
                window.paint_quad(fill(rect, Theme::selection_bg()));
            }
        }
        let _ = prepared
            .shaped
            .paint(bounds.origin, self.line_height, window, cx);
    }
}
