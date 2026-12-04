use crate::ai::detect_terminal_error;
use crate::ui::ai_panel::render_pane_error_banner;
use crate::ui::app_view::{ActiveSplitDrag, PaneContextMenu, WmuxApp};
use crate::ui::search_bar::render_pane_search_bar;
use crate::ui::terminal_element::{GridSelection, TerminalCanvas, TerminalMetrics};
use crate::ui::terminal_links::{extract_first_url_from_text, find_url_at_cell};
use crate::ui::theme::Theme;
use crate::ui::win32_window;
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, Context, CursorStyle, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, ScrollDelta, ScrollWheelEvent, SharedString, StatefulInteractiveElement, Styled,
    div, px, relative,
};
use std::rc::Rc;
use wmux_protocol::ipc::ClientRequest;
use wmux_protocol::layout::{SplitAxis, SplitBranch, SplitNode};
use wmux_protocol::model::{PaneId, PaneLifecycle, TabId};

impl WmuxApp {
    pub(crate) fn render_split_node(
        &self,
        tab_id: TabId,
        active_pane: PaneId,
        node: &SplitNode,
        path: Vec<SplitBranch>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match node {
            SplitNode::Leaf { pane_id } => {
                self.render_pane_leaf(tab_id, *pane_id, *pane_id == active_pane, cx)
                    .into_any_element()
            }
            SplitNode::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let first_pct = (*ratio * 100.0).clamp(10.0, 90.0);
                let second_pct = 100.0 - first_pct;

                let mut p1 = path.clone();
                p1.push(SplitBranch::First);
                let mut p2 = path.clone();
                p2.push(SplitBranch::Second);

                let first_el = self.render_split_node(tab_id, active_pane, first, p1, cx);
                let second_el = self.render_split_node(tab_id, active_pane, second, p2, cx);

                let axis_copy = *axis;
                let ratio_copy = *ratio;
                let divider_path = path.clone();

                let divider = match axis_copy {
                    SplitAxis::Horizontal => div()
                        .id(SharedString::from(format!("div-{tab_id}-{:?}", path)))
                        .w(px(4.0))
                        .h_full()
                        .bg(Theme::border_subtle())
                        .hover(|s| s.bg(Theme::accent_blue()))
                        .cursor(CursorStyle::ResizeLeftRight)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, window, _| {
                                let span = f32::from(window.viewport_size().width)
                                    - if this.sidebar_visible { 248.0 } else { 0.0 };
                                this.active_drag = Some(ActiveSplitDrag {
                                    tab_id,
                                    path: divider_path.clone(),
                                    axis: axis_copy,
                                    start_mouse: ev.position,
                                    start_ratio: ratio_copy,
                                    container_span: span.max(200.0),
                                });
                            }),
                        ),
                    SplitAxis::Vertical => div()
                        .id(SharedString::from(format!("div-{tab_id}-{:?}", path)))
                        .h(px(4.0))
                        .w_full()
                        .bg(Theme::border_subtle())
                        .hover(|s| s.bg(Theme::accent_blue()))
                        .cursor(CursorStyle::ResizeUpDown)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, window, _| {
                                let span = f32::from(window.viewport_size().height) - 38.0;
                                this.active_drag = Some(ActiveSplitDrag {
                                    tab_id,
                                    path: divider_path.clone(),
                                    axis: axis_copy,
                                    start_mouse: ev.position,
                                    start_ratio: ratio_copy,
                                    container_span: span.max(200.0),
                                });
                            }),
                        ),
                };

                match axis_copy {
                    SplitAxis::Horizontal => div()
                        .size_full()
                        .flex()
                        .flex_row()
                        .child(
                            div()
                                .h_full()
                                .w(relative(first_pct / 100.0))
                                .overflow_hidden()
                                .child(first_el),
                        )
                        .child(divider)
                        .child(
                            div()
                                .h_full()
                                .w(relative(second_pct / 100.0))
                                .overflow_hidden()
                                .child(second_el),
                        )
                        .into_any_element(),
                    SplitAxis::Vertical => div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .w_full()
                                .h(relative(first_pct / 100.0))
                                .overflow_hidden()
                                .child(first_el),
                        )
                        .child(divider)
                        .child(
                            div()
                                .w_full()
                                .h(relative(second_pct / 100.0))
                                .overflow_hidden()
                                .child(second_el),
                        )
                        .into_any_element(),
                }
            }
        }
    }

    pub(crate) fn render_pane_leaf(
        &self,
        tab_id: TabId,
        pane_id: PaneId,
        is_active: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let info = self.pane_info(pane_id);
        let title = info
            .map(|p| p.title.clone())
            .unwrap_or_else(|| "Terminal".to_string());
        let lifecycle_tag = info.and_then(|p| match p.lifecycle {
            PaneLifecycle::Dormant => Some("Dormant"),
            PaneLifecycle::Exited { .. } => Some("Exited"),
            PaneLifecycle::Running => None,
        });
        let screen = self.screens.get(&pane_id).cloned();
        let agent_status = info.map(|p| p.agent_status).unwrap_or_default();
        let pane_cwd = info.and_then(|p| p.cwd.clone());
        let hovered_for_pane = self
            .hovered_link
            .as_ref()
            .filter(|(pid, _)| *pid == pane_id)
            .map(|(_, link)| link.clone());
        let detected_err = screen
            .as_ref()
            .and_then(|scr| detect_terminal_error(&scr.rows_data, agent_status));

        // Compute floating selection toolbar info when a non-empty selection has finished dragging.
        let selection_toolbar = if self.selecting_pane.is_none()
            && let Some(sel) = self.selection
            && sel.pane_id == pane_id
            && sel.start != sel.end
            && let Some(selected_text) = self.extract_selected_text()
        {
            let ((sc, sr), (_, er)) = sel.normalized();
            let metrics_opt = self.metrics.borrow().get(&pane_id).copied();
            let (left_px, top_px) = if let Some(m) = metrics_opt {
                let cell_w = f32::from(m.cell_width).max(6.0);
                let line_h = f32::from(m.line_height).max(14.0);
                let max_x = (m.cols as f32 * cell_w - 210.0).max(8.0);
                let x = (8.0 + sc as f32 * cell_w).clamp(8.0, max_x);
                let y = if sr >= 2 {
                    (6.0 + sr as f32 * line_h - 32.0).max(4.0)
                } else {
                    6.0 + (er + 1) as f32 * line_h + 4.0
                };
                (px(x), px(y))
            } else {
                (px(16.0), px(12.0))
            };
            let url_in_sel = extract_first_url_from_text(&selected_text);
            Some((left_px, top_px, selected_text, url_in_sel))
        } else {
            None
        };

        let metrics_map = Rc::clone(&self.metrics);
        let sizes_map = Rc::clone(&self.last_sent_sizes);
        let req_tx_bridge = self.bridge.clone_sender();
        let on_metrics: Rc<dyn Fn(PaneId, TerminalMetrics)> = Rc::new(move |pid, m| {
            metrics_map.borrow_mut().insert(pid, m);
            let mut sizes = sizes_map.borrow_mut();
            if sizes.get(&pid).copied() != Some((m.cols, m.rows)) {
                sizes.insert(pid, (m.cols, m.rows));
                let _ = req_tx_bridge.send(ClientRequest::ResizePane {
                    pane_id: pid,
                    cols: m.cols,
                    rows: m.rows,
                });
            }
        });

        let ai_has_keyboard = self.ai.sidebar_open && self.ai.input_focused;
        let search_has_keyboard =
            self.search.open && self.search.input_focused && self.search.pane_id == Some(pane_id);
        let show_terminal_ime = is_active
            && !ai_has_keyboard
            && !search_has_keyboard
            && self.ai.settings_modal.is_none();

        let search_highlights = screen
            .as_ref()
            .map(|scr| {
                self.search
                    .visible_highlights(pane_id, scr.display_offset, scr.rows)
            })
            .unwrap_or_default();

        let canvas = TerminalCanvas::new(
            pane_id,
            screen,
            self.resolved_font_family.clone(),
            px(self.config.font_size),
            self.config.line_height,
            is_active,
            self.cursor_blink.is_visible() && !ai_has_keyboard && !search_has_keyboard,
            self.selection,
            hovered_for_pane.clone(),
            if show_terminal_ime {
                self.ime_preedit.clone()
            } else {
                None
            },
            self.focus_handle.clone(),
            cx.entity(),
            on_metrics,
        )
        .with_search_highlights(search_highlights);

        let show_search_bar = self.search.open && self.search.pane_id == Some(pane_id);
        let search_bar_el = show_search_bar.then(|| {
            render_pane_search_bar(&self.search, self.cursor_blink.is_visible(), cx)
                .into_any_element()
        });

        let err_banner_el = render_pane_error_banner(pane_id, &self.ai, detected_err.as_ref(), cx);
        let active_broadcast = self.active_tab_broadcast_panes();
        let is_broadcasting = active_broadcast.len() >= 2 && active_broadcast.contains(&pane_id);

        div()
            .id(SharedString::from(format!("pane-{pane_id}")))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg_canvas())
            .border_1()
            .border_color(if is_broadcasting {
                Theme::broadcast_border()
            } else if is_active {
                Theme::border_focus()
            } else {
                Theme::border_subtle()
            })
            .child(
                div()
                    .h(px(26.0))
                    .w_full()
                    .px(px(8.0))
                    .bg(Theme::bg_sidebar())
                    .border_b_1()
                    .border_color(Theme::border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .w(px(6.0))
                                    .h(px(6.0))
                                    .rounded(px(3.0))
                                    .bg(if is_active {
                                        Theme::accent_blue()
                                    } else {
                                        Theme::text_muted()
                                    }),
                            )
                            .child(
                                div()
                                    .whitespace_nowrap()
                                    .text_color(if is_active {
                                        Theme::text_primary()
                                    } else {
                                        Theme::text_muted()
                                    })
                                    .child(title),
                            )
                            .when_some(lifecycle_tag, |el, tag| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(Theme::status_waiting())
                                        .child(format!("[{tag}]")),
                                )
                            })
                            .when(is_broadcasting, |el| {
                                el.child(
                                    div()
                                        .id(SharedString::from(format!("pane-bcast-{pane_id}")))
                                        .flex_shrink_0()
                                        .px(px(5.0))
                                        .py(px(1.0))
                                        .rounded(px(4.0))
                                        .cursor_pointer()
                                        .bg(Theme::broadcast_border())
                                        .text_color(Theme::bg_canvas())
                                        .font_family("Microsoft YaHei UI")
                                        .text_xs()
                                        .child("📡 广播中")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.toggle_pane_in_broadcast(pane_id, cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!("pane-zoom-{pane_id}")))
                                    .cursor_pointer()
                                    .px(px(2.0))
                                    .text_color(Theme::text_muted())
                                    .hover(|s| s.text_color(Theme::text_primary()))
                                    .child("⤢")
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.bridge
                                            .send(ClientRequest::ToggleZoom { tab_id, pane_id });
                                    })),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("pane-close-{pane_id}")))
                                    .cursor_pointer()
                                    .px(px(2.0))
                                    .text_color(Theme::text_muted())
                                    .hover(|s| s.text_color(Theme::status_error()))
                                    .child("×")
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.bridge.send(ClientRequest::ClosePane { pane_id });
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("pane-body-{pane_id}")))
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .cursor(if hovered_for_pane.is_some() {
                        CursorStyle::PointingHand
                    } else {
                        CursorStyle::IBeam
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus_handle);
                            this.ai.unfocus_input();
                            this.search.input_focused = false;
                            this.reset_cursor_blink();
                            this.context_menu = None;
                            this.had_selection_before_click =
                                this.selection.is_some_and(|s| s.start != s.end);
                            this.bridge.send(ClientRequest::FocusPane { pane_id });
                            if let Some(cell) = this.point_to_cell(pane_id, ev.position) {
                                this.selecting_pane = Some(pane_id);
                                this.selection = Some(GridSelection {
                                    pane_id,
                                    start: cell,
                                    end: cell,
                                });
                            } else {
                                this.selection = None;
                            }
                            cx.notify();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus_handle);
                            this.reset_cursor_blink();
                            this.bridge.send(ClientRequest::FocusPane { pane_id });
                            let clicked_url = this
                                .point_to_cell(pane_id, ev.position)
                                .and_then(|(c, r)| {
                                    this.screens
                                        .get(&pane_id)
                                        .and_then(|scr| find_url_at_cell(&scr.rows_data, c, r))
                                })
                                .map(|u| u.url)
                                .or_else(|| {
                                    this.extract_selected_text()
                                        .and_then(|t| extract_first_url_from_text(&t))
                                });
                            this.context_menu = Some(PaneContextMenu {
                                pane_id,
                                position: ev.position,
                                url: clicked_url,
                            });
                            cx.notify();
                        }),
                    )
                    .on_scroll_wheel(cx.listener(move |this, ev: &ScrollWheelEvent, _, _| {
                        let lines = match ev.delta {
                            ScrollDelta::Lines(pt) => (pt.y * 3.0).round() as i32,
                            ScrollDelta::Pixels(pt) => (f32::from(pt.y) / 16.0).round() as i32,
                        };
                        if lines != 0 {
                            this.bridge.send(ClientRequest::ScrollPane {
                                pane_id,
                                delta_lines: lines,
                            });
                        }
                    }))
                    .child(canvas)
                    // Floating Selection Action Pill: Click to Copy / Open Link / Ask AI
                    .when_some(
                        selection_toolbar,
                        |body_el, (left_px, top_px, selected_text, sel_url)| {
                            let sel_for_ai = selected_text.clone();
                            body_el.child(
                                div()
                                    .id(SharedString::from(format!("sel-toolbar-{pane_id}")))
                                    .absolute()
                                    .left(left_px)
                                    .top(top_px)
                                    .px(px(6.0))
                                    .py(px(4.0))
                                    .rounded(px(6.0))
                                    .bg(Theme::bg_modal())
                                    .border_1()
                                    .border_color(Theme::border_focus())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_mouse_up(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("sel-copy-{pane_id}")))
                                            .px(px(8.0))
                                            .py(px(2.0))
                                            .rounded(px(4.0))
                                            .cursor_pointer()
                                            .bg(Theme::accent_blue())
                                            .font_family("Microsoft YaHei UI")
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(Theme::bg_canvas())
                                            .child("复制")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_text_with_toast(
                                                    selected_text.clone(),
                                                    cx,
                                                );
                                            })),
                                    )
                                    .when_some(sel_url, |bar, url_target| {
                                        bar.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "sel-open-url-{pane_id}"
                                                )))
                                                .px(px(8.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .cursor_pointer()
                                                .bg(Theme::bg_card_active())
                                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                                .font_family("Microsoft YaHei UI")
                                                .text_xs()
                                                .text_color(Theme::accent_blue())
                                                .child("打开链接")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if win32_window::open_external_url(&url_target)
                                                    {
                                                        this.selection = None;
                                                        this.show_toast(
                                                            "✓ 已在浏览器中打开链接",
                                                            cx,
                                                        );
                                                    }
                                                })),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "sel-ask-ai-{pane_id}"
                                            )))
                                            .px(px(8.0))
                                            .py(px(2.0))
                                            .rounded(px(4.0))
                                            .cursor_pointer()
                                            .bg(Theme::bg_card_active())
                                            .hover(|s| s.bg(Theme::bg_card_hover()))
                                            .font_family("Microsoft YaHei UI")
                                            .text_xs()
                                            .text_color(Theme::text_primary())
                                            .child("✦ 问 AI")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.ask_ai_about_selection(
                                                    pane_id,
                                                    sel_for_ai.clone(),
                                                    cx,
                                                );
                                            })),
                                    ),
                            )
                        },
                    )
                    // Hovered URL bottom-left tooltip badge
                    .when_some(hovered_for_pane, |body_el, link| {
                        let preview: String = link.url.chars().take(72).collect();
                        body_el.child(
                            div()
                                .absolute()
                                .left(px(8.0))
                                .bottom(px(6.0))
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(5.0))
                                .bg(Theme::bg_modal())
                                .border_1()
                                .border_color(Theme::border_kbd())
                                .font_family("Microsoft YaHei UI")
                                .text_xs()
                                .text_color(Theme::accent_blue())
                                .child(format!("单击跳转浏览器: {preview}")),
                        )
                    })
                    .when_some(search_bar_el, |body_el, bar| body_el.child(bar)),
            )
            .when_some(err_banner_el, |el, banner| el.child(banner))
            .when_some(pane_cwd, |el, _| el)
    }
}
