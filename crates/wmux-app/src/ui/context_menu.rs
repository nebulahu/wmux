use crate::ui::app_view::{PaneContextMenu, WmuxApp};
use crate::ui::theme::Theme;
use crate::ui::win32_window;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use wmux_protocol::ipc::ClientRequest;

impl WmuxApp {
    pub(crate) fn render_context_menu(
        &self,
        menu: &PaneContextMenu,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let vp = window.viewport_size();
        let max_x = (f32::from(vp.width) - 210.0).max(8.0);
        let max_y = (f32::from(vp.height) - 38.0 - 240.0).max(8.0);
        let x = px(f32::from(menu.position.x).clamp(8.0, max_x));
        let y = px((f32::from(menu.position.y) - 38.0).clamp(8.0, max_y));

        let pane_id = menu.pane_id;
        let has_selection = self.selection.is_some_and(|s| s.start != s.end);
        let url_opt = menu.url.clone();
        let selected_for_ai = self.extract_selected_text();
        let pane_cwd = self.pane_info(pane_id).and_then(|p| p.cwd.clone());
        let is_ai_open = self.ai.sidebar_open;

        let menu_item = |id: &'static str, label: &'static str, accent: bool| {
            div()
                .id(id)
                .w_full()
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(5.0))
                .cursor_pointer()
                .hover(|s| s.bg(Theme::bg_card_active()))
                .font_family("Microsoft YaHei UI")
                .text_xs()
                .text_color(if accent {
                    Theme::accent_blue()
                } else {
                    Theme::text_primary()
                })
                .child(label)
        };

        div()
            .id("pane-context-menu-backdrop")
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.context_menu = None;
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.context_menu = None;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("pane-context-menu")
                    .absolute()
                    .left(x)
                    .top(y)
                    .w(px(210.0))
                    .p(px(5.0))
                    .rounded(px(8.0))
                    .bg(Theme::bg_modal())
                    .border_1()
                    .border_color(Theme::border_kbd())
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_up(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .when(has_selection, |el| {
                        el.child(
                            menu_item("ctx-copy", "复制选中内容 (Ctrl+Shift+C)", true).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.copy_active_selection(cx);
                                }),
                            ),
                        )
                    })
                    .child(
                        menu_item("ctx-paste", "粘贴剪贴板 (Ctrl+Shift+V)", false).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.paste_from_clipboard(cx);
                            }),
                        ),
                    )
                    .when_some(url_opt, |el, target_url| {
                        el.child(
                            menu_item("ctx-open-url", "在浏览器中打开链接", true).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.context_menu = None;
                                    if win32_window::open_external_url(&target_url) {
                                        this.show_toast("✓ 已在浏览器中打开链接", cx);
                                    }
                                }),
                            ),
                        )
                    })
                    .when_some(selected_for_ai, |el, sel_txt| {
                        el.child(
                            menu_item("ctx-ask-ai", "✦ 让 AI 分析选中内容", false).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.ask_ai_about_selection(pane_id, sel_txt.clone(), cx);
                                }),
                            ),
                        )
                    })
                    .child(div().h(px(1.0)).my(px(2.0)).bg(Theme::border_subtle()))
                    .child(
                        menu_item("ctx-search-pane", "搜索当前终端历史 (Ctrl+Shift+F)", false)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.context_menu = None;
                                this.open_pane_search(cx);
                            })),
                    )
                    .child(
                        menu_item("ctx-cmd-palette", "打开全局命令面板 (Ctrl+Shift+P)", false)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.context_menu = None;
                                this.open_command_palette(cx);
                            })),
                    )
                    .when(self.active_tab_pane_ids().len() >= 2, |el| {
                        let in_bcast = self.broadcast_panes.contains(&pane_id);
                        el.child(
                            menu_item(
                                "ctx-toggle-pane-bcast",
                                if in_bcast {
                                    "📡 将此分屏移出广播输入"
                                } else {
                                    "📡 将此分屏加入广播输入"
                                },
                                false,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.toggle_pane_in_broadcast(pane_id, cx);
                            })),
                        )
                    })
                    .child(
                        menu_item("ctx-new-tab-here", "在此目录新建独立 Tab", false).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.bridge.send(ClientRequest::CreateTab {
                                    workspace_id: this.active_workspace().map(|w| w.id),
                                    title: None,
                                    cwd: pane_cwd.clone(),
                                    shell_profile_id: this.current_shell_profile_id(),
                                });
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        menu_item(
                            "ctx-toggle-ai",
                            if is_ai_open {
                                "收起右侧 AI 智能体"
                            } else {
                                "✦ 打开右侧 AI 智能体"
                            },
                            false,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.context_menu = None;
                            this.ai.toggle_sidebar();
                            cx.notify();
                        })),
                    ),
            )
    }
}
