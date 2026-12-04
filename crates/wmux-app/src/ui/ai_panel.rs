pub use crate::ui::ai_session::*;
pub use crate::ui::ai_settings_modal::*;

use crate::ai::{
    DetectedTerminalError, MarkdownSegment, RiskLevel, split_markdown_segments,
};
use crate::ai_tools::DiffLineKind;
use crate::config::AiConfig;
use crate::ui::app_view::WmuxApp;
use crate::ui::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, CursorStyle, FontWeight, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use wmux_protocol::model::{PaneId, PaneInfo, WorkspaceId};

/// Renders the lightweight `💡 检测到命令异常` banner at the bottom of a terminal pane when an error
/// is detected. Pure Shell input remains completely untouched.
pub fn render_pane_error_banner(
    pane_id: PaneId,
    ai: &AiAssistantController,
    detected_error: Option<&DetectedTerminalError>,
    cx: &mut Context<WmuxApp>,
) -> Option<gpui::AnyElement> {
    let det = detected_error.filter(|det| {
        ai.dismissed_errors.get(&pane_id).map(String::as_str) != Some(det.summary_line.as_str())
    })?;

    let err_summary = det.summary_line.clone();
    let err_summary_dismiss = det.summary_line.clone();
    let snippet = det.context_snippet.clone();

    Some(
        div()
            .w_full()
            .px(px(10.0))
            .py(px(5.0))
            .bg(Theme::bg_card())
            .border_t_1()
            .border_color(Theme::border_subtle())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .font_family("Microsoft YaHei UI")
                    .text_xs()
                    .child(div().text_color(Theme::status_waiting()).child("💡"))
                    .child(
                        div()
                            .text_color(Theme::text_secondary())
                            .whitespace_nowrap()
                            .child(format!("检测到命令异常: {err_summary}")),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-ai-diag-{pane_id}")))
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .bg(Theme::bg_card_active())
                            .border_1()
                            .border_color(Theme::accent_blue())
                            .hover(|s| s.bg(Theme::accent_blue()).text_color(Theme::bg_canvas()))
                            .font_family("Microsoft YaHei UI")
                            .text_xs()
                            .text_color(Theme::accent_blue())
                            .child("✦ AI 诊断修复")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.diagnose_pane_error(
                                    pane_id,
                                    err_summary.clone(),
                                    snippet.clone(),
                                    cx,
                                );
                            })),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-ai-diag-close-{pane_id}")))
                            .px(px(4.0))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(Theme::text_muted())
                            .hover(|s| s.text_color(Theme::text_primary()))
                            .child("×")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.ai
                                    .dismissed_errors
                                    .insert(pane_id, err_summary_dismiss.clone());
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element(),
    )
}

/// Renders the unified, resizable right-hand AI Workspace Agent sidebar.
#[allow(clippy::too_many_arguments)]
pub fn render_ai_sidebar(
    ws_id: Option<WorkspaceId>,
    ws_name: Option<&str>,
    active_pane: Option<&PaneInfo>,
    ai: &AiAssistantController,
    ai_cfg: &AiConfig,
    mono_font: &str,
    cursor_visible: bool,
    cx: &mut Context<WmuxApp>,
) -> impl IntoElement {
    let width = ai.sidebar_width.clamp(280.0, 640.0);
    let session = ws_id.and_then(|id| ai.session(id));
    let is_running = session.is_some_and(|s| s.is_running());
    let attach_screen = session.is_some_and(|s| s.attach_screen);
    let auto_safe = ai_cfg.auto_approve_safe;
    let active_pane_id = active_pane.map(|p| p.id);
    let target_badge = match active_pane {
        Some(p) => format!("#{} · {}", p.id.short(), p.shell.name),
        None => "无活动分屏".to_string(),
    };

    let cur = ai.cursor.min(ai.input.chars().count());
    let byte_idx = char_to_byte(&ai.input, cur);
    let before = ai.input[..byte_idx].to_string();
    let after = ai.input[byte_idx..].to_string();
    let preedit = ai.ime_preedit.clone().unwrap_or_default();

    let mono_shared = SharedString::from(mono_font.to_string());

    div()
        .id("ai-right-sidebar")
        .h_full()
        .w(px(width))
        .flex_shrink_0()
        .bg(Theme::bg_sidebar())
        .border_l_1()
        .border_color(Theme::border_subtle())
        .relative()
        .flex()
        .flex_row()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        // 1. Left-edge drag resize handle (`280px ..= 640px`)
        .child(
            div()
                .id("ai-sidebar-resize-handle")
                .w(px(5.0))
                .h_full()
                .cursor(CursorStyle::ResizeLeftRight)
                .hover(|s| s.bg(Theme::accent_blue()))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                        this.ai.resizing_sidebar =
                            Some((f32::from(ev.position.x), this.ai.sidebar_width));
                        cx.stop_propagation();
                    }),
                ),
        )
        // 2. Main vertical content column
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .font_family("Microsoft YaHei UI")
                // Header toolbar
                .child(
                    div()
                        .h(px(34.0))
                        .px(px(10.0))
                        .border_b_1()
                        .border_color(Theme::border_subtle())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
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
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(Theme::accent_blue())
                                        .whitespace_nowrap()
                                        .child("✦ AI 智能体"),
                                )
                                .when_some(ws_name.map(ToString::to_string), |el, name| {
                                    el.child(
                                        div()
                                            .px(px(5.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(Theme::bg_card())
                                            .text_xs()
                                            .text_color(Theme::text_muted())
                                            .whitespace_nowrap()
                                            .child(name),
                                    )
                                }),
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
                                        .id("btn-ai-toggle-auto-safe")
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .cursor_pointer()
                                        .bg(if auto_safe {
                                            Theme::bg_card_active()
                                        } else {
                                            Theme::bg_card()
                                        })
                                        .border_1()
                                        .border_color(if auto_safe {
                                            Theme::status_completed()
                                        } else {
                                            Theme::border_subtle()
                                        })
                                        .text_xs()
                                        .text_color(if auto_safe {
                                            Theme::status_completed()
                                        } else {
                                            Theme::text_muted()
                                        })
                                        .child(if auto_safe { "自动只读" } else { "全手动" })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_ai_auto_approve_safe(cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .id("btn-ai-new-chat")
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .cursor_pointer()
                                        .bg(Theme::bg_card())
                                        .hover(|s| {
                                            s.bg(Theme::bg_card_hover())
                                                .text_color(Theme::text_primary())
                                        })
                                        .text_xs()
                                        .text_color(Theme::text_secondary())
                                        .child("+ 新对话")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.clear_active_ai_conversation(cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .id("btn-ai-open-settings")
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .cursor_pointer()
                                        .bg(Theme::bg_card())
                                        .hover(|s| {
                                            s.bg(Theme::bg_card_hover())
                                                .text_color(Theme::accent_blue())
                                        })
                                        .text_xs()
                                        .text_color(if ai_cfg.is_ready() {
                                            Theme::text_secondary()
                                        } else {
                                            Theme::status_waiting()
                                        })
                                        .child("⚙")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.open_ai_settings(cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .id("btn-ai-close-sidebar")
                                        .px(px(5.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(Theme::text_muted())
                                        .hover(|s| s.text_color(Theme::status_error()))
                                        .child("×")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.ai.sidebar_open = false;
                                            this.ai.input_focused = false;
                                            window.focus(&this.focus_handle);
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                // Model Profile quick-switcher bar (always shows active model + protocol; clicks cycle profiles or open settings)
                .child(
                    div()
                        .px(px(10.0))
                        .py(px(4.0))
                        .border_b_1()
                        .border_color(Theme::border_subtle())
                        .bg(Theme::bg_titlebar())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .text_xs()
                        .child({
                            let eff = ai_cfg.effective_config();
                            let active_label = ai_cfg.active_display_label();
                            let has_profiles = !ai_cfg.profiles.is_empty();
                            div()
                                .id("btn-ai-switch-profile")
                                .min_w_0()
                                .overflow_hidden()
                                .px(px(6.0))
                                .py(px(1.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card())
                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .text_color(Theme::accent_blue())
                                        .whitespace_nowrap()
                                        .child(if has_profiles {
                                            format!("⇄ {active_label}")
                                        } else {
                                            active_label
                                        }),
                                )
                                .child(
                                    div()
                                        .text_color(Theme::text_muted())
                                        .whitespace_nowrap()
                                        .child(format!("· {}", eff.protocol.label())),
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cycle_ai_profile(cx);
                                }))
                        })
                        .when(!ai_cfg.profiles.is_empty(), |el| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(Theme::text_muted())
                                    .child(format!("{} 配置", ai_cfg.profiles.len() + 1)),
                            )
                        }),
                )
                // Model unconfigured notice banner
                .when(!ai_cfg.is_ready(), |el| {
                    el.child(
                        div()
                            .px(px(10.0))
                            .py(px(6.0))
                            .bg(Theme::bg_card())
                            .border_b_1()
                            .border_color(Theme::status_waiting())
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .child(
                                div()
                                    .text_color(Theme::status_waiting())
                                    .child("尚未配置 API Key 或本地模型"),
                            )
                            .child(
                                div()
                                    .id("btn-cfg-ai-banner")
                                    .px(px(7.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .bg(Theme::accent_blue())
                                    .text_color(Theme::bg_canvas())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("立即配置")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_ai_settings(cx);
                                    })),
                            ),
                    )
                })
                // Scrollable timeline body
                .child(
                    div()
                        .id("ai-chat-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&ai.scroll_handle)
                        .p(px(10.0))
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .when(
                            session.is_none_or(|s| s.display_items.is_empty()),
                            |el| el.child(render_empty_welcome_card(ai_cfg, cx)),
                        )
                        .when_some(session, |el, sess| {
                            let items: Vec<(usize, AgentDisplayItem)> =
                                sess.display_items.iter().cloned().enumerate().collect();
                            el.children(items.into_iter().map(|(idx, item)| {
                                render_timeline_item(
                                    ws_id,
                                    idx,
                                    item,
                                    active_pane_id,
                                    &mono_shared,
                                    cx,
                                )
                            }))
                        }),
                )
                // Pending Approval / Step-Limit Pause Card
                .when_some(
                    session.and_then(|s| s.pending_action.clone()),
                    |el, pending| {
                        el.child(render_pending_action_card(
                            pending,
                            &mono_shared,
                            cx,
                        ))
                    },
                )
                // Active Run Progress / Command Wait Control Bar
                .when_some(session.and_then(|s| s.active_run.as_ref()), |el, run| {
                    let eff_model = ai_cfg.effective_config().model;
                    el.child(render_active_run_bar(run, &eff_model, cx))
                })
                // One-click AI File Patch Undo Bar
                .when_some(
                    session.and_then(|s| {
                        s.undo_stack.last().map(|u| (u.label.clone(), s.undo_stack.len()))
                    }),
                    |el, (label, count)| {
                        el.child(
                            div()
                                .px(px(10.0))
                                .py(px(4.0))
                                .border_t_1()
                                .border_color(Theme::border_subtle())
                                .bg(Theme::bg_card())
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(6.0))
                                .text_xs()
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_color(Theme::text_secondary())
                                        .child(format!("已修改: {label}（可撤回 {count} 项）")),
                                )
                                .child(
                                    div()
                                        .id("btn-ai-undo-patch")
                                        .flex_shrink_0()
                                        .px(px(7.0))
                                        .py(px(1.5))
                                        .rounded(px(4.0))
                                        .cursor_pointer()
                                        .bg(Theme::bg_card_active())
                                        .hover(|s| s.bg(Theme::bg_card_hover()))
                                        .text_color(Theme::status_waiting())
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child("↶ 撤回最近修改")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.undo_last_ai_file_patch(cx);
                                        })),
                                ),
                        )
                    },
                )
                // Bottom Input Dock
                .child(
                    div()
                        .p(px(8.0))
                        .border_t_1()
                        .border_color(Theme::border_subtle())
                        .bg(Theme::bg_titlebar())
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        // Context & target pane bar
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(6.0))
                                .text_xs()
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_color(Theme::text_muted())
                                        .whitespace_nowrap()
                                        .child(format!("焦点: {target_badge}")),
                                )
                                .child(
                                    div()
                                        .id("btn-ai-attach-screen")
                                        .flex_shrink_0()
                                        .px(px(7.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .cursor_pointer()
                                        .bg(if attach_screen {
                                            Theme::bg_card_active()
                                        } else {
                                            Theme::bg_card()
                                        })
                                        .border_1()
                                        .border_color(if attach_screen {
                                            Theme::accent_blue()
                                        } else {
                                            Theme::border_subtle()
                                        })
                                        .text_color(if attach_screen {
                                            Theme::accent_blue()
                                        } else {
                                            Theme::text_secondary()
                                        })
                                        .child(if attach_screen {
                                            "✓ 已附带当前屏幕"
                                        } else {
                                            "+ 附带当前屏幕"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_ai_attach_screen(cx);
                                        })),
                                ),
                        )
                        // Text input + Submit / Stop button
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id("ai-sidebar-input-box")
                                        .flex_1()
                                        .min_w_0()
                                        .px(px(8.0))
                                        .py(px(6.0))
                                        .rounded(px(6.0))
                                        .cursor(CursorStyle::IBeam)
                                        .bg(if ai.input_focused && ai.selected_all {
                                            Theme::selection_bg()
                                        } else {
                                            Theme::bg_canvas()
                                        })
                                        .border_1()
                                        .border_color(if ai.input_focused {
                                            Theme::border_focus()
                                        } else {
                                            Theme::border_subtle()
                                        })
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .text_xs()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.ai.input_focused = true;
                                            this.search.input_focused = false;
                                            this.reset_cursor_blink_pub();
                                            window.focus(&this.focus_handle);
                                            cx.notify();
                                        }))
                                        .when(ai.input.is_empty() && preedit.is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .when(ai.input_focused && cursor_visible, |c| {
                                                        c.child(
                                                            div()
                                                                .w(px(2.0))
                                                                .h(px(14.0))
                                                                .mr(px(2.0))
                                                                .bg(Theme::accent_blue()),
                                                        )
                                                    })
                                                    .child(
                                                        div()
                                                            .text_color(Theme::text_muted())
                                                            .whitespace_nowrap()
                                                            .child("描述任务、排查报错或查询命令 (Enter 发送)..."),
                                                    ),
                                            )
                                        })
                                        .when(!ai.input.is_empty() || !preedit.is_empty(), |el| {
                                            el.child(
                                                div().text_color(Theme::text_primary()).child(before),
                                            )
                                            .when(!preedit.is_empty(), |p_el| {
                                                p_el.child(
                                                    div()
                                                        .px(px(2.0))
                                                        .bg(Theme::bg_card_active())
                                                        .text_color(Theme::accent_blue())
                                                        .child(preedit),
                                                )
                                            })
                                            .when(ai.input_focused && cursor_visible, |c| {
                                                c.child(
                                                    div()
                                                        .w(px(2.0))
                                                        .h(px(14.0))
                                                        .bg(Theme::accent_blue()),
                                                )
                                            })
                                            .child(div().text_color(Theme::text_primary()).child(after))
                                        }),
                                )
                                .child(if is_running {
                                    div()
                                        .id("btn-ai-stop")
                                        .flex_shrink_0()
                                        .px(px(10.0))
                                        .py(px(6.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(Theme::status_error())
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(Theme::bg_canvas())
                                        .child("■ 停止")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.stop_active_ai_run(cx);
                                        }))
                                        .into_any_element()
                                } else {
                                    div()
                                        .id("btn-ai-send")
                                        .flex_shrink_0()
                                        .px(px(10.0))
                                        .py(px(6.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(Theme::accent_blue())
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(Theme::bg_canvas())
                                        .child("发送")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let text = this.ai.input.trim().to_string();
                                            if !text.is_empty() {
                                                this.ai.input.clear();
                                                this.ai.cursor = 0;
                                                this.ai.selected_all = false;
                                                this.submit_ai_prompt(text, None, cx);
                                            }
                                        }))
                                        .into_any_element()
                                }),
                        ),
                ),
        )
}

fn render_empty_welcome_card(ai_cfg: &AiConfig, cx: &mut Context<WmuxApp>) -> impl IntoElement {
    let quick_prompts: [(&str, &str); 3] = [
        (
            "排查当前分屏报错",
            "请查看当前终端分屏最近的输出与报错信息，定位原因并给出修复方案。",
        ),
        (
            "检查项目结构与 Git 改动",
            "请浏览当前工作区目录结构与 Git 状态，简要概括当前项目与未提交改动。",
        ),
        (
            "分屏检查构建与测试",
            "请新建一个空闲分屏运行项目检查或测试命令，并汇总结果。",
        ),
    ];

    div()
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(Theme::bg_card())
        .border_1()
        .border_color(Theme::border_subtle())
        .flex()
        .flex_col()
        .gap(px(8.0))
        .text_xs()
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(Theme::text_primary())
                .child(format!(
                    "✦ 多分屏工作台智能体（{}）",
                    ai_cfg.effective_config().model
                )),
        )
        .child(
            div()
                .text_color(Theme::text_secondary())
                .child("支持多轮流式问答、只读探查项目代码/Git、自动读取终端输出以及跨分屏编排联调。只读探测默认自动执行，写操作与高危命令需您确认。"),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .children(quick_prompts.into_iter().enumerate().map(|(idx, (label, prompt))| {
                    let p_text = prompt.to_string();
                    div()
                        .id(SharedString::from(format!("ai-quick-prompt-{idx}")))
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(5.0))
                        .cursor_pointer()
                        .bg(Theme::bg_canvas())
                        .border_1()
                        .border_color(Theme::border_subtle())
                        .hover(|s| {
                            s.bg(Theme::bg_card_active())
                                .border_color(Theme::accent_blue())
                        })
                        .text_color(Theme::accent_blue())
                        .child(format!("→ {label}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.submit_ai_prompt(p_text.clone(), None, cx);
                        }))
                })),
        )
}

fn render_timeline_item(
    ws_id: Option<WorkspaceId>,
    item_idx: usize,
    item: AgentDisplayItem,
    active_pane_id: Option<PaneId>,
    mono_font: &SharedString,
    cx: &mut Context<WmuxApp>,
) -> gpui::AnyElement {
    match item {
        AgentDisplayItem::UserBubble {
            prompt,
            attached_screen,
        } => div()
            .w_full()
            .flex()
            .flex_col()
            .items_end()
            .child(
                div()
                    .max_w(px(520.0))
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .bg(Theme::bg_card_active())
                    .border_1()
                    .border_color(Theme::border_kbd())
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .text_xs()
                    .when(attached_screen, |el| {
                        el.child(
                            div()
                                .text_color(Theme::accent_blue())
                                .child("📎 已附带终端屏幕快照"),
                        )
                    })
                    .child(div().text_color(Theme::text_primary()).child(prompt)),
            )
            .into_any_element(),

        AgentDisplayItem::AssistantBubble {
            id,
            reasoning,
            reasoning_expanded,
            content,
            streaming,
        } => {
            let segments = split_markdown_segments(&content);
            let mono = mono_font.clone();
            div()
                .w_full()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(Theme::bg_card())
                .border_1()
                .border_color(Theme::border_subtle())
                .flex()
                .flex_col()
                .gap(px(6.0))
                .text_xs()
                .when(!reasoning.trim().is_empty(), |el| {
                    let reason_text = reasoning.trim().to_string();
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!("ai-reason-toggle-{id}-{item_idx}")))
                                    .cursor_pointer()
                                    .text_color(Theme::text_muted())
                                    .hover(|s| s.text_color(Theme::text_secondary()))
                                    .child(if reasoning_expanded {
                                        "▾ 思考过程（点击收起）"
                                    } else {
                                        "▸ 思考过程（点击展开）"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(wid) = ws_id
                                            && let Some(sess) = this.ai.sessions.get_mut(&wid)
                                            && let Some(AgentDisplayItem::AssistantBubble {
                                                reasoning_expanded: exp,
                                                ..
                                            }) = sess.display_items.get_mut(item_idx)
                                        {
                                            *exp = !*exp;
                                            cx.notify();
                                        }
                                    })),
                            )
                            .when(reasoning_expanded, |r_el| {
                                r_el.child(
                                    div()
                                        .p(px(7.0))
                                        .rounded(px(5.0))
                                        .bg(Theme::bg_canvas())
                                        .text_color(Theme::text_muted())
                                        .child(reason_text),
                                )
                            }),
                    )
                })
                .children(segments.into_iter().enumerate().map(|(seg_idx, seg)| match seg {
                    MarkdownSegment::Prose(prose) => div()
                        .text_color(Theme::text_primary())
                        .child(prose)
                        .into_any_element(),
                    MarkdownSegment::CodeBlock { language, code } => {
                        let code_run = code.clone();
                        let code_fill = code.clone();
                        let code_copy = code.clone();
                        let lang_label = if language.is_empty() {
                            "shell".to_string()
                        } else {
                            language
                        };
                        div()
                            .rounded(px(6.0))
                            .bg(Theme::bg_canvas())
                            .border_1()
                            .border_color(Theme::border_subtle())
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(
                                div()
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .bg(Theme::bg_titlebar())
                                    .border_b_1()
                                    .border_color(Theme::border_subtle())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_color(Theme::text_muted())
                                            .child(lang_label),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.0))
                                            .when_some(active_pane_id, |b_el, pid| {
                                                b_el.child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "code-run-{id}-{seg_idx}"
                                                        )))
                                                        .px(px(6.0))
                                                        .py(px(1.5))
                                                        .rounded(px(3.0))
                                                        .cursor_pointer()
                                                        .bg(Theme::bg_card_active())
                                                        .hover(|s| {
                                                            s.bg(Theme::accent_blue())
                                                                .text_color(Theme::bg_canvas())
                                                        })
                                                        .text_color(Theme::accent_blue())
                                                        .child("▶ 运行")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.send_command_to_pane(
                                                                    pid,
                                                                    &code_run,
                                                                    true,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "code-fill-{id}-{seg_idx}"
                                                        )))
                                                        .px(px(6.0))
                                                        .py(px(1.5))
                                                        .rounded(px(3.0))
                                                        .cursor_pointer()
                                                        .bg(Theme::bg_card_active())
                                                        .hover(|s| s.bg(Theme::bg_card_hover()))
                                                        .text_color(Theme::text_primary())
                                                        .child("⇥ 填入")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.ai.unfocus_input();
                                                                this.send_command_to_pane(
                                                                    pid,
                                                                    &code_fill,
                                                                    false,
                                                                    cx,
                                                                );
                                                                window.focus(&this.focus_handle);
                                                            },
                                                        )),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "code-copy-{id}-{seg_idx}"
                                                    )))
                                                    .px(px(6.0))
                                                    .py(px(1.5))
                                                    .rounded(px(3.0))
                                                    .cursor_pointer()
                                                    .bg(Theme::bg_card_active())
                                                    .hover(|s| s.bg(Theme::bg_card_hover()))
                                                    .text_color(Theme::text_secondary())
                                                    .child("复制")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.copy_text_with_toast(
                                                            code_copy.clone(),
                                                            cx,
                                                        );
                                                    })),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .p(px(8.0))
                                    .font_family(mono.clone())
                                    .text_color(Theme::status_waiting())
                                    .child(code),
                            )
                            .into_any_element()
                    }
                }))
                .when(streaming && content.is_empty() && reasoning.is_empty(), |el| {
                    el.child(
                        div()
                            .text_color(Theme::text_muted())
                            .child("正在连接模型生成回复..."),
                    )
                })
                .into_any_element()
        }

        AgentDisplayItem::ToolStep {
            call_id,
            name,
            summary,
            status,
            output_preview,
            expanded,
        } => {
            let (badge, color) = match status {
                ToolStepStatus::Running => ("执行中", Theme::status_running()),
                ToolStepStatus::AwaitingApproval => ("待确认", Theme::status_waiting()),
                ToolStepStatus::Completed => ("完成", Theme::status_completed()),
                ToolStepStatus::Rejected => ("已跳过", Theme::text_muted()),
                ToolStepStatus::Error => ("失败", Theme::status_error()),
            };
            let has_out = output_preview.as_ref().is_some_and(|s| !s.trim().is_empty());
            let mono = mono_font.clone();

            div()
                .w_full()
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(Theme::bg_canvas())
                .border_1()
                .border_color(Theme::border_subtle())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .text_xs()
                .child(
                    div()
                        .id(SharedString::from(format!("tool-step-{call_id}-{item_idx}")))
                        .when(has_out, |el| el.cursor_pointer())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !has_out {
                                return;
                            }
                            if let Some(wid) = ws_id
                                && let Some(sess) = this.ai.sessions.get_mut(&wid)
                                && let Some(AgentDisplayItem::ToolStep { expanded: exp, .. }) =
                                    sess.display_items.get_mut(item_idx)
                            {
                                *exp = !*exp;
                                cx.notify();
                            }
                        }))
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
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(Theme::accent_blue())
                                        .whitespace_nowrap()
                                        .child(format!("⚙ {name}")),
                                )
                                .child(
                                    div()
                                        .text_color(Theme::text_secondary())
                                        .whitespace_nowrap()
                                        .child(summary),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(color)
                                .child(if has_out {
                                    if expanded {
                                        format!("{badge} ▾")
                                    } else {
                                        format!("{badge} ▸")
                                    }
                                } else {
                                    badge.to_string()
                                }),
                        ),
                )
                .when_some(output_preview.filter(|_| expanded), |el, preview| {
                    let clipped: String = preview.lines().take(24).collect::<Vec<_>>().join("\n");
                    el.child(
                        div()
                            .p(px(6.0))
                            .rounded(px(4.0))
                            .bg(Theme::bg_sidebar())
                            .font_family(mono)
                            .text_color(Theme::text_secondary())
                            .child(clipped),
                    )
                })
                .into_any_element()
        }

        AgentDisplayItem::SystemNotice { text, is_error } => div()
            .w_full()
            .px(px(8.0))
            .py(px(5.0))
            .rounded(px(6.0))
            .bg(Theme::bg_card())
            .border_1()
            .border_color(if is_error {
                Theme::status_error()
            } else {
                Theme::border_subtle()
            })
            .text_xs()
            .text_color(if is_error {
                Theme::status_error()
            } else {
                Theme::status_waiting()
            })
            .child(text)
            .into_any_element(),
    }
}

fn render_pending_action_card(
    pending: PendingAgentAction,
    mono_font: &SharedString,
    cx: &mut Context<WmuxApp>,
) -> gpui::AnyElement {
    match pending {
        PendingAgentAction::Approval {
            target:
                ApprovalTarget::WritePatch {
                    patch,
                    warning,
                    risk,
                },
            ..
        } => {
            let (risk_badge, risk_color) = match risk {
                RiskLevel::Safe => ("变更确认", Theme::status_completed()),
                RiskLevel::Caution => ("⚠ 请核对 Diff 后写入", Theme::status_waiting()),
                RiskLevel::Destructive => ("⚠ 高危路径写入：请仔细核对", Theme::status_error()),
            };
            let title = if !patch.is_new_file {
                format!(
                    "请求修改文件（+{} / -{}）",
                    patch.added_lines, patch.removed_lines
                )
            } else {
                format!("请求新建文件（+{} 行）", patch.added_lines)
            };
            let path_str = patch.path.display().to_string();
            let patch_for_editor = patch.clone();
            let open_path = patch.path.clone();
            let first_changed_line = patch
                .diff_lines
                .iter()
                .find(|dl| dl.kind != DiffLineKind::Context)
                .and_then(|dl| dl.new_line.or(dl.old_line));
            let existed = !patch.is_new_file;
            const MAX_RENDER_DIFF_LINES: usize = 48;
            let total_lines = patch.diff_lines.len();
            let truncated = total_lines > MAX_RENDER_DIFF_LINES;

            div()
                .mx(px(8.0))
                .mb(px(6.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(Theme::bg_card())
                .border_1()
                .border_color(risk_color)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .text_xs()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Theme::text_primary())
                                .child(title),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(risk_color)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(risk_badge),
                        ),
                )
                .when_some(warning, |el, warn| {
                    el.child(
                        div()
                            .px(px(6.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(Theme::bg_canvas())
                            .text_color(Theme::status_error())
                            .child(warn),
                    )
                })
                .child(
                    div()
                        .font_family(mono_font.clone())
                        .text_color(Theme::accent_blue())
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(path_str),
                )
                .child(
                    div()
                        .id("ai-write-diff-preview")
                        .max_h(px(190.0))
                        .overflow_y_scroll()
                        .p(px(6.0))
                        .rounded(px(5.0))
                        .bg(Theme::bg_canvas())
                        .font_family(mono_font.clone())
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .children(
                            patch
                                .diff_lines
                                .into_iter()
                                .take(MAX_RENDER_DIFF_LINES)
                                .map(|dl| {
                                    let (prefix, color) = match dl.kind {
                                        DiffLineKind::Insert => ("+", Theme::status_completed()),
                                        DiffLineKind::Delete => ("-", Theme::status_error()),
                                        DiffLineKind::Context => (" ", Theme::text_secondary()),
                                    };
                                    div()
                                        .text_color(color)
                                        .whitespace_nowrap()
                                        .child(format!("{prefix} {}", dl.text))
                                }),
                        )
                        .when(truncated, |el| {
                            el.child(
                                div()
                                    .text_color(Theme::text_muted())
                                    .child(format!(
                                        "... 还有 {} 行差异已折叠",
                                        total_lines - MAX_RENDER_DIFF_LINES
                                    )),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id("btn-ai-approve")
                                .px(px(9.0))
                                .py(px(3.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::accent_blue())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Theme::bg_canvas())
                                .child("✓ 批准写入 (Enter)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.approve_pending_ai_action(cx);
                                })),
                        )
                        .child(
                            div()
                                .id("btn-ai-open-full-diff")
                                .px(px(8.0))
                                .py(px(3.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                .text_color(Theme::accent_blue())
                                .child("展开完整对比")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_patch_diff_in_editor(&patch_for_editor, cx);
                                })),
                        )
                        .when(existed, |el| {
                            el.child(
                                div()
                                    .id("btn-ai-open-diff-editor")
                                    .px(px(8.0))
                                    .py(px(3.5))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .bg(Theme::bg_card_active())
                                    .hover(|s| s.bg(Theme::bg_card_hover()))
                                    .text_color(Theme::text_primary())
                                    .child("打开原文件")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_path_in_editor(
                                            open_path.clone(),
                                            first_changed_line,
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .child(
                            div()
                                .id("btn-ai-reject")
                                .px(px(8.0))
                                .py(px(3.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .hover(|s| s.text_color(Theme::status_error()))
                                .text_color(Theme::text_secondary())
                                .child("✕ 拒绝 (Esc)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reject_pending_ai_action(cx);
                                })),
                        ),
                )
                .into_any_element()
        }

        PendingAgentAction::Approval { target, .. } => {
            let (header, detail, risk, is_cmd) = match &target {
                ApprovalTarget::RunCommand {
                    pane_label,
                    command,
                    wait_mode,
                    risk,
                    ..
                } => (
                    format!("请求执行命令 · {pane_label}（{}）", wait_mode.label()),
                    command.clone(),
                    *risk,
                    true,
                ),
                ApprovalTarget::ReadPath {
                    resolved_path,
                    reason,
                    risk,
                } => (
                    reason.clone(),
                    resolved_path.display().to_string(),
                    *risk,
                    false,
                ),
                ApprovalTarget::McpTool {
                    server_name,
                    tool_name,
                    arguments_pretty,
                    risk,
                } => (
                    format!("请求调用 MCP 工具 · {server_name} / {tool_name}"),
                    arguments_pretty.clone(),
                    *risk,
                    false,
                ),
                ApprovalTarget::WritePatch { .. } => unreachable!(),
            };

            let (risk_badge, risk_color) = match risk {
                RiskLevel::Safe => ("只读确认", Theme::status_completed()),
                RiskLevel::Caution => ("⚠ 请核对后允许", Theme::status_waiting()),
                RiskLevel::Destructive => ("⚠ 高危操作：请确认影响", Theme::status_error()),
            };

            div()
                .mx(px(8.0))
                .mb(px(6.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(Theme::bg_card())
                .border_1()
                .border_color(risk_color)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .text_xs()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Theme::text_primary())
                                .child(header),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(risk_color)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(risk_badge),
                        ),
                )
                .child(
                    div()
                        .p(px(7.0))
                        .rounded(px(5.0))
                        .bg(Theme::bg_canvas())
                        .font_family(mono_font.clone())
                        .text_color(Theme::status_waiting())
                        .child(detail),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id("btn-ai-approve")
                                .px(px(9.0))
                                .py(px(3.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::accent_blue())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Theme::bg_canvas())
                                .child("▶ 允许执行 (Enter)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.approve_pending_ai_action(cx);
                                })),
                        )
                        .when(is_cmd, |el| {
                            el.child(
                                div()
                                    .id("btn-ai-fill-pending")
                                    .px(px(8.0))
                                    .py(px(3.5))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .bg(Theme::bg_card_active())
                                    .hover(|s| s.bg(Theme::bg_card_hover()))
                                    .text_color(Theme::text_primary())
                                    .child("⇥ 填入终端 (Tab)")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.fill_pending_command_to_terminal(window, cx);
                                    })),
                            )
                        })
                        .child(
                            div()
                                .id("btn-ai-reject")
                                .px(px(8.0))
                                .py(px(3.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .hover(|s| s.text_color(Theme::status_error()))
                                .text_color(Theme::text_secondary())
                                .child("✕ 拒绝 (Esc)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reject_pending_ai_action(cx);
                                })),
                        ),
                )
                .into_any_element()
        }

        PendingAgentAction::StepLimitPause { steps_executed, .. } => div()
            .mx(px(8.0))
            .mb(px(6.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(Theme::bg_card())
            .border_1()
            .border_color(Theme::status_waiting())
            .flex()
            .flex_col()
            .gap(px(6.0))
            .text_xs()
            .child(
                div()
                    .text_color(Theme::status_waiting())
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!(
                        "⏸ 已自动连续执行 {steps_executed} 步，为防死循环已暂停等待确认"
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id("btn-ai-continue-steps")
                            .px(px(9.0))
                            .py(px(3.5))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .bg(Theme::accent_blue())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::bg_canvas())
                            .child("▶ 继续执行 10 步 (Enter)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.continue_step_limit_ai_action(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-ai-stop-steps")
                            .px(px(8.0))
                            .py(px(3.5))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .bg(Theme::bg_card_active())
                            .text_color(Theme::text_secondary())
                            .child("结束本轮 (Esc)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reject_pending_ai_action(cx);
                            })),
                    ),
            )
            .into_any_element(),
    }
}

fn render_active_run_bar(
    run: &ActiveAgentRun,
    model_name: &str,
    cx: &mut Context<WmuxApp>,
) -> gpui::AnyElement {
    match &run.phase {
        ActiveRunPhase::StreamingLlm => div()
            .px(px(10.0))
            .py(px(5.0))
            .bg(Theme::bg_card())
            .border_t_1()
            .border_color(Theme::border_subtle())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .text_xs()
            .child(
                div()
                    .text_color(Theme::accent_blue())
                    .child(format!("✦ {model_name} 正在流式生成...")),
            )
            .child(
                div()
                    .id("btn-cancel-stream-bar")
                    .cursor_pointer()
                    .text_color(Theme::text_muted())
                    .hover(|s| s.text_color(Theme::status_error()))
                    .child("停止 (Esc)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.stop_active_ai_run(cx);
                    })),
            )
            .into_any_element(),

        ActiveRunPhase::WaitingCommand {
            pane_id,
            command,
            wait_mode,
            ..
        } => {
            let short_cmd: String = command.chars().take(28).collect();
            let pid = *pane_id;
            div()
                .px(px(10.0))
                .py(px(6.0))
                .bg(Theme::bg_card())
                .border_t_1()
                .border_color(Theme::border_subtle())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .text_xs()
                .child(
                    div()
                        .text_color(Theme::status_waiting())
                        .child(format!(
                            "⏳ 分屏 #{} 正在{}：`{short_cmd}`",
                            pid.short(),
                            wait_mode.label()
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id("btn-ai-skip-wait")
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .hover(|s| s.text_color(Theme::accent_blue()))
                                .text_color(Theme::text_primary())
                                .child("⏭ 跳过等待并继续")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.interrupt_waiting_ai_command(
                                        CommandInterruptKind::SkipWait,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            div()
                                .id("btn-ai-send-ctrl-c")
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .hover(|s| s.text_color(Theme::status_error()))
                                .text_color(Theme::status_error())
                                .child("■ 发送 Ctrl+C")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.interrupt_waiting_ai_command(
                                        CommandInterruptKind::SendCtrlC,
                                        cx,
                                    );
                                })),
                        ),
                )
                .into_any_element()
        }
    }
}
