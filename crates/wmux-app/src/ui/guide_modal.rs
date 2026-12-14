use crate::config::AppConfig;
use crate::ui::app_view::{SystemIntegrationState, WmuxApp};
use crate::ui::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    ScrollWheelEvent, SharedString, StatefulInteractiveElement, Styled, div, px,
};

struct ShortcutRow {
    label: &'static str,
    keys: String,
    secondary: Option<&'static str>,
}

fn render_kbd(text: impl Into<SharedString>, mono_font: &str) -> impl IntoElement {
    crate::ui::primitives::kbd_chip(text, SharedString::from(mono_font.to_string()))
}

fn render_shortcut_row(row: ShortcutRow, mono_font: &str) -> impl IntoElement {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .py(px(4.0))
        .border_b_1()
        .border_color(Theme::border_subtle())
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_xs()
                .text_color(Theme::text_primary())
                .child(row.label),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .flex_shrink_0()
                .when_some(row.secondary, |el, alt| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(Theme::text_muted())
                            .whitespace_nowrap()
                            .child(alt),
                    )
                })
                .child(render_kbd(row.keys, mono_font)),
        )
}

fn render_shortcut_group(
    title: &'static str,
    rows: Vec<ShortcutRow>,
    mono_font: &str,
) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(Theme::bg_card())
        .border_1()
        .border_color(Theme::border_subtle())
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .pb(px(4.0))
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(Theme::accent_blue())
                .child(title),
        )
        .children(rows.into_iter().map(|r| render_shortcut_row(r, mono_font)))
}

fn render_info_card(title: &'static str, bullets: &[&'static str]) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(Theme::bg_card())
        .border_1()
        .border_color(Theme::border_subtle())
        .flex()
        .flex_col()
        .gap(px(5.0))
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(Theme::text_primary())
                .child(title),
        )
        .children(bullets.iter().map(|line| {
            div()
                .text_xs()
                .text_color(Theme::text_secondary())
                .child(*line)
        }))
}

fn focus_direction_label(config: &AppConfig) -> String {
    let custom = ["focus_left", "focus_right", "focus_up", "focus_down"]
        .iter()
        .any(|k| config.keybindings.contains_key(*k));
    if !custom {
        "Alt+↑↓←→".to_string()
    } else {
        format!(
            "{} / {} / {} / {}",
            config.shortcut_label("focus_left", "alt+left"),
            config.shortcut_label("focus_right", "alt+right"),
            config.shortcut_label("focus_up", "alt+up"),
            config.shortcut_label("focus_down", "alt+down"),
        )
    }
}

pub fn render_guide_modal(
    config: &AppConfig,
    system: &SystemIntegrationState,
    cx: &mut Context<WmuxApp>,
) -> impl IntoElement {
    let user_path_installed = system.user_path_installed;
    let explorer_menu_installed = system.explorer_menu_installed;
    let available_update = system.available_update.as_ref();
    let update_installing = system.update_installing;
    let mono_font = config.font_family.as_str();
    let toggle_help_key = config.shortcut_label("toggle_help", "ctrl+shift+h");
    let tmux_status = match config.tmux_prefix_label() {
        Some(prefix) => format!("tmux 前缀已启用：{prefix}"),
        None => "tmux 前缀未启用（可在 config.toml 设置 tmux_prefix = \"ctrl-b\"）".to_string(),
    };
    let tmux_enabled = config.tmux_prefix_label().is_some();
    let config_path_display = AppConfig::config_path().to_string_lossy().into_owned();
    let suppress_next_startup = !config.show_guide_on_startup;

    let left_shortcuts = vec![
        ShortcutRow {
            label: "向右分屏",
            keys: config.shortcut_label("split_right", "ctrl+shift+d"),
            secondary: Some("Prefix %"),
        },
        ShortcutRow {
            label: "向下分屏",
            keys: config.shortcut_label("split_down", "ctrl+shift+e"),
            secondary: Some("Prefix \""),
        },
        ShortcutRow {
            label: "新建 Tab",
            keys: config.shortcut_label("new_tab", "ctrl+shift+t"),
            secondary: Some("Prefix c"),
        },
        ShortcutRow {
            label: "新建 Workspace",
            keys: config.shortcut_label("new_workspace", "ctrl+shift+n"),
            secondary: None,
        },
        ShortcutRow {
            label: "关闭当前 Pane",
            keys: config.shortcut_label("close_pane", "ctrl+shift+w"),
            secondary: Some("Prefix x"),
        },
        ShortcutRow {
            label: "缩放 / 还原当前 Pane",
            keys: config.shortcut_label("toggle_zoom", "ctrl+shift+z"),
            secondary: Some("Prefix z"),
        },
        ShortcutRow {
            label: "搜索终端历史",
            keys: config.shortcut_label("find_in_pane", "ctrl+shift+f"),
            secondary: Some("Prefix /"),
        },
        ShortcutRow {
            label: "全局命令面板",
            keys: config.shortcut_label("command_palette", "ctrl+shift+p"),
            secondary: Some("Prefix :"),
        },
        ShortcutRow {
            label: "多 Pane 广播输入",
            keys: config.shortcut_label("toggle_broadcast", "ctrl+alt+b"),
            secondary: Some("同步多窗格"),
        },
    ];

    let right_shortcuts = vec![
        ShortcutRow {
            label: "切换相邻 Pane 焦点",
            keys: focus_direction_label(config),
            secondary: Some("Prefix 方向键"),
        },
        ShortcutRow {
            label: "切换顶部 Tab",
            keys: config.shortcut_label("next_tab", "ctrl+tab"),
            secondary: Some("Shift 反向"),
        },
        ShortcutRow {
            label: "切换当前 Tab 工作区",
            keys: "Alt+1..9".to_string(),
            secondary: Some("Prefix 1..9"),
        },
        ShortcutRow {
            label: "折叠 / 展开左侧边栏",
            keys: config.shortcut_label("toggle_sidebar", "ctrl+shift+b"),
            secondary: None,
        },
        ShortcutRow {
            label: "复制选中文本",
            keys: config.shortcut_label("copy", "ctrl+shift+c"),
            secondary: Some("或悬浮复制"),
        },
        ShortcutRow {
            label: "粘贴剪贴板",
            keys: config.shortcut_label("paste", "ctrl+shift+v"),
            secondary: Some("或右键菜单"),
        },
        ShortcutRow {
            label: "右侧 AI 智能体",
            keys: config.shortcut_label("toggle_ai_agent", "ctrl+shift+i"),
            secondary: Some("多轮编排"),
        },
        ShortcutRow {
            label: "切换 Blocks / 经典流",
            keys: config.shortcut_label("toggle_block_mode", "ctrl+shift+k"),
            secondary: Some("Warp 块卡片"),
        },
        ShortcutRow {
            label: "跨 Block 卡片选择",
            keys: format!(
                "{} / {}",
                config.shortcut_label("select_prev_block", "ctrl+up"),
                config.shortcut_label("select_next_block", "ctrl+down"),
            ),
            secondary: Some("Space 折叠 / i 问 AI"),
        },
        ShortcutRow {
            label: "进程与 Agent 总控台",
            keys: config.shortcut_label("toggle_mission_control", "ctrl+shift+m"),
            secondary: Some("跨 Tab 启停"),
        },
        ShortcutRow {
            label: "打开 / 关闭本说明",
            keys: toggle_help_key.clone(),
            secondary: Some("Prefix ?"),
        },
    ];

    div()
        .id("guide-backdrop")
        .absolute()
        .inset_0()
        .bg(Theme::overlay_backdrop())
        .flex()
        .items_center()
        .justify_center()
        .p(px(20.0))
        .font_family(Theme::UI_FONT_FAMILY)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_guide(window, cx);
                cx.stop_propagation();
            }),
        )
        .on_scroll_wheel(|_: &ScrollWheelEvent, _, cx| {
            cx.stop_propagation();
        })
        .child(
            div()
                .id("guide-card")
                .w_full()
                .max_w(px(860.0))
                .max_h_full()
                .bg(Theme::bg_modal())
                .border_1()
                .border_color(Theme::border_focus())
                .rounded(px(12.0))
                .overflow_hidden()
                .flex()
                .flex_col()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(|_, _, cx| {
                    cx.stop_propagation();
                })
                // Header
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(18.0))
                        .py(px(14.0))
                        .bg(Theme::bg_titlebar())
                        .border_b_1()
                        .border_color(Theme::border_subtle())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .px(px(7.0))
                                                .py(px(2.0))
                                                .rounded(px(5.0))
                                                .bg(Theme::accent_blue())
                                                .text_color(Theme::bg_canvas())
                                                .text_xs()
                                                .font_weight(FontWeight::BOLD)
                                                .child("wmux"),
                                        )
                                        .child(
                                            div()
                                                .text_base()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(Theme::text_primary())
                                                .child("使用说明与快捷键速查"),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(Theme::text_secondary())
                                        .child(
                                            "Windows 原生 GPU 终端工作台 · AI 意图助手与多项目分屏，关闭窗口自动保存布局并清理全部后台进程",
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-guide-close")
                                .w(px(28.0))
                                .h(px(28.0))
                                .rounded(px(6.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_color(Theme::text_secondary())
                                .hover(|s| {
                                    s.bg(Theme::bg_card_hover())
                                        .text_color(Theme::status_error())
                                })
                                .child("×")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_guide(window, cx);
                                    cx.stop_propagation();
                                })),
                        ),
                )
                // Scrollable body
                .child(
                    div()
                        .id("guide-scroll-body")
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_y_scroll()
                        .child(
                            div()
                                .w_full()
                                .p(px(16.0))
                                .flex()
                                .flex_col()
                                .gap(px(12.0))
                        // Section 1 header: Shortcuts + tmux prefix status
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(Theme::text_secondary())
                                        .child("常用快捷键"),
                                )
                                .child(
                                    div()
                                        .px(px(8.0))
                                        .py(px(2.0))
                                        .rounded(px(5.0))
                                        .bg(Theme::bg_card())
                                        .border_1()
                                        .border_color(if tmux_enabled {
                                            Theme::status_completed()
                                        } else {
                                            Theme::border_subtle()
                                        })
                                        .text_xs()
                                        .text_color(if tmux_enabled {
                                            Theme::status_completed()
                                        } else {
                                            Theme::text_muted()
                                        })
                                        .child(tmux_status),
                                ),
                        )
                        // Shortcut columns
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(render_shortcut_group(
                                    "分屏与工作区管理",
                                    left_shortcuts,
                                    mono_font,
                                ))
                                .child(render_shortcut_group(
                                    "导航、编辑与界面",
                                    right_shortcuts,
                                    mono_font,
                                )),
                        )
                        // Mouse & Daemon cards
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(render_info_card(
                                    "鼠标与界面操作",
                                    &[
                                        "• 左键拖拽选中终端内容，右键直接粘贴，滚轮回看历史输出",
                                        "• 拖拽 Pane 中间分割线可实时调整分屏比例",
                                        "• 点击左下角 Shell 按钮切换新建会话使用的终端（PowerShell / CMD / Git Bash / WSL）",
                                    ],
                                ))
                                .child(render_info_card(
                                    "进程清理与工作区快照",
                                    &[
                                        "• 关闭软件窗口时自动保存目录与标签骨架快照，并彻底关闭后台会话进程及全部子终端进程树",
                                        "• 下次打开 wmux 自动恢复之前的标签、工作区与路径（按需惰性拉起终端）",
                                        "• 若需关窗口后台保活，可在 config.toml 设置 keep_daemon_on_close = true",
                                    ],
                                )),
                        )
                        // Config & CLI bar
                        .child(
                            div()
                                .p(px(12.0))
                                .rounded(px(8.0))
                                .bg(Theme::bg_card())
                                .border_1()
                                .border_color(Theme::border_subtle())
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(Theme::text_primary())
                                                .whitespace_nowrap()
                                                .child("配置文件"),
                                        )
                                        .child(
                                            div()
                                                .font_family(SharedString::from(
                                                    mono_font.to_string(),
                                                ))
                                                .text_xs()
                                                .text_color(Theme::accent_blue())
                                                .child(config_path_display),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(Theme::text_secondary())
                                        .child(
                                            "可在配置文件中自定义字体、默认目录 default_cwd、快捷键以及 tmux_prefix 前缀模式。",
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(Theme::text_primary())
                                                .whitespace_nowrap()
                                                .child("常用 CLI"),
                                        )
                                        .child(
                                            div()
                                                .font_family(SharedString::from(
                                                    mono_font.to_string(),
                                                ))
                                                .text_xs()
                                                .text_color(Theme::text_muted())
                                                .child(
                                                    "wmux update  ·  wmux setup-path  ·  wmux up  ·  wmux workspace new --worktree feat/x",
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .pt(px(4.0))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .flex_wrap()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .id("btn-guide-setup-path")
                                                .px(px(10.0))
                                                .py(px(4.0))
                                                .rounded(px(5.0))
                                                .cursor_pointer()
                                                .bg(Theme::bg_sidebar())
                                                .border_1()
                                                .border_color(if user_path_installed {
                                                    Theme::status_completed()
                                                } else {
                                                    Theme::accent_blue()
                                                })
                                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                                .text_xs()
                                                .text_color(if user_path_installed {
                                                    Theme::status_completed()
                                                } else {
                                                    Theme::accent_blue()
                                                })
                                                .child(if user_path_installed {
                                                    "✓ 用户 PATH 已配置（点击移除）"
                                                } else {
                                                    "+ 一键配置用户 PATH (wmux setup-path)"
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_user_path(cx);
                                                    cx.stop_propagation();
                                                })),
                                        )
                                        .child(
                                            div()
                                                .id("btn-guide-ctx-menu")
                                                .px(px(10.0))
                                                .py(px(4.0))
                                                .rounded(px(5.0))
                                                .cursor_pointer()
                                                .bg(Theme::bg_sidebar())
                                                .border_1()
                                                .border_color(if explorer_menu_installed {
                                                    Theme::status_completed()
                                                } else {
                                                    Theme::border_subtle()
                                                })
                                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                                .text_xs()
                                                .text_color(if explorer_menu_installed {
                                                    Theme::status_completed()
                                                } else {
                                                    Theme::text_secondary()
                                                })
                                                .child(if explorer_menu_installed {
                                                    "✓ 右键菜单已注册"
                                                } else {
                                                    "+ 注册目录右键菜单"
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_explorer_context_menu(cx);
                                                    cx.stop_propagation();
                                                })),
                                        )
                                        .child(
                                            div()
                                                .id("btn-guide-check-update")
                                                .px(px(10.0))
                                                .py(px(4.0))
                                                .rounded(px(5.0))
                                                .cursor_pointer()
                                                .bg(Theme::bg_sidebar())
                                                .border_1()
                                                .border_color(if available_update.is_some() {
                                                    Theme::status_waiting()
                                                } else {
                                                    Theme::border_subtle()
                                                })
                                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                                .text_xs()
                                                .text_color(if available_update.is_some() {
                                                    Theme::status_waiting()
                                                } else {
                                                    Theme::text_secondary()
                                                })
                                                .child(if update_installing {
                                                    "⟳ 正在下载并安装更新…".to_string()
                                                } else {
                                                    match available_update {
                                                        Some(u) => format!("↑ 一键升级至 {}", u.tag_name),
                                                        None => format!("检查更新 (v{})", env!("CARGO_PKG_VERSION")),
                                                    }
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.check_for_updates_manual(cx);
                                                    cx.stop_propagation();
                                                })),
                                        ),
                                ),
                        ),
                    ),
                )
                // Footer
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(18.0))
                        .py(px(12.0))
                        .bg(Theme::bg_titlebar())
                        .border_t_1()
                        .border_color(Theme::border_subtle())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .id("btn-guide-startup-toggle")
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_show_guide_on_startup(cx);
                                    cx.stop_propagation();
                                }))
                                .child(
                                    div()
                                        .w(px(15.0))
                                        .h(px(15.0))
                                        .rounded(px(4.0))
                                        .border_1()
                                        .border_color(if suppress_next_startup {
                                            Theme::accent_blue()
                                        } else {
                                            Theme::border_kbd()
                                        })
                                        .bg(if suppress_next_startup {
                                            Theme::accent_blue()
                                        } else {
                                            Theme::bg_card()
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(Theme::bg_canvas())
                                        .when(suppress_next_startup, |el| el.child("✓")),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(Theme::text_secondary())
                                        .child("下次打开窗口不再自动显示"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(12.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(Theme::text_muted())
                                        .child(format!(
                                            "可随时点击右上角「? 说明」或按 {toggle_help_key} 再次查看"
                                        )),
                                )
                                .child(
                                    div()
                                        .id("btn-guide-ok")
                                        .px(px(14.0))
                                        .py(px(6.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(Theme::accent_blue())
                                        .hover(|s| s.opacity(0.9))
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(Theme::bg_canvas())
                                        .child("开始使用 (Esc)")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_guide(window, cx);
                                            cx.stop_propagation();
                                        })),
                                ),
                        ),
                ),
        )
}
