use crate::config::AppAction;
use crate::ui::app_view::{ActiveReorderDrag, ReorderDragKind, WmuxApp};
use crate::ui::bridge::shutdown_background_daemon_once;
use crate::ui::mission_control::count_attention_panes;
use crate::ui::theme::Theme;
use crate::ui::win32_window;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, WindowControlArea,
    div, px,
};
use wmux_protocol::ipc::ClientRequest;
use wmux_protocol::model::{TabId, WorkspaceId};

impl WmuxApp {
    pub(crate) fn render_titlebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_ws = self.active_workspace();
        let active_top_tab_id = self.active_top_tab().map(|t| t.id);
        let is_zoomed = active_ws
            .and_then(|w| w.tabs.iter().find(|t| t.id == w.active_tab))
            .is_some_and(|t| t.layout.zoomed_pane.is_some());

        let tabs: Vec<(TabId, Option<WorkspaceId>, String, bool, bool)> = self
            .state
            .top_tabs
            .iter()
            .map(|t| {
                let has_unread = t.workspace_ids.iter().any(|wid| {
                    self.state
                        .workspaces
                        .iter()
                        .find(|w| w.id == *wid)
                        .is_some_and(|w| w.unread_count > 0)
                });
                (
                    t.id,
                    t.active_workspace,
                    t.title.clone(),
                    Some(t.id) == active_top_tab_id,
                    has_unread,
                )
            })
            .collect();

        let prefix_armed = self.keymap.is_prefix_armed();
        let attention_count = count_attention_panes(&self.state, &self.ai.sessions);

        div()
            .id("titlebar")
            .h(px(38.0))
            .w_full()
            .bg(Theme::bg_titlebar())
            .border_b_1()
            .border_color(Theme::border_subtle())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .pl(px(10.0))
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
                            .id("btn-toggle-sidebar")
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .bg(if self.sidebar_visible {
                                Theme::bg_card_active()
                            } else {
                                Theme::bg_card()
                            })
                            .text_color(Theme::accent_blue())
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("wmux")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.perform_action(AppAction::ToggleSidebar, cx);
                            })),
                    )
                    .children(tabs.into_iter().enumerate().map(
                        |(tab_idx, (tab_id, tab_active_ws, title, is_active, has_unread))| {
                            let title_for_dbl = title.clone();
                            let title_for_btn = title.clone();
                            let is_drag_target = self.reorder_drag.is_some_and(|d| {
                                d.dragging
                                    && matches!(d.kind, ReorderDragKind::TopTab { .. })
                                    && d.hover_idx == tab_idx
                            });
                            div()
                                .id(SharedString::from(format!("tab-{tab_id}")))
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .px(px(10.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .bg(if is_active {
                                    Theme::bg_card_active()
                                } else {
                                    Theme::bg_titlebar()
                                })
                                .hover(|s| {
                                    if is_active {
                                        s.bg(Theme::bg_card_active())
                                    } else {
                                        s.bg(Theme::bg_card_hover())
                                    }
                                })
                                .border_1()
                                .border_color(if is_drag_target {
                                    Theme::accent_blue()
                                } else if is_active {
                                    Theme::border_focus()
                                } else {
                                    Theme::bg_titlebar()
                                })
                                .text_xs()
                                .when(is_active, |el| el.font_weight(gpui::FontWeight::MEDIUM))
                                .text_color(if is_active {
                                    Theme::text_primary()
                                } else {
                                    Theme::text_secondary()
                                })
                                .when(!is_active && has_unread, |el| {
                                    el.child(
                                        div()
                                            .w(px(6.0))
                                            .h(px(6.0))
                                            .rounded(px(3.0))
                                            .bg(Theme::accent_blue()),
                                    )
                                })
                                .child(title)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                        if ev.click_count >= 2 {
                                            this.reorder_drag = None;
                                            this.open_rename_tab(tab_id, title_for_dbl.clone(), cx);
                                            cx.stop_propagation();
                                        } else {
                                            this.reorder_drag = Some(ActiveReorderDrag {
                                                kind: ReorderDragKind::TopTab {
                                                    tab_id,
                                                    origin_idx: tab_idx,
                                                },
                                                start_pos: ev.position,
                                                dragging: false,
                                                hover_idx: tab_idx,
                                            });
                                        }
                                    }),
                                )
                                .on_mouse_move(cx.listener(
                                    move |this, _: &MouseMoveEvent, _, cx| {
                                        if let Some(drag) = &mut this.reorder_drag
                                            && drag.dragging
                                            && matches!(drag.kind, ReorderDragKind::TopTab { .. })
                                            && drag.hover_idx != tab_idx
                                        {
                                            drag.hover_idx = tab_idx;
                                            cx.notify();
                                        }
                                    },
                                ))
                                .on_click(cx.listener(move |this, _, window, _| {
                                    if this.suppress_next_reorder_click {
                                        this.suppress_next_reorder_click = false;
                                        return;
                                    }
                                    this.bridge.send(ClientRequest::FocusTab {
                                        workspace_id: tab_active_ws,
                                        tab_id,
                                    });
                                    window.focus(&this.focus_handle);
                                }))
                                .when(is_active, |el| {
                                    el.child(
                                        div()
                                            .id(SharedString::from(format!("tab-rename-{tab_id}")))
                                            .px(px(2.0))
                                            .text_color(Theme::text_muted())
                                            .hover(|s| s.text_color(Theme::accent_blue()))
                                            .child("✎")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.open_rename_tab(
                                                    tab_id,
                                                    title_for_btn.clone(),
                                                    cx,
                                                );
                                            })),
                                    )
                                })
                                .child(
                                    div()
                                        .id(SharedString::from(format!("tab-close-{tab_id}")))
                                        .px(px(3.0))
                                        .text_color(Theme::text_muted())
                                        .hover(|s| s.text_color(Theme::status_error()))
                                        .child("×")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.bridge.send(ClientRequest::CloseTab { tab_id });
                                        })),
                                )
                        },
                    ))
                    .child(
                        div()
                            .id("btn-new-tab")
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(Theme::text_secondary())
                            .hover(|s| s.bg(Theme::bg_card_hover()).text_color(Theme::text_primary()))
                            .child("+ Tab")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.perform_action(AppAction::NewTab, cx);
                                window.focus(&this.focus_handle);
                            })),
                    )
                    .when(is_zoomed, |el| {
                        el.child(
                            div()
                                .id("badge-zoom")
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(Theme::accent_blue())
                                .text_color(Theme::bg_canvas())
                                .text_xs()
                                .font_weight(gpui::FontWeight::BOLD)
                                .cursor_pointer()
                                .child("ZOOM")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.perform_action(AppAction::ToggleZoom, cx);
                                })),
                        )
                    })
                    .when(self.active_tab_broadcast_panes().len() >= 2, |el| {
                        let b_count = self.active_tab_broadcast_panes().len();
                        el.child(
                            div()
                                .id("badge-broadcast")
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(Theme::broadcast_border())
                                .text_color(Theme::bg_canvas())
                                .font_family("Microsoft YaHei UI")
                                .text_xs()
                                .font_weight(gpui::FontWeight::BOLD)
                                .cursor_pointer()
                                .child(format!("📡 广播({b_count})"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_broadcast_input(cx);
                                })),
                        )
                    })
                    .when(prefix_armed, |el| {
                        el.child(
                            div()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(Theme::status_waiting())
                                .text_color(Theme::bg_canvas())
                                .text_xs()
                                .font_weight(gpui::FontWeight::BOLD)
                                .child("PREFIX"),
                        )
                    })
                    .child(
                        div()
                            .id("btn-mission-control")
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px(px(7.0))
                            .py(px(2.5))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .bg(if attention_count > 0 {
                                Theme::status_waiting()
                            } else if self.mission_control.open {
                                Theme::bg_card_active()
                            } else {
                                Theme::bg_card()
                            })
                            .hover(|s| {
                                if attention_count > 0 {
                                    s.bg(Theme::status_waiting())
                                } else {
                                    s.bg(Theme::bg_card_hover())
                                }
                            })
                            .font_family("Microsoft YaHei UI")
                            .text_xs()
                            .font_weight(if attention_count > 0 {
                                gpui::FontWeight::BOLD
                            } else {
                                gpui::FontWeight::MEDIUM
                            })
                            .text_color(if attention_count > 0 {
                                Theme::bg_canvas()
                            } else {
                                Theme::text_secondary()
                            })
                            .child(if attention_count > 0 {
                                format!("🔔 待关注 ({attention_count})")
                            } else {
                                "◎ 态势".to_string()
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_mission_control(cx);
                            })),
                    ),
            )
            .child(
                // Draggable titlebar spacer: uses native GPUI `WindowControlArea::Drag` so
                // `WM_NCHITTEST` returns `HTCAPTION` for smooth Windows drag, double-click
                // maximize/restore, Aero Snap, and system menu with zero RefCell re-entrancy.
                // Top 4px stays clear when windowed so `HTTOP` top-edge resize works smoothly.
                // If a click arrives via `WM_LBUTTONDOWN` before hover updates hit-testing,
                // the `on_mouse_down` fallback triggers async `WM_SYSCOMMAND` move/maximize.
                div()
                    .id("titlebar-drag")
                    .flex_1()
                    .min_w(px(48.0))
                    .h_full()
                    .when(!window.is_maximized(), |el| el.pt(px(4.0)))
                    .child(
                        div()
                            .id("titlebar-drag-inner")
                            .size_full()
                            .window_control_area(WindowControlArea::Drag)
                            .on_mouse_down(MouseButton::Left, |ev: &MouseDownEvent, window, cx| {
                                if ev.click_count >= 2 {
                                    win32_window::release_capture_and_toggle_maximize(window);
                                    cx.stop_propagation();
                                } else if win32_window::is_client_captured(window) {
                                    win32_window::start_titlebar_drag_if_captured(window);
                                    cx.stop_propagation();
                                }
                            }),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .h_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        div()
                            .id("btn-split-h")
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(Theme::text_secondary())
                            .hover(|s| s.bg(Theme::bg_card_hover()).text_color(Theme::text_primary()))
                            .child("Split →")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.perform_action(AppAction::SplitRight, cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-split-v")
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(Theme::text_secondary())
                            .hover(|s| s.bg(Theme::bg_card_hover()).text_color(Theme::text_primary()))
                            .child("Split ↓")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.perform_action(AppAction::SplitDown, cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-titlebar-ai")
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .font_family("Microsoft YaHei UI")
                            .bg(if self.ai.sidebar_open {
                                Theme::bg_card_active()
                            } else {
                                Theme::bg_titlebar()
                            })
                            .border_1()
                            .border_color(if self.ai.sidebar_open {
                                Theme::accent_blue()
                            } else {
                                Theme::border_subtle()
                            })
                            .text_xs()
                            .text_color(if self.ai.sidebar_open {
                                Theme::accent_blue()
                            } else {
                                Theme::text_secondary()
                            })
                            .hover(|s| s.bg(Theme::bg_card_hover()).text_color(Theme::accent_blue()))
                            .child("✦ AI")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.ai.toggle_sidebar();
                                this.reset_cursor_blink();
                                window.focus(&this.focus_handle);
                                cx.stop_propagation();
                                cx.notify();
                            })),
                    )
                    .when_some(self.available_update.as_ref(), |el, upd| {
                        let installing = self.update_installing;
                        el.child(
                            div()
                                .id("btn-titlebar-update")
                                .px(px(7.0))
                                .py(px(2.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .font_family("Microsoft YaHei UI")
                                .bg(Theme::bg_card_active())
                                .border_1()
                                .border_color(if installing {
                                    Theme::accent_blue()
                                } else {
                                    Theme::status_waiting()
                                })
                                .hover(|s| {
                                    s.bg(Theme::status_waiting())
                                        .text_color(Theme::bg_canvas())
                                })
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(if installing {
                                    Theme::accent_blue()
                                } else {
                                    Theme::status_waiting()
                                })
                                .child(if installing {
                                    "⟳ 正在升级…".to_string()
                                } else {
                                    format!("↑ 升级 {}", upd.tag_name)
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.install_available_update(cx);
                                    cx.stop_propagation();
                                })),
                        )
                    })
                    .child(
                        div()
                            .id("btn-help-guide")
                            .mr(px(4.0))
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .font_family("Microsoft YaHei UI")
                            .bg(if self.show_guide {
                                Theme::bg_card_active()
                            } else {
                                Theme::bg_titlebar()
                            })
                            .text_xs()
                            .text_color(if self.show_guide {
                                Theme::accent_blue()
                            } else {
                                Theme::text_secondary()
                            })
                            .hover(|s| s.bg(Theme::bg_card_hover()).text_color(Theme::text_primary()))
                            .child("? 说明")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_guide(window, cx);
                                cx.stop_propagation();
                            })),
                    )
                    .child(
                        div()
                            .h_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .child(
                                div()
                                    .id("win-min")
                                    .w(px(42.0))
                                    .h_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .window_control_area(WindowControlArea::Min)
                                    .text_color(Theme::text_secondary())
                                    .hover(|s| {
                                        s.bg(Theme::bg_card_hover())
                                            .text_color(Theme::text_primary())
                                    })
                                    .child("─")
                                    .on_click(|_, window, cx| {
                                        win32_window::minimize_window(window);
                                        cx.stop_propagation();
                                    }),
                            )
                            .child(
                                div()
                                    .id("win-max")
                                    .w(px(42.0))
                                    .h_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .window_control_area(WindowControlArea::Max)
                                    .text_color(Theme::text_secondary())
                                    .hover(|s| {
                                        s.bg(Theme::bg_card_hover())
                                            .text_color(Theme::text_primary())
                                    })
                                    .child(if window.is_maximized() { "❐" } else { "□" })
                                    .on_click(cx.listener(|_, _, window, cx| {
                                        win32_window::toggle_maximize_window(window);
                                        cx.stop_propagation();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("win-close")
                                    .w(px(42.0))
                                    .h_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .window_control_area(WindowControlArea::Close)
                                    .text_color(Theme::text_secondary())
                                    .hover(|s| {
                                        s.bg(Theme::status_error())
                                            .text_color(Theme::bg_canvas())
                                    })
                                    .child("×")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let close_all = !this.config.keep_daemon_on_close;
                                        if !win32_window::close_window(window) {
                                            shutdown_background_daemon_once(close_all);
                                            window.remove_window();
                                            cx.quit();
                                        }
                                        cx.stop_propagation();
                                    })),
                            ),
                    ),
            )
    }

}
