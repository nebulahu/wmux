//! GPUI rendering for the WarpInput composer dock, custom syntax-tinted line element,
//! completion popup, and Ctrl+R reverse search overlay.

use crate::ui::icons::{UiIcon, ui_icon};
use crate::ui::primitives::leaf_cwd_label as short_cwd_label;
use crate::ui::terminal_element::make_font;
use crate::ui::theme::Theme;
use crate::ui::warp_input::editor::{
    CompletionState, ResolvedInputKind, ReverseSearchState, WarpInputGeometry, WarpInputMode,
    WarpInputState, WarpLineGeometry, clamp_char_boundary, line_byte_ranges,
};
use crate::ui::warp_input::syntax::{
    CommandTokenKind, command_token_color, tokenize_command_line,
};
use crate::ui::warp_input::{
    MAX_COMPLETION_VISIBLE_ROWS, MAX_REVERSE_SEARCH_VISIBLE_ROWS, MAX_VISIBLE_LINES,
};
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, Bounds, Context, Element, ElementId, FontWeight, GlobalElementId,
    InspectorElementId, InteractiveElement, IntoElement, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, ScrollDelta, ScrollWheelEvent,
    ShapedLine, SharedString, Size, StatefulInteractiveElement, Style, Styled, TextRun,
    UnderlineStyle, Window, div, fill, px,
};
use std::cell::RefCell;
use std::rc::Rc;
use wmux_protocol::model::PaneId;

// =============================================================================
// GPUI Custom Line Element (Exact Shaping, Syntax Tinting, Selection, Caret, IME)
// =============================================================================

struct WarpInputLineElement {
    line_idx: usize,
    line_byte_start: usize,
    line_byte_end: usize,
    line_text: String,
    is_first_line: bool,
    show_placeholder: bool,
    placeholder_text: &'static str,
    ghost_suffix: Option<String>,
    selection_local: Option<(usize, usize, bool)>,
    cursor_local: Option<usize>,
    ime_preedit: Option<String>,
    is_active: bool,
    cursor_visible: bool,
    font_family: SharedString,
    font_size: Pixels,
    line_height: Pixels,
    geometry: Rc<RefCell<WarpInputGeometry>>,
}

struct PreparedWarpLine {
    shaped: Option<ShapedLine>,
    sel_x: Option<(Pixels, Pixels)>,
    caret_x: Option<Pixels>,
}

impl IntoElement for WarpInputLineElement {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for WarpInputLineElement {
    type RequestLayoutState = ();
    type PrepaintState = PreparedWarpLine;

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
        let preedit = self.ime_preedit.as_deref().unwrap_or("");
        let has_preedit = !preedit.is_empty() && self.cursor_local.is_some();

        // Placeholder state when buffer is completely empty and no IME composition is active
        if self.show_placeholder && !has_preedit {
            let placeholder = self
                .ghost_suffix
                .as_deref()
                .filter(|g| !g.is_empty())
                .unwrap_or(self.placeholder_text);
            let run = TextRun {
                len: placeholder.len(),
                font: make_font(self.font_family.clone(), false, false),
                color: Theme::text_muted(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let shaped = window.text_system().shape_line(
                SharedString::from(placeholder.to_string()),
                self.font_size,
                &[run],
                None,
            );
            let mut geom = self.geometry.borrow_mut();
            geom.lines.push(WarpLineGeometry {
                line_idx: self.line_idx,
                line_byte_start: self.line_byte_start,
                line_byte_end: self.line_byte_end,
                origin_x: f32::from(bounds.origin.x),
                origin_y: f32::from(bounds.origin.y),
                line_height: f32::from(self.line_height),
                byte_x: vec![(0, 0.0)],
            });
            if self.cursor_local.is_some() {
                geom.caret_bounds = Some(Bounds::new(
                    bounds.origin,
                    Size::new(px(2.0), self.line_height),
                ));
            }
            return PreparedWarpLine {
                shaped: Some(shaped),
                sel_x: None,
                caret_x: self.cursor_local.map(|_| px(0.0)),
            };
        }

        // Build display string (splicing inline IME preedit at cursor if active) and syntax-tinted runs.
        let mut display_text = String::with_capacity(self.line_text.len() + preedit.len());
        let mut runs: Vec<TextRun> = Vec::new();
        let token_spans = tokenize_command_line(&self.line_text, self.is_first_line);
        let preedit_insert_byte = if has_preedit {
            self.cursor_local
                .map(|c| clamp_char_boundary(&self.line_text, c))
        } else {
            None
        };
        let mut preedit_emitted = false;

        let push_preedit_run = |display: &mut String, runs: &mut Vec<TextRun>| {
            if preedit.is_empty() {
                return;
            }
            display.push_str(preedit);
            runs.push(TextRun {
                len: preedit.len(),
                font: make_font(self.font_family.clone(), false, false),
                color: Theme::text_primary(),
                background_color: Some(Theme::bg_card_active()),
                underline: Some(UnderlineStyle {
                    thickness: px(1.5),
                    color: Some(Theme::accent_blue()),
                    wavy: false,
                }),
                strikethrough: None,
            });
        };

        for span in &token_spans {
            if let Some(ins) = preedit_insert_byte
                && !preedit_emitted
                && ins >= span.range.start
                && ins <= span.range.end
            {
                if ins > span.range.start {
                    let before = &self.line_text[span.range.start..ins];
                    display_text.push_str(before);
                    runs.push(TextRun {
                        len: before.len(),
                        font: make_font(
                            self.font_family.clone(),
                            span.kind == CommandTokenKind::Command,
                            false,
                        ),
                        color: command_token_color(span.kind),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    });
                }
                push_preedit_run(&mut display_text, &mut runs);
                preedit_emitted = true;
                if ins < span.range.end {
                    let after = &self.line_text[ins..span.range.end];
                    display_text.push_str(after);
                    runs.push(TextRun {
                        len: after.len(),
                        font: make_font(
                            self.font_family.clone(),
                            span.kind == CommandTokenKind::Command,
                            false,
                        ),
                        color: command_token_color(span.kind),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    });
                }
                continue;
            }

            let slice = &self.line_text[span.range.clone()];
            if !slice.is_empty() {
                display_text.push_str(slice);
                runs.push(TextRun {
                    len: slice.len(),
                    font: make_font(
                        self.font_family.clone(),
                        span.kind == CommandTokenKind::Command,
                        false,
                    ),
                    color: command_token_color(span.kind),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                });
            }
        }

        if preedit_insert_byte.is_some() && !preedit_emitted {
            push_preedit_run(&mut display_text, &mut runs);
        }

        if let Some(ghost) = self.ghost_suffix.as_deref()
            && !ghost.is_empty()
            && !has_preedit
        {
            display_text.push_str(ghost);
            runs.push(TextRun {
                len: ghost.len(),
                font: make_font(self.font_family.clone(), false, true),
                color: Theme::text_muted(),
                background_color: None,
                underline: None,
                strikethrough: None,
            });
        }

        let shaped = if display_text.is_empty() {
            None
        } else {
            Some(window.text_system().shape_line(
                SharedString::from(display_text),
                self.font_size,
                &runs,
                None,
            ))
        };

        let map_real_byte_to_display = |real_b: usize| -> usize {
            match preedit_insert_byte {
                Some(ins) if real_b > ins => real_b + preedit.len(),
                _ => real_b,
            }
        };

        let x_for_real_byte = |real_b: usize| -> Pixels {
            match &shaped {
                Some(s) => s.x_for_index(map_real_byte_to_display(real_b)),
                None => px(0.0),
            }
        };

        let mut byte_x = Vec::new();
        for (b, _) in self.line_text.char_indices() {
            byte_x.push((b, f32::from(x_for_real_byte(b))));
        }
        byte_x.push((
            self.line_text.len(),
            f32::from(x_for_real_byte(self.line_text.len())),
        ));

        let caret_x = self.cursor_local.map(|c| {
            let clamped = clamp_char_boundary(&self.line_text, c);
            let disp_b = clamped + if has_preedit { preedit.len() } else { 0 };
            match &shaped {
                Some(s) => s.x_for_index(disp_b),
                None => px(0.0),
            }
        });

        let sel_x = self.selection_local.and_then(|(sb, eb, includes_nl)| {
            let x0 = x_for_real_byte(sb.min(self.line_text.len()));
            let mut x1 = x_for_real_byte(eb.min(self.line_text.len()));
            if includes_nl {
                x1 += px(6.0);
            }
            (x1 > x0).then_some((x0, x1))
        });

        let mut geom = self.geometry.borrow_mut();
        geom.lines.push(WarpLineGeometry {
            line_idx: self.line_idx,
            line_byte_start: self.line_byte_start,
            line_byte_end: self.line_byte_end,
            origin_x: f32::from(bounds.origin.x),
            origin_y: f32::from(bounds.origin.y),
            line_height: f32::from(self.line_height),
            byte_x,
        });
        if let Some(cx_px) = caret_x {
            geom.caret_bounds = Some(Bounds::new(
                Point::new(bounds.origin.x + cx_px, bounds.origin.y),
                Size::new(px(2.0), self.line_height),
            ));
        }

        PreparedWarpLine {
            shaped,
            sel_x,
            caret_x,
        }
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
        if let Some((x0, x1)) = prepaint.sel_x {
            let rect = Bounds::new(
                Point::new(bounds.origin.x + x0, bounds.origin.y),
                Size::new(x1 - x0, self.line_height),
            );
            window.paint_quad(fill(rect, Theme::selection_bg()));
        }

        if let Some(shaped) = &prepaint.shaped {
            let _ = shaped.paint(bounds.origin, self.line_height, window, cx);
        }

        if self.is_active
            && self.cursor_visible
            && let Some(cx_px) = prepaint.caret_x
        {
            let caret_rect = Bounds::new(
                Point::new(bounds.origin.x + cx_px, bounds.origin.y + px(1.0)),
                Size::new(px(2.0), (self.line_height - px(2.0)).max(px(10.0))),
            );
            window.paint_quad(fill(caret_rect, Theme::accent_blue()));
        }
    }
}

// =============================================================================
// Decoupled GPUI Renderer Props & Handlers
// =============================================================================

#[derive(Clone)]
pub struct WarpInputRenderProps {
    pub is_active: bool,
    pub cursor_visible: bool,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub shell_label: String,
    pub continuation_prompt: Option<String>,
    pub font_family: SharedString,
    pub font_size: Pixels,
    pub line_height: Pixels,
}

type VoidHandler<V> = Rc<dyn Fn(&mut V, &mut Window, &mut Context<V>)>;
type MouseDownHandler<V> = Rc<dyn Fn(&mut V, f32, f32, bool, usize, &mut Window, &mut Context<V>)>;
type MouseDragHandler<V> = Rc<dyn Fn(&mut V, f32, f32, &mut Window, &mut Context<V>)>;
type ScrollHandler<V> = Rc<dyn Fn(&mut V, isize, &mut Window, &mut Context<V>)>;
type IndexHandler<V> = Rc<dyn Fn(&mut V, usize, &mut Window, &mut Context<V>)>;

pub struct WarpInputHandlers<V: 'static> {
    pub on_focus: VoidHandler<V>,
    pub on_mouse_down: MouseDownHandler<V>,
    pub on_mouse_drag: MouseDragHandler<V>,
    pub on_mouse_up: VoidHandler<V>,
    pub on_scroll: ScrollHandler<V>,
    pub on_submit: VoidHandler<V>,
    pub on_accept_completion: IndexHandler<V>,
    pub on_accept_reverse_search: IndexHandler<V>,
    pub on_toggle_raw_pty: VoidHandler<V>,
    pub on_cancel_continuation: VoidHandler<V>,
    pub on_cycle_mode: VoidHandler<V>,
    pub on_remove_attachment: IndexHandler<V>,
}

/// Renders the complete Warp-style Command Input Dock (metadata header + syntax-tinted multi-line
/// editor card + floating `Tab` completion menu + floating `Ctrl+R` reverse search overlay).
pub fn render_warp_input_dock<V: 'static>(
    pane_id: PaneId,
    state: &WarpInputState,
    props: WarpInputRenderProps,
    handlers: WarpInputHandlers<V>,
    cx: &mut Context<V>,
) -> AnyElement {
    // Clear previous frame geometry before visible line elements populate fresh positions in prepaint.
    {
        let mut geom = state.geometry.borrow_mut();
        geom.lines.clear();
        geom.caret_bounds = None;
    }

    let line_ranges = line_byte_ranges(&state.text);
    let total_lines = line_ranges.len();
    let visible_lines = total_lines.clamp(1, MAX_VISIBLE_LINES);
    let scroll_top = state
        .scroll_top_line
        .min(total_lines.saturating_sub(MAX_VISIBLE_LINES));
    let visible_end = (scroll_top + MAX_VISIBLE_LINES).min(total_lines);
    let sel_range = state.selection_range();
    let (cursor_line, _) = state.cursor_line_col();
    let line_h_f32 = f32::from(props.line_height).max(16.0);
    let editor_body_h = visible_lines as f32 * line_h_f32 + 4.0;
    let cwd_short = short_cwd_label(props.cwd.as_deref());
    let has_text = !state.text.trim().is_empty();
    let resolved_kind = state.resolve_input_kind();
    let is_ai_route = matches!(resolved_kind, ResolvedInputKind::Agent | ResolvedInputKind::Nl2Cmd);
    let placeholder_text = match state.mode {
        WarpInputMode::Agent => "输入 AI 任务、/plan 规划、@ 引用文件/块… (Ctrl+I 切回 Auto)",
        WarpInputMode::Shell => "输入 Shell 命令… (Enter 执行 · Tab 补全 · Ctrl+I 切 Agent)",
        WarpInputMode::Auto => "输入命令、# 生成命令、@ 引用上下文，或直接问 AI… (Ctrl+I 切 Agent)",
    };
    let ghost_suffix_opt = state.ghost_suffix().map(str::to_string);

    let mut line_rows = Vec::with_capacity(visible_end.saturating_sub(scroll_top));
    for (line_idx, range) in line_ranges
        .iter()
        .enumerate()
        .take(visible_end)
        .skip(scroll_top)
    {
        let line_text = &state.text[range.clone()];
        let cursor_local = if line_idx == cursor_line && !state.reverse_search.open {
            Some(state.cursor.saturating_sub(range.start))
        } else {
            None
        };
        let selection_local = sel_range.as_ref().and_then(|sel| {
            if sel.end < range.start || sel.start > range.end {
                return None;
            }
            let sb = sel.start.saturating_sub(range.start).min(line_text.len());
            let eb = sel.end.saturating_sub(range.start).min(line_text.len());
            let includes_nl = sel.end > range.end;
            if eb > sb || includes_nl {
                Some((sb, eb, includes_nl))
            } else {
                None
            }
        });

        let line_el = WarpInputLineElement {
            line_idx,
            line_byte_start: range.start,
            line_byte_end: range.end,
            line_text: line_text.to_string(),
            is_first_line: line_idx == 0,
            show_placeholder: total_lines == 1 && state.text.is_empty(),
            placeholder_text,
            ghost_suffix: if line_idx == 0 && total_lines == 1 {
                ghost_suffix_opt.clone()
            } else {
                None
            },
            selection_local,
            cursor_local,
            ime_preedit: if cursor_local.is_some() {
                state.ime_preedit.clone()
            } else {
                None
            },
            is_active: props.is_active && !state.reverse_search.open,
            cursor_visible: props.cursor_visible,
            font_family: props.font_family.clone(),
            font_size: props.font_size,
            line_height: props.line_height,
            geometry: state.geometry.clone(),
        };

        let chevron = if line_idx == 0 {
            match resolved_kind {
                ResolvedInputKind::Agent => "✦",
                ResolvedInputKind::Nl2Cmd => "#",
                ResolvedInputKind::Shell => "❯",
            }
        } else {
            "·"
        };
        let chevron_color = if line_idx == 0 {
            match resolved_kind {
                ResolvedInputKind::Agent => Theme::status_running(),
                ResolvedInputKind::Nl2Cmd => Theme::status_waiting(),
                ResolvedInputKind::Shell if props.is_active => Theme::accent_blue(),
                ResolvedInputKind::Shell => Theme::text_muted(),
            }
        } else {
            Theme::text_muted()
        };

        line_rows.push(
            div()
                .w_full()
                .h(props.line_height)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .w(px(14.0))
                        .flex_shrink_0()
                        .text_center()
                        .font_family(props.font_family.clone())
                        .text_size(props.font_size)
                        .font_weight(FontWeight::BOLD)
                        .text_color(chevron_color)
                        .child(chevron),
                )
                .child(div().flex_1().min_w_0().child(line_el)),
        );
    }

    let on_focus_dock = handlers.on_focus.clone();
    let on_mouse_down = handlers.on_mouse_down.clone();
    let on_mouse_drag = handlers.on_mouse_drag.clone();
    let on_mouse_up = handlers.on_mouse_up.clone();
    let on_scroll = handlers.on_scroll.clone();
    let on_submit = handlers.on_submit.clone();
    let on_toggle_raw = handlers.on_toggle_raw_pty.clone();
    let on_cycle_mode = handlers.on_cycle_mode.clone();
    let on_remove_attachment = handlers.on_remove_attachment.clone();

    let completion_overlay = state.completion.open.then(|| {
        render_completion_popup(
            pane_id,
            &state.completion,
            props.font_family.clone(),
            handlers.on_accept_completion.clone(),
            cx,
        )
    });

    let reverse_search_overlay = state.reverse_search.open.then(|| {
        render_reverse_search_overlay(
            pane_id,
            &state.reverse_search,
            state.ime_preedit.as_deref(),
            props.cursor_visible,
            props.font_family.clone(),
            handlers.on_accept_reverse_search.clone(),
            cx,
        )
    });

    let header_row = div()
        .w_full()
        .px(px(14.0))
        .py(px(7.0))
        .border_b_1()
        .border_color(Theme::border_subtle())
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .text_xs()
        .child(
            div()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .overflow_hidden()
                .child(
                    div()
                        .id(SharedString::from(format!("warp-mode-pill-{pane_id}")))
                        .flex_shrink_0()
                        .cursor_pointer()
                        .px(px(8.0))
                        .py(px(2.5))
                        .rounded(px(6.0))
                        .bg(if resolved_kind == ResolvedInputKind::Agent {
                            Theme::accent_tint()
                        } else if resolved_kind == ResolvedInputKind::Nl2Cmd {
                            Theme::status_waiting_tint()
                        } else if is_ai_route {
                            Theme::bg_card_active()
                        } else {
                            Theme::bg_input()
                        })
                        .border_1()
                        .border_color(if resolved_kind == ResolvedInputKind::Agent {
                            Theme::status_running()
                        } else if resolved_kind == ResolvedInputKind::Nl2Cmd {
                            Theme::status_waiting()
                        } else {
                            Theme::border_strong()
                        })
                        .font_family(Theme::UI_FONT_FAMILY)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if resolved_kind == ResolvedInputKind::Agent {
                            Theme::status_running()
                        } else if resolved_kind == ResolvedInputKind::Nl2Cmd {
                            Theme::status_waiting()
                        } else {
                            Theme::text_primary()
                        })
                        .child(match (state.mode, resolved_kind) {
                            (WarpInputMode::Auto, ResolvedInputKind::Agent) => "✦ Auto · AI",
                            (WarpInputMode::Auto, ResolvedInputKind::Nl2Cmd) => "⌘ Auto · 生成命令",
                            _ => state.mode.label(),
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            on_cycle_mode(this, window, cx);
                        })),
                )
                .when_some(cwd_short, |row, dir| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .text_color(Theme::text_secondary())
                            .font_weight(FontWeight::MEDIUM)
                            .child(dir),
                    )
                })
                .when_some(props.git_branch.clone(), |row, br| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .px(px(7.0))
                            .py(px(1.5))
                            .rounded(px(5.0))
                            .bg(Theme::status_completed_tint())
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .text_color(Theme::status_completed())
                            .font_weight(FontWeight::MEDIUM)
                            .child(ui_icon(UiIcon::GitBranch, 11.0, Theme::status_completed()))
                            .child(br),
                    )
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(Theme::text_muted())
                        .child(props.shell_label),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .font_family(Theme::UI_FONT_FAMILY)
                .child(crate::ui::primitives::kbd_chip(
                    "Ctrl+I",
                    props.font_family.clone(),
                ))
                .child(
                    div()
                        .id(SharedString::from(format!("warp-raw-pty-{pane_id}")))
                        .cursor_pointer()
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(5.0))
                        .hover(|s| {
                            s.bg(Theme::bg_card_hover())
                                .text_color(Theme::text_primary())
                        })
                        .text_color(Theme::text_muted())
                        .child("PTY")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            on_toggle_raw(this, window, cx);
                        })),
                ),
        );

    let editor_body = div()
        .w_full()
        .px(px(14.0))
        .py(px(10.0))
        .flex()
        .flex_row()
        .items_end()
        .gap(px(10.0))
        .child(
            div()
                .id(SharedString::from(format!("warp-editor-lines-{pane_id}")))
                .flex_1()
                .min_w_0()
                .h(px(editor_body_h))
                .overflow_hidden()
                .cursor_text()
                .flex()
                .flex_col()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        on_mouse_down(
                            this,
                            f32::from(ev.position.x),
                            f32::from(ev.position.y),
                            ev.modifiers.shift,
                            ev.click_count,
                            window,
                            cx,
                        );
                    }),
                )
                .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, window, cx| {
                    if ev.pressed_button == Some(MouseButton::Left) {
                        on_mouse_drag(
                            this,
                            f32::from(ev.position.x),
                            f32::from(ev.position.y),
                            window,
                            cx,
                        );
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseUpEvent, window, cx| {
                        on_mouse_up(this, window, cx);
                    }),
                )
                .on_scroll_wheel(cx.listener(move |this, ev: &ScrollWheelEvent, window, cx| {
                    let dy = match ev.delta {
                        ScrollDelta::Lines(p) => p.y,
                        ScrollDelta::Pixels(p) => f32::from(p.y) / line_h_f32,
                    };
                    if dy.abs() > 0.05 {
                        cx.stop_propagation();
                        let step = if dy > 0.0 { -1 } else { 1 };
                        on_scroll(this, step, window, cx);
                    }
                }))
                .children(line_rows),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .font_family(Theme::UI_FONT_FAMILY)
                .text_xs()
                .when(total_lines > 1, |row| {
                    row.child(
                        div()
                            .px(px(5.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(Theme::bg_sidebar())
                            .text_color(Theme::text_muted())
                            .child(format!("{total_lines} 行")),
                    )
                })
                .child(
                    div()
                        .id(SharedString::from(format!("warp-submit-{pane_id}")))
                        .cursor_pointer()
                        .px(px(12.0))
                        .py(px(5.0))
                        .rounded(px(8.0))
                        .bg(if has_text {
                            match resolved_kind {
                                ResolvedInputKind::Agent => Theme::status_running(),
                                ResolvedInputKind::Nl2Cmd => Theme::status_waiting(),
                                ResolvedInputKind::Shell => Theme::accent_blue(),
                            }
                        } else {
                            Theme::bg_input()
                        })
                        .text_color(if has_text {
                            Theme::bg_canvas()
                        } else {
                            Theme::text_muted()
                        })
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(match resolved_kind {
                            ResolvedInputKind::Agent => "✦ 提问",
                            ResolvedInputKind::Nl2Cmd => "⌘ 生成",
                            ResolvedInputKind::Shell => "↵ 运行",
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            on_submit(this, window, cx);
                        })),
                ),
        );

    let on_cancel_continuation = handlers.on_cancel_continuation;
    let continuation_banner = props.continuation_prompt.map(|preview| {
        let clipped: String = preview.chars().take(90).collect();
        let suffix = if preview.chars().count() > 90 { "…" } else { "" };
        div()
            .w_full()
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .bg(Theme::bg_card())
            .border_1()
            .border_color(Theme::status_waiting())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .font_family(Theme::UI_FONT_FAMILY)
            .text_xs()
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::status_waiting())
                            .child("⚠ 终端正处于多行续行等待 (>> ) — 后续输入会拼接到上一条未闭合命令"),
                    )
                    .child(
                        div()
                            .font_family(props.font_family.clone())
                            .text_color(Theme::text_muted())
                            .whitespace_nowrap()
                            .child(format!("{clipped}{suffix}")),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("warp-cancel-cont-{pane_id}")))
                    .flex_shrink_0()
                    .cursor_pointer()
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(5.0))
                    .bg(Theme::status_waiting())
                    .text_color(Theme::bg_canvas())
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("✕ 取消续行 (Ctrl+C)")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        on_cancel_continuation(this, window, cx);
                    })),
            )
    });
    let attachments_bar = (!state.attachments.is_empty()).then(|| {
        div()
            .w_full()
            .px(px(10.0))
            .py(px(4.0))
            .bg(Theme::bg_sidebar())
            .border_b_1()
            .border_color(Theme::border_subtle())
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px(5.0))
            .font_family(Theme::UI_FONT_FAMILY)
            .text_xs()
            .children(state.attachments.iter().enumerate().map(|(idx, att)| {
                let on_rm = on_remove_attachment.clone();
                div()
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(5.0))
                    .bg(Theme::accent_tint())
                    .border_1()
                    .border_color(Theme::accent_blue())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .child(div().text_color(Theme::accent_blue()).child(att.badge_label()))
                    .child(
                        div()
                            .id(SharedString::from(format!("warp-att-rm-{pane_id}-{idx}")))
                            .cursor_pointer()
                            .text_color(Theme::text_muted())
                            .hover(|s| s.text_color(Theme::status_error()))
                            .child("×")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                on_rm(this, idx, window, cx);
                            })),
                    )
            }))
    });
    let nl2cmd_banner = state.nl2cmd_note.clone().map(|note| {
        div()
            .w_full()
            .px(px(10.0))
            .py(px(4.0))
            .bg(Theme::bg_titlebar())
            .border_t_1()
            .border_color(Theme::border_subtle())
            .font_family(Theme::UI_FONT_FAMILY)
            .text_xs()
            .text_color(if state.nl2cmd_busy {
                Theme::status_waiting()
            } else {
                Theme::accent_blue()
            })
            .child(note)
    });
    let submit_warning_banner = state.submit_warning.clone().map(|warn| {
        div()
            .w_full()
            .px(px(10.0))
            .py(px(5.0))
            .bg(Theme::bg_titlebar())
            .border_t_1()
            .border_color(Theme::status_waiting())
            .font_family(Theme::UI_FONT_FAMILY)
            .text_xs()
            .text_color(Theme::status_waiting())
            .child(format!("⚠ {warn}"))
    });

    div()
        .id(SharedString::from(format!("warp-input-dock-{pane_id}")))
        .w_full()
        .flex_shrink_0()
        .px(px(16.0))
        .pb(px(14.0))
        .pt(px(6.0))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                on_focus_dock(this, window, cx);
            }),
        )
        .when_some(reverse_search_overlay, |dock, panel| dock.child(panel))
        .when_some(completion_overlay, |dock, popup| dock.child(popup))
        .when_some(continuation_banner, |dock, banner| dock.child(banner))
        .child(
            div()
                .w_full()
                .rounded(px(16.0))
                .border_1()
                .border_color(if state.submit_warning.is_some() {
                    Theme::status_waiting()
                } else if resolved_kind == ResolvedInputKind::Agent && props.is_active {
                    Theme::status_running()
                } else if resolved_kind == ResolvedInputKind::Nl2Cmd && props.is_active {
                    Theme::status_waiting()
                } else if props.is_active {
                    Theme::border_focus()
                } else {
                    Theme::border_strong()
                })
                .bg(Theme::bg_surface_elevated())
                .shadow(Theme::shadow_floating())
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(header_row)
                .when_some(attachments_bar, |card, bar| card.child(bar))
                .child(editor_body)
                .when_some(nl2cmd_banner, |card, banner| card.child(banner))
                .when_some(submit_warning_banner, |card, banner| card.child(banner)),
        )
        .into_any_element()
}

fn render_completion_popup<V: 'static>(
    pane_id: PaneId,
    completion: &CompletionState,
    font_family: SharedString,
    on_accept: IndexHandler<V>,
    cx: &mut Context<V>,
) -> AnyElement {
    let total = completion.items.len();
    let window_start = completion
        .selected
        .saturating_sub(MAX_COMPLETION_VISIBLE_ROWS.saturating_sub(1));
    let window_end = (window_start + MAX_COMPLETION_VISIBLE_ROWS).min(total);

    let mut rows = Vec::with_capacity(window_end.saturating_sub(window_start));
    for (idx, item) in completion
        .items
        .iter()
        .enumerate()
        .take(window_end)
        .skip(window_start)
    {
        let selected = idx == completion.selected;
        let on_accept_row = on_accept.clone();
        let detail_text = item
            .detail
            .clone()
            .unwrap_or_else(|| item.kind.badge().to_string());

        rows.push(
            div()
                .id(SharedString::from(format!("warp-comp-{pane_id}-{idx}")))
                .w_full()
                .px(px(10.0))
                .py(px(4.0))
                .cursor_pointer()
                .bg(if selected {
                    Theme::bg_card_active()
                } else {
                    Theme::bg_modal()
                })
                .hover(|s| s.bg(Theme::bg_card_hover()))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        on_accept_row(this, idx, window, cx);
                    }),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .overflow_hidden()
                        .child(div().text_xs().child(item.kind.icon()))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .font_family(font_family.clone())
                                .text_xs()
                                .font_weight(if selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if selected {
                                    Theme::accent_blue()
                                } else {
                                    Theme::text_primary()
                                })
                                .child(item.label.clone()),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(Theme::UI_FONT_FAMILY)
                        .text_xs()
                        .text_color(Theme::text_muted())
                        .child(detail_text),
                ),
        );
    }

    div()
        .w_full()
        .rounded(px(8.0))
        .border_1()
        .border_color(Theme::border_subtle())
        .bg(Theme::bg_modal())
        .shadow_md()
        .overflow_hidden()
        .flex()
        .flex_col()
        .children(rows)
        .child(
            div()
                .w_full()
                .px(px(10.0))
                .py(px(3.0))
                .border_t_1()
                .border_color(Theme::border_subtle())
                .bg(Theme::bg_sidebar())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .font_family(Theme::UI_FONT_FAMILY)
                .text_xs()
                .text_color(Theme::text_muted())
                .child(format!("补全候选 ({}/{total})", completion.selected + 1))
                .child("↑↓/Tab 切换 · Enter 补全 · Esc 关闭"),
        )
        .into_any_element()
}

fn render_reverse_search_overlay<V: 'static>(
    pane_id: PaneId,
    search: &ReverseSearchState,
    preedit: Option<&str>,
    cursor_visible: bool,
    font_family: SharedString,
    on_accept: IndexHandler<V>,
    cx: &mut Context<V>,
) -> AnyElement {
    let total = search.matches.len();
    let count_label = if total == 0 {
        "无匹配".to_string()
    } else {
        format!("{}/{total}", search.selected + 1)
    };
    let window_start = search
        .selected
        .saturating_sub(MAX_REVERSE_SEARCH_VISIBLE_ROWS.saturating_sub(1));
    let window_end = (window_start + MAX_REVERSE_SEARCH_VISIBLE_ROWS).min(total);

    let mut match_rows = Vec::new();
    for (idx, m) in search
        .matches
        .iter()
        .enumerate()
        .take(window_end)
        .skip(window_start)
    {
        let selected = idx == search.selected;
        let on_accept_row = on_accept.clone();
        let display_cmd = m.command.replace('\n', " ↵ ");

        match_rows.push(
            div()
                .id(SharedString::from(format!("warp-rsearch-{pane_id}-{idx}")))
                .w_full()
                .px(px(10.0))
                .py(px(4.0))
                .cursor_pointer()
                .bg(if selected {
                    Theme::bg_card_active()
                } else {
                    Theme::bg_modal()
                })
                .hover(|s| s.bg(Theme::bg_card_hover()))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        on_accept_row(this, idx, window, cx);
                    }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(if selected {
                            Theme::accent_blue()
                        } else {
                            Theme::text_muted()
                        })
                        .child(if selected { "▸" } else { " " }),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .font_family(font_family.clone())
                        .text_xs()
                        .text_color(if selected {
                            Theme::text_primary()
                        } else {
                            Theme::text_secondary()
                        })
                        .child(display_cmd),
                ),
        );
    }

    let query_display = format!("{}{}", search.query, preedit.unwrap_or(""));

    div()
        .w_full()
        .rounded(px(8.0))
        .border_1()
        .border_color(Theme::border_focus())
        .bg(Theme::bg_modal())
        .shadow_md()
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
                .px(px(10.0))
                .py(px(5.0))
                .bg(Theme::bg_sidebar())
                .border_b_1()
                .border_color(Theme::border_subtle())
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .text_xs()
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(Theme::UI_FONT_FAMILY)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Theme::accent_blue())
                        .child("⌕ Ctrl+R 历史搜索"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(Theme::bg_canvas())
                        .border_1()
                        .border_color(Theme::border_focus())
                        .flex()
                        .flex_row()
                        .items_center()
                        .font_family(font_family.clone())
                        .text_color(if query_display.is_empty() {
                            Theme::text_muted()
                        } else {
                            Theme::text_primary()
                        })
                        .child(if query_display.is_empty() {
                            "输入关键字过滤历史命令…".to_string()
                        } else {
                            query_display
                        })
                        .when(cursor_visible, |box_el| {
                            box_el.child(
                                div()
                                    .w(px(1.5))
                                    .h(px(12.0))
                                    .ml(px(1.0))
                                    .bg(Theme::accent_blue()),
                            )
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(Theme::UI_FONT_FAMILY)
                        .text_color(Theme::text_muted())
                        .child(count_label),
                ),
        )
        .children(match_rows)
        .child(
            div()
                .w_full()
                .px(px(10.0))
                .py(px(3.0))
                .border_t_1()
                .border_color(Theme::border_subtle())
                .bg(Theme::bg_sidebar())
                .font_family(Theme::UI_FONT_FAMILY)
                .text_xs()
                .text_color(Theme::text_muted())
                .child("↑↓ / Ctrl+R 切换 · Enter 填入编辑器 · Esc 取消"),
        )
        .into_any_element()
}
