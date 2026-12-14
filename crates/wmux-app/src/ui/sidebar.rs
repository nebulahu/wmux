use crate::config::AppAction;
use crate::ui::app_view::{ActiveReorderDrag, ContextMenuTarget, ReorderDragKind, WmuxApp};
use crate::ui::block_state::format_memory_bytes;
use crate::ui::icons::{UiIcon, ui_icon};
pub(crate) use crate::ui::primitives::{
    format_compact_branch, format_compact_cwd, section_eyebrow,
};
use crate::ui::theme::Theme;
use crate::ui::win32_window;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use wmux_protocol::ipc::ClientRequest;
use wmux_protocol::model::PaneLifecycle;

impl WmuxApp {
    pub(crate) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_ws_id = self.active_workspace().map(|w| w.id);
        let visible_workspaces = self.visible_workspaces();
        let running_panes = self
            .state
            .panes
            .iter()
            .filter(|p| p.lifecycle == PaneLifecycle::Running)
            .count();
        let shell_label = self
            .shells
            .get(self.selected_shell_idx)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "PowerShell".to_string());

        div()
            .id("sidebar")
            .w(px(228.0))
            .h_full()
            .bg(Theme::bg_shell())
            .flex()
            .flex_col()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .px(px(4.0))
                    .pt(px(2.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(px(8.0))
                            .pb(px(4.0))
                            .child(section_eyebrow("工作区"))
                            .child(
                                div()
                                    .id("btn-new-ws")
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .rounded(px(7.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .bg(Theme::bg_card())
                                    .border_1()
                                    .border_color(Theme::border_subtle())
                                    .hover(|s| {
                                        s.bg(Theme::accent_tint())
                                            .border_color(Theme::accent_blue())
                                    })
                                    .child(ui_icon(UiIcon::Plus, 13.0, Theme::text_secondary()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.perform_action(AppAction::NewWorkspace, cx);
                                    })),
                            ),
                    )
                    .children(visible_workspaces.into_iter().enumerate().map(|(idx, ws)| {
                        let ws_id = ws.id;
                        let top_tab_id = self.active_top_tab().map(|t| t.id);
                        let ws_name_for_dbl = ws.name.clone();
                        let ws_name_for_btn = ws.name.clone();
                        let ws_name_for_ctx = ws.name.clone();
                        let effective_ws_cwd = self
                            .effective_workspace_cwd(ws_id)
                            .or_else(|| ws.cwd.clone());
                        let ws_cwd_for_ctx = effective_ws_cwd.clone();
                        let ws_branch_for_ctx = ws.git.as_ref().map(|g| g.branch.clone());
                        let is_active = Some(ws_id) == active_ws_id;
                        let is_drag_target = self.reorder_drag.is_some_and(|d| {
                            d.dragging
                                && matches!(d.kind, ReorderDragKind::Workspace { .. })
                                && d.hover_idx == idx
                        });
                        let short_cwd = format_compact_cwd(effective_ws_cwd.as_deref());
                        let git_text = ws.git.as_ref().map(|g| {
                            let compact = format_compact_branch(&g.branch);
                            if g.dirty {
                                format!("⎇ {compact}*")
                            } else {
                                format!("⎇ {compact}")
                            }
                        });
                        let status_label = Theme::status_label(ws.agent_status);
                        let status_color = Theme::status_color(ws.agent_status);
                        let has_unread = ws.unread_count > 0;
                        let dormant = ws.dormant;
                        let running_procs: Vec<(
                            wmux_protocol::model::PaneId,
                            wmux_protocol::model::CommandBlockSummary,
                        )> = self
                            .state
                            .panes
                            .iter()
                            .filter(|p| p.workspace_id == ws_id)
                            .filter_map(|p| {
                                let active = self
                                    .pane_blocks
                                    .get(&p.id)
                                    .and_then(|b| b.active_block.clone())
                                    .or_else(|| p.active_block.clone())?;
                                Some((p.id, active))
                            })
                            .collect();
                        let primary_proc = running_procs.first().cloned();
                        let extra_proc_count = running_procs.len().saturating_sub(1);

                        let ws_group = SharedString::from(format!("ws-row-grp-{ws_id}"));
                        div()
                            .id(SharedString::from(format!("ws-{ws_id}")))
                            .group(ws_group.clone())
                            .relative()
                            .pl(px(12.0))
                            .pr(px(8.0))
                            .py(px(8.0))
                            .rounded(px(11.0))
                            .cursor_pointer()
                            .bg(if is_active {
                                Theme::bg_card_active()
                            } else {
                                gpui::hsla(0.0, 0.0, 0.0, 0.0)
                            })
                            .when(is_drag_target || has_unread, |el| {
                                el.border_1().border_color(Theme::accent_blue())
                            })
                            .hover(|s| {
                                if is_active {
                                    s.bg(Theme::bg_card_active())
                                } else {
                                    s.bg(Theme::bg_card_hover())
                                }
                            })
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .when(is_active, |el| {
                                el.child(
                                    div()
                                        .absolute()
                                        .left(px(0.0))
                                        .top(px(8.0))
                                        .bottom(px(8.0))
                                        .w(px(3.0))
                                        .rounded(px(2.0))
                                        .bg(Theme::accent_blue()),
                                )
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    if ev.click_count >= 2 {
                                        this.reorder_drag = None;
                                        this.open_rename_workspace(
                                            ws_id,
                                            ws_name_for_dbl.clone(),
                                            cx,
                                        );
                                        cx.stop_propagation();
                                    } else {
                                        this.reorder_drag = Some(ActiveReorderDrag {
                                            kind: ReorderDragKind::Workspace {
                                                top_tab_id,
                                                workspace_id: ws_id,
                                                origin_idx: idx,
                                            },
                                            start_pos: ev.position,
                                            dragging: false,
                                            hover_idx: idx,
                                        });
                                    }
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    this.reorder_drag = None;
                                    this.context_menu = Some(ContextMenuTarget::Workspace {
                                        workspace_id: ws_id,
                                        workspace_name: ws_name_for_ctx.clone(),
                                        cwd: ws_cwd_for_ctx.clone(),
                                        branch: ws_branch_for_ctx.clone(),
                                        position: ev.position,
                                    });
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .on_mouse_move(cx.listener(
                                move |this, _: &MouseMoveEvent, _, cx| {
                                    if let Some(drag) = &mut this.reorder_drag
                                        && drag.dragging
                                        && matches!(drag.kind, ReorderDragKind::Workspace { .. })
                                        && drag.hover_idx != idx
                                    {
                                        drag.hover_idx = idx;
                                        cx.notify();
                                    }
                                },
                            ))
                            .on_click(cx.listener(move |this, _, _, _| {
                                if this.suppress_next_reorder_click {
                                    this.suppress_next_reorder_click = false;
                                    return;
                                }
                                this.bridge
                                    .send(ClientRequest::FocusWorkspace { workspace_id: ws_id });
                            }))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .w(px(7.0))
                                                    .h(px(7.0))
                                                    .rounded(px(4.0))
                                                    .bg(if has_unread {
                                                        Theme::accent_blue()
                                                    } else {
                                                        status_color
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(if dormant {
                                                        Theme::text_secondary()
                                                    } else {
                                                        Theme::text_primary()
                                                    })
                                                    .child(ws.name.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .when(is_active && idx < 9, |el| {
                                                el.child(
                                                    div()
                                                        .px(px(4.0))
                                                        .py(px(0.5))
                                                        .rounded(px(3.0))
                                                        .bg(Theme::bg_input())
                                                        .text_xs()
                                                        .text_color(Theme::text_muted())
                                                        .child(format!("Alt+{}", idx + 1)),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "ws-rename-{ws_id}"
                                                    )))
                                                    .w(px(18.0))
                                                    .h(px(18.0))
                                                    .rounded(px(4.0))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .opacity(0.0)
                                                    .group_hover(ws_group.clone(), |s| s.opacity(1.0))
                                                    .hover(|s| s.bg(Theme::bg_card_hover()))
                                                    .child(ui_icon(UiIcon::Edit, 11.5, Theme::text_muted()))
                                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                        cx.stop_propagation();
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.open_rename_workspace(
                                                                ws_id,
                                                                ws_name_for_btn.clone(),
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "ws-close-{ws_id}"
                                                    )))
                                                    .w(px(18.0))
                                                    .h(px(18.0))
                                                    .rounded(px(4.0))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .opacity(0.0)
                                                    .group_hover(ws_group, |s| s.opacity(1.0))
                                                    .hover(|s| s.bg(Theme::status_error_tint()))
                                                    .child(ui_icon(UiIcon::Close, 11.5, Theme::text_muted()))
                                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                        cx.stop_propagation();
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.request_close_workspace(ws_id, cx);
                                                        },
                                                    )),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_xs()
                                    .text_color(Theme::text_muted())
                                    .child(short_cwd),
                            )
                            .when_some(git_text, |el, branch| {
                                el.child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .child(
                                            div()
                                                .max_w_full()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .px(px(6.0))
                                                .py(px(1.5))
                                                .rounded(px(4.0))
                                                .bg(Theme::status_completed_tint())
                                                .text_xs()
                                                .text_color(Theme::status_completed())
                                                .child(branch),
                                        ),
                                )
                            })
                            .when_some(primary_proc, |el, (proc_pane_id, active)| {
                                let proc_label = active
                                    .process
                                    .as_ref()
                                    .map(|p| p.name.clone())
                                    .unwrap_or_else(|| {
                                        active
                                            .command
                                            .split_whitespace()
                                            .next()
                                            .unwrap_or(&active.command)
                                            .to_string()
                                    });
                                let mem_str = active
                                    .process
                                    .as_ref()
                                    .map(|p| format_memory_bytes(p.memory_bytes))
                                    .unwrap_or_default();
                                let first_port = active
                                    .process
                                    .as_ref()
                                    .and_then(|p| p.listening_ports.first().copied());
                                el.child(
                                    div()
                                        .w_full()
                                        .px(px(6.0))
                                        .py(px(3.0))
                                        .rounded(px(5.0))
                                        .bg(Theme::bg_sidebar())
                                        .border_1()
                                        .border_color(Theme::border_subtle())
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(4.0))
                                        .text_xs()
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_1()
                                                .overflow_hidden()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(4.0))
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .text_color(Theme::status_running())
                                                        .child("●"),
                                                )
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .text_color(Theme::text_primary())
                                                        .child(proc_label),
                                                )
                                                .when_some(first_port, |r, port| {
                                                    let url = format!("http://localhost:{port}");
                                                    r.child(
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "ws-port-{ws_id}-{port}"
                                                            )))
                                                            .flex_shrink_0()
                                                            .cursor_pointer()
                                                            .px(px(4.0))
                                                            .rounded(px(3.0))
                                                            .bg(Theme::bg_canvas())
                                                            .text_color(Theme::accent_blue())
                                                            .child(format!(":{port}"))
                                                            .on_mouse_down(
                                                                MouseButton::Left,
                                                                |_, _, cx| {
                                                                    cx.stop_propagation();
                                                                },
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    cx.stop_propagation();
                                                                    if !win32_window::open_external_url(&url) {
                                                                        this.show_toast("无法打开端口链接", cx);
                                                                    }
                                                                },
                                                            )),
                                                    )
                                                })
                                                .when(!mem_str.is_empty(), |r| {
                                                    r.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .text_color(Theme::text_muted())
                                                            .child(mem_str),
                                                    )
                                                })
                                                .when(extra_proc_count > 0, |r| {
                                                    r.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .text_color(Theme::text_muted())
                                                            .child(format!("+{extra_proc_count}")),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "ws-stop-proc-{ws_id}"
                                                )))
                                                .flex_shrink_0()
                                                .cursor_pointer()
                                                .px(px(4.0))
                                                .rounded(px(3.0))
                                                .text_color(Theme::status_waiting())
                                                .hover(|s| {
                                                    s.bg(Theme::bg_card_hover())
                                                        .text_color(Theme::status_error())
                                                })
                                                .child("■")
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.stop_pane_process(proc_pane_id, false, cx);
                                                })),
                                        ),
                                )
                            })
                            .when_some(status_label, |el, label| {
                                let detail = ws
                                    .status_message
                                    .as_deref()
                                    .map(|m| format!("{label} · {m}"))
                                    .unwrap_or_else(|| label.to_string());
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(status_color)
                                        .child(detail),
                                )
                            })
                            .when(dormant, |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(Theme::text_muted())
                                        .child("Dormant (click to wake)"),
                                )
                            })
                    })),
            )
            .child(
                div()
                    .px(px(6.0))
                    .pt(px(8.0))
                    .pb(px(2.0))
                    .border_t_1()
                    .border_color(Theme::border_subtle())
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .when(self.active_workspace_has_project_config(), |el| {
                        el.child(
                            div()
                                .id("btn-run-project-wmux-toml")
                                .px(px(9.0))
                                .py(px(6.0))
                                .rounded(px(9.0))
                                .cursor_pointer()
                                .bg(Theme::accent_tint())
                                .border_1()
                                .border_color(Theme::accent_blue())
                                .hover(|s| s.bg(Theme::accent_blue()).text_color(Theme::bg_canvas()))
                                .font_family(Theme::UI_FONT_FAMILY)
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(Theme::accent_blue())
                                .child("⚡ .wmux.toml · 一键编排")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_project_orchestration(None, cx);
                                })),
                        )
                    })
                    // Arc-style ultra-clean single compact footer row (replaces 3 stacked boxes)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(4.0))
                            .font_family(Theme::UI_FONT_FAMILY)
                            .text_xs()
                            .child(
                                div()
                                    .id("btn-cycle-shell")
                                    .min_w_0()
                                    .overflow_hidden()
                                    .px(px(7.0))
                                    .py(px(4.0))
                                    .rounded(px(7.0))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(Theme::bg_card_hover()))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .w(px(6.5))
                                            .h(px(6.5))
                                            .rounded(px(4.0))
                                            .bg(if self.connection_error.is_some() {
                                                Theme::status_error()
                                            } else {
                                                Theme::status_completed()
                                            }),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_color(if self.connection_error.is_some() {
                                                Theme::status_error()
                                            } else {
                                                Theme::text_secondary()
                                            })
                                            .child(if self.connection_error.is_some() {
                                                "Daemon 离线".to_string()
                                            } else {
                                                format!("{shell_label} · {running_panes}")
                                            }),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if !this.shells.is_empty() {
                                            this.selected_shell_idx =
                                                (this.selected_shell_idx + 1) % this.shells.len();
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .id("btn-explorer-menu")
                                            .w(px(26.0))
                                            .h(px(26.0))
                                            .rounded(px(7.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .bg(if self.system.explorer_menu_installed {
                                                Theme::status_completed_tint()
                                            } else {
                                                Theme::bg_card()
                                            })
                                            .border_1()
                                            .border_color(Theme::border_subtle())
                                            .hover(|s| s.bg(Theme::bg_card_hover()))
                                            .child(ui_icon(
                                                UiIcon::FolderMenu,
                                                13.0,
                                                if self.system.explorer_menu_installed {
                                                    Theme::status_completed()
                                                } else {
                                                    Theme::text_muted()
                                                },
                                            ))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_explorer_context_menu(cx);
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id("btn-sidebar-ai-cfg")
                                            .w(px(26.0))
                                            .h(px(26.0))
                                            .rounded(px(7.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .bg(Theme::bg_card())
                                            .border_1()
                                            .border_color(Theme::border_subtle())
                                            .hover(|s| s.bg(Theme::bg_card_hover()))
                                            .child(ui_icon(
                                                UiIcon::Settings,
                                                13.0,
                                                if self.config.ai.is_ready() {
                                                    Theme::text_secondary()
                                                } else {
                                                    Theme::status_waiting()
                                                },
                                            ))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.open_ai_settings(cx);
                                            })),
                                    ),
                            ),
                    ),
            )
    }

}
