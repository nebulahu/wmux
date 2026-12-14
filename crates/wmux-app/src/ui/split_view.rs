use crate::ai::detect_terminal_error;
use crate::ui::ai_panel::render_pane_error_banner;
use crate::ui::app_view::{ActiveSplitDrag, ContextMenuTarget, PaneContextMenu, WmuxApp};
use crate::ui::icons::{UiIcon, ui_icon};
use crate::ui::search_bar::render_pane_search_bar;
use crate::ui::terminal_element::{
    BoundsObserverElement, GridSelection, PANE_CANVAS_OUTER_INSET_X_PX, TerminalCanvas,
    TerminalMetrics, select_line_bounds_in_row, select_word_bounds_in_row,
};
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
                        .w(px(5.0))
                        .h_full()
                        .bg(Theme::bg_canvas())
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(Theme::accent_tint()))
                        .cursor(CursorStyle::ResizeLeftRight)
                        .child(div().w(px(1.0)).h_full().bg(Theme::border_subtle()))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, window, _| {
                                let span = f32::from(window.viewport_size().width)
                                    - if this.sidebar_visible { 244.0 } else { 0.0 };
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
                        .h(px(5.0))
                        .w_full()
                        .bg(Theme::bg_canvas())
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(Theme::accent_tint()))
                        .cursor(CursorStyle::ResizeUpDown)
                        .child(div().h(px(1.0)).w_full().bg(Theme::border_subtle()))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, window, _| {
                                let span = f32::from(window.viewport_size().height) - 42.0;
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
        let pane_cwd = info
            .and_then(|p| self.effective_pane_cwd_string(p.workspace_id, Some(pane_id)))
            .or_else(|| info.and_then(|p| p.cwd.clone()));
        let compact_pane_cwd = pane_cwd
            .as_deref()
            .map(|c| crate::ui::sidebar::format_compact_cwd(Some(c)));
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

        let is_alt_screen = screen.as_ref().is_some_and(|s| s.alt_screen);
        let view_mode = self.pane_view_mode(pane_id);
        let running_fullscreen = self
            .pane_blocks
            .get(&pane_id)
            .is_some_and(|b| b.running_fullscreen);
        let show_search_bar = self.search.open && self.search.pane_id == Some(pane_id);
        let use_block_view = view_mode == wmux_protocol::model::PaneViewMode::Blocks
            && !is_alt_screen
            && !running_fullscreen
            && !show_search_bar;

        let font_family_for_canvas = self.resolved_font_family.clone();
        let font_size_px = px(self.config.font_size);
        let line_height_mult = self.config.line_height;
        let cursor_blink_visible =
            self.cursor_blink.is_visible() && !ai_has_keyboard && !search_has_keyboard;
        let selection_opt = self.selection;
        let hovered_for_canvas = hovered_for_pane.clone();
        let ime_for_canvas = if show_terminal_ime {
            self.ime_preedit.clone()
        } else {
            None
        };
        let focus_handle_clone = self.focus_handle.clone();
        let app_entity = cx.entity();
        let screen_for_block = screen.clone();
        let on_metrics_for_block = Rc::clone(&on_metrics);
        let make_canvas = move || {
            TerminalCanvas::new(
                pane_id,
                screen,
                font_family_for_canvas,
                font_size_px,
                line_height_mult,
                is_active,
                cursor_blink_visible,
                selection_opt,
                hovered_for_canvas,
                ime_for_canvas,
                focus_handle_clone,
                app_entity,
                on_metrics,
            )
            .with_search_highlights(search_highlights)
        };

        let search_bar_el = show_search_bar.then(|| {
            render_pane_search_bar(&self.search, self.cursor_blink.is_visible(), cx)
                .into_any_element()
        });

        let err_banner_el = render_pane_error_banner(pane_id, &self.ai, detected_err.as_ref(), cx);
        let active_broadcast = self.active_tab_broadcast_panes();
        let is_broadcasting = active_broadcast.len() >= 2 && active_broadcast.contains(&pane_id);
        let is_single_pane = self
            .active_workspace()
            .and_then(|ws| ws.tabs.iter().find(|t| t.id == tab_id))
            .is_some_and(|t| {
                t.layout.zoomed_pane.is_some() || matches!(t.layout.root, SplitNode::Leaf { .. })
            });
        // Arc Zen rule: hide the redundant 30px pane header bar when a single pane is in
        // Blocks mode (its CWD/branch/PTY controls already live in the floating composer).
        let show_pane_header = !is_single_pane
            || !use_block_view
            || is_broadcasting
            || lifecycle_tag.is_some()
            || running_fullscreen;

        div()
            .id(SharedString::from(format!("pane-{pane_id}")))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg_canvas())
            .when(is_broadcasting, |el| {
                el.border_1().border_color(Theme::broadcast_border())
            })
            // Crisp 2px top focus indicator bar only when split or broadcasting.
            .when(!is_single_pane || is_broadcasting, |el| {
                el.child(
                    div()
                        .h(px(2.0))
                        .w_full()
                        .flex_shrink_0()
                        .bg(if is_broadcasting {
                            Theme::broadcast_border()
                        } else if is_active {
                            Theme::accent_blue()
                        } else {
                            gpui::hsla(0.0, 0.0, 0.0, 0.0)
                        }),
                )
            })
            .when(show_pane_header, |el| {
                el.child(
                    div()
                        .h(px(28.0))
                        .w_full()
                        .px(px(12.0))
                        .bg(Theme::bg_canvas())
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
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .w(px(6.0))
                                        .h(px(6.0))
                                        .rounded(px(3.0))
                                        .bg(if is_active {
                                            Theme::status_completed()
                                        } else {
                                            Theme::text_muted()
                                        }),
                                )
                                .child(
                                    div()
                                        .whitespace_nowrap()
                                        .font_weight(if is_active {
                                            gpui::FontWeight::MEDIUM
                                        } else {
                                            gpui::FontWeight::NORMAL
                                        })
                                        .text_color(if is_active {
                                            Theme::text_primary()
                                        } else {
                                            Theme::text_muted()
                                        })
                                        .child(title),
                                )
                                .when_some(compact_pane_cwd, |el, dir| {
                                    el.child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .px(px(7.0))
                                            .py(px(1.5))
                                            .rounded(px(5.0))
                                            .bg(Theme::bg_card())
                                            .text_color(if is_active {
                                                Theme::text_secondary()
                                            } else {
                                                Theme::text_muted()
                                            })
                                            .child(dir),
                                    )
                                })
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
                                            .font_family(Theme::UI_FONT_FAMILY)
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
                                .when(
                                    view_mode == wmux_protocol::model::PaneViewMode::Blocks
                                        && is_alt_screen,
                                    |el| {
                                        el.child(
                                            div()
                                                .flex_shrink_0()
                                                .px(px(5.0))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(Theme::bg_card())
                                                .text_color(Theme::text_secondary())
                                                .font_family(Theme::UI_FONT_FAMILY)
                                                .text_xs()
                                                .child("TUI 全屏"),
                                        )
                                    },
                                )
                                .when(running_fullscreen, |el| {
                                    el.child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "pane-exit-full-{pane_id}"
                                            )))
                                            .flex_shrink_0()
                                            .cursor_pointer()
                                            .px(px(6.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(Theme::accent_blue())
                                            .text_color(Theme::bg_canvas())
                                            .font_family(Theme::UI_FONT_FAMILY)
                                            .text_xs()
                                            .child("回到卡片流")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                if let Some(entry) =
                                                    this.pane_blocks.get_mut(&pane_id)
                                                {
                                                    entry.running_fullscreen = false;
                                                }
                                                cx.notify();
                                            })),
                                    )
                                })
                                .child(
                                    div()
                                        .id(SharedString::from(format!("pane-mode-{pane_id}")))
                                        .cursor_pointer()
                                        .px(px(7.0))
                                        .py(px(2.0))
                                        .rounded(px(5.0))
                                        .bg(if view_mode == wmux_protocol::model::PaneViewMode::Blocks {
                                            Theme::accent_tint()
                                        } else {
                                            Theme::bg_card()
                                        })
                                        .text_color(
                                            if view_mode == wmux_protocol::model::PaneViewMode::Blocks {
                                                Theme::accent_blue()
                                            } else {
                                                Theme::text_secondary()
                                            },
                                        )
                                        .hover(|s| {
                                            s.bg(Theme::bg_card_hover())
                                                .text_color(Theme::text_primary())
                                        })
                                        .font_family(Theme::UI_FONT_FAMILY)
                                        .text_xs()
                                        .child(
                                            if view_mode == wmux_protocol::model::PaneViewMode::Blocks {
                                                "Blocks"
                                            } else {
                                                "经典 PTY"
                                            },
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.toggle_pane_view_mode(pane_id, cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("pane-zoom-{pane_id}")))
                                        .cursor_pointer()
                                        .w(px(20.0))
                                        .h(px(20.0))
                                        .rounded(px(5.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(|s| s.bg(Theme::bg_card_hover()))
                                        .child(ui_icon(UiIcon::Maximize, 11.5, Theme::text_muted()))
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.bridge
                                                .send(ClientRequest::ToggleZoom { tab_id, pane_id });
                                        })),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("pane-close-{pane_id}")))
                                        .cursor_pointer()
                                        .w(px(20.0))
                                        .h(px(20.0))
                                        .rounded(px(5.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(|s| s.bg(Theme::status_error_tint()))
                                        .child(ui_icon(UiIcon::Close, 12.0, Theme::text_muted()))
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.bridge.send(ClientRequest::ClosePane { pane_id });
                                        })),
                                ),
                        ),
                )
            })
            .child(if use_block_view {
                let vp_for_observer = Rc::clone(&self.pane_viewport_sizes);
                let vp_for_slice = Rc::clone(&self.pane_viewport_sizes);
                let block_body = self.render_block_pane_body(
                    pane_id,
                    screen_for_block,
                    is_active,
                    on_metrics_for_block,
                    |start_row, bg| {
                        make_canvas().with_live_slice(start_row, bg, Rc::clone(&vp_for_slice))
                    },
                    cx,
                );
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(BoundsObserverElement::fill(block_body, move |b| {
                        vp_for_observer.borrow_mut().insert(pane_id, b.size);
                    }))
                    .into_any_element()
            } else {
                let vp_for_observer = Rc::clone(&self.pane_viewport_sizes);
                let canvas = make_canvas();
                let classic_body = div()
                    .id(SharedString::from(format!("pane-body-{pane_id}")))
                    .relative()
                    .size_full()
                    .px(px(PANE_CANVAS_OUTER_INSET_X_PX))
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
                            this.reorder_drag = None;
                            this.active_drag = None;
                            this.ai.resizing_sidebar = None;
                            this.reset_cursor_blink();
                            this.context_menu = None;
                            this.had_selection_before_click =
                                this.selection.is_some_and(|s| s.start != s.end);
                            if !is_active {
                                this.bridge.send(ClientRequest::FocusPane { pane_id });
                            }
                            if let Some((col, row)) = this.point_to_cell(pane_id, ev.position) {
                                if ev.click_count >= 3 {
                                    this.selecting_pane = None;
                                    this.selection = this
                                        .screens
                                        .get(&pane_id)
                                        .and_then(|scr| scr.rows_data.get(row))
                                        .and_then(|row_cells| select_line_bounds_in_row(row_cells))
                                        .map(|(sc, ec)| GridSelection {
                                            pane_id,
                                            start: (sc, row),
                                            end: (ec, row),
                                        });
                                } else if ev.click_count == 2 {
                                    this.selecting_pane = None;
                                    this.selection = this
                                        .screens
                                        .get(&pane_id)
                                        .and_then(|scr| scr.rows_data.get(row))
                                        .and_then(|row_cells| {
                                            select_word_bounds_in_row(row_cells, col)
                                        })
                                        .map(|(sc, ec)| GridSelection {
                                            pane_id,
                                            start: (sc, row),
                                            end: (ec, row),
                                        });
                                } else {
                                    this.selecting_pane = Some(pane_id);
                                    this.selection = Some(GridSelection {
                                        pane_id,
                                        start: (col, row),
                                        end: (col, row),
                                    });
                                }
                            } else {
                                this.selecting_pane = None;
                                this.selection = None;
                            }
                            cx.notify();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus_handle);
                            this.reorder_drag = None;
                            this.active_drag = None;
                            this.ai.resizing_sidebar = None;
                            this.selecting_pane = None;
                            this.reset_cursor_blink();
                            if !is_active {
                                this.bridge.send(ClientRequest::FocusPane { pane_id });
                            }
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
                            this.context_menu = Some(ContextMenuTarget::Pane(PaneContextMenu {
                                pane_id,
                                position: ev.position,
                                url: clicked_url,
                            }));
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
                                            .font_family(Theme::UI_FONT_FAMILY)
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
                                                .font_family(Theme::UI_FONT_FAMILY)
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
                                            .font_family(Theme::UI_FONT_FAMILY)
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
                                .font_family(Theme::UI_FONT_FAMILY)
                                .text_xs()
                                .text_color(Theme::accent_blue())
                                .child(format!("单击跳转浏览器: {preview}")),
                        )
                    })
                    .when_some(search_bar_el, |body_el, bar| body_el.child(bar));
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(BoundsObserverElement::fill(classic_body, move |b| {
                        vp_for_observer.borrow_mut().insert(pane_id, b.size);
                    }))
                    .into_any_element()
            })
            .when_some(err_banner_el, |el, banner| el.child(banner))
            .when_some(pane_cwd, |el, _| el)
    }
}
