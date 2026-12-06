use crate::config::AppAction;
use crate::ui::app_view::{ActiveReorderDrag, ReorderDragKind, WmuxApp};
use crate::ui::theme::Theme;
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
            .w(px(248.0))
            .h_full()
            .bg(Theme::bg_sidebar())
            .border_r_1()
            .border_color(Theme::border_subtle())
            .flex()
            .flex_col()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .p(px(10.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(px(4.0))
                            .pb(px(4.0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(Theme::text_muted())
                                    .child("WORKSPACES"),
                            )
                            .child(
                                div()
                                    .id("btn-new-ws")
                                    .px(px(8.0))
                                    .py(px(2.0))
                                    .rounded(px(5.0))
                                    .cursor_pointer()
                                    .bg(Theme::bg_card())
                                    .hover(|s| s.bg(Theme::bg_card_active()))
                                    .text_xs()
                                    .text_color(Theme::accent_blue())
                                    .child("+ New")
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
                        let is_active = Some(ws_id) == active_ws_id;
                        let is_drag_target = self.reorder_drag.is_some_and(|d| {
                            d.dragging
                                && matches!(d.kind, ReorderDragKind::Workspace { .. })
                                && d.hover_idx == idx
                        });
                        let short_cwd = format_compact_cwd(ws.cwd.as_deref());
                        let git_text = ws.git.as_ref().map(|g| {
                            if g.dirty {
                                format!("{}*", g.branch)
                            } else {
                                g.branch.clone()
                            }
                        });
                        let status_label = Theme::status_label(ws.agent_status);
                        let status_color = Theme::status_color(ws.agent_status);
                        let has_unread = ws.unread_count > 0;
                        let dormant = ws.dormant;

                        div()
                            .id(SharedString::from(format!("ws-{ws_id}")))
                            .p(px(9.0))
                            .rounded(px(8.0))
                            .cursor_pointer()
                            .bg(if is_active {
                                Theme::bg_card_active()
                            } else {
                                Theme::bg_card()
                            })
                            .border_1()
                            .border_color(if is_drag_target || has_unread {
                                Theme::accent_blue()
                            } else if is_active {
                                Theme::border_focus()
                            } else {
                                Theme::border_subtle()
                            })
                            .hover(|s| s.bg(Theme::bg_card_hover()))
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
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
                                            .when(idx < 9, |el| {
                                                el.child(
                                                    div()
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
                                                    .text_xs()
                                                    .text_color(Theme::text_muted())
                                                    .hover(|s| s.text_color(Theme::accent_blue()))
                                                    .child("✎")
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
                                                    .text_xs()
                                                    .text_color(Theme::text_muted())
                                                    .hover(|s| s.text_color(Theme::status_error()))
                                                    .child("×")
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
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .text_xs()
                                    .text_color(Theme::text_muted())
                                    .child(short_cwd)
                                    .when_some(git_text, |el, branch| {
                                        el.child(
                                            div()
                                                .px(px(5.0))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(Theme::bg_sidebar())
                                                .text_color(Theme::status_completed())
                                                .child(branch),
                                        )
                                    }),
                            )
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
                    .p(px(10.0))
                    .border_t_1()
                    .border_color(Theme::border_subtle())
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .when(self.active_workspace_has_project_config(), |el| {
                        el.child(
                            div()
                                .id("btn-run-project-wmux-toml")
                                .px(px(8.0))
                                .py(px(5.0))
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .border_1()
                                .border_color(Theme::accent_blue())
                                .hover(|s| s.bg(Theme::accent_blue()).text_color(Theme::bg_canvas()))
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(Theme::accent_blue())
                                .child("⚡ 检测到 .wmux.toml · 一键编排")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_project_orchestration(None, cx);
                                })),
                        )
                    })
                    .child(
                        div()
                            .id("btn-cycle-shell")
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(Theme::bg_card())
                            .hover(|s| s.bg(Theme::bg_card_hover()))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .child(div().text_color(Theme::text_muted()).child("Shell"))
                            .child(div().text_color(Theme::text_primary()).child(shell_label))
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
                            .id("btn-explorer-menu")
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(Theme::bg_card())
                            .hover(|s| s.bg(Theme::bg_card_hover()))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .font_family("Microsoft YaHei UI")
                            .text_xs()
                            .child(div().text_color(Theme::text_muted()).child("目录右键菜单"))
                            .child(
                                div()
                                    .text_color(if self.explorer_menu_installed {
                                        Theme::status_completed()
                                    } else {
                                        Theme::accent_blue()
                                    })
                                    .child(if self.explorer_menu_installed {
                                        "已启用"
                                    } else {
                                        "点击注册"
                                    }),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_explorer_context_menu(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-sidebar-ai-cfg")
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(Theme::bg_card())
                            .hover(|s| s.bg(Theme::bg_card_hover()))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .font_family("Microsoft YaHei UI")
                            .text_xs()
                            .child(div().text_color(Theme::text_muted()).child("AI 终端助手"))
                            .child(
                                div()
                                    .text_color(if self.config.ai.is_ready() {
                                        Theme::accent_blue()
                                    } else {
                                        Theme::status_waiting()
                                    })
                                    .child(if self.config.ai.is_ready() {
                                        self.config.ai.model.clone()
                                    } else {
                                        "点击配置".to_string()
                                    }),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_ai_settings(cx);
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if self.connection_error.is_some() {
                                Theme::status_error()
                            } else {
                                Theme::text_muted()
                            })
                            .child(match &self.connection_error {
                                Some(err) => format!("Daemon disconnected: {err}"),
                                None => format!("daemon alive · {running_panes} active"),
                            }),
                    ),
            )
    }

}

pub(crate) fn format_compact_cwd(cwd: Option<&str>) -> String {
    let Some(raw) = cwd else {
        return "~".to_string();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "~".to_string();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 26 {
        return trimmed.to_string();
    }
    let tail: String = chars[chars.len() - 24..].iter().collect();
    format!("…{tail}")
}
