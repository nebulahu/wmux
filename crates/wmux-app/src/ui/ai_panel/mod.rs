//! Right-hand AI drawer, pane error banner, and shared AI card primitives.

mod approval_card;
mod dashboard;
mod timeline;

pub use crate::ui::ai_session::*;
pub use crate::ui::ai_settings_modal::*;

pub(crate) use approval_card::render_pending_action_card_for;
pub(crate) use dashboard::render_active_run_bar_for;
pub(crate) use timeline::render_timeline_item_for;

use crate::ai::DetectedTerminalError;
use crate::config::{AiAgentMode, AiConfig, AiPermissionMode};
use crate::ui::ai_panel::dashboard::render_glass_box_dashboard;
use crate::ui::app_view::WmuxApp;
use crate::ui::icons::{UiIcon, ui_icon};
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
                    .font_family(Theme::UI_FONT_FAMILY)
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
                            .font_family(Theme::UI_FONT_FAMILY)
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
    locked_cwd: Option<&str>,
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
    let perm_mode = ai_cfg.effective_permission_mode();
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
        .rounded(px(14.0))
        .bg(Theme::bg_sidebar())
        .border_1()
        .border_color(Theme::border_subtle())
        .shadow(Theme::shadow_card())
        .overflow_hidden()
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
                .w(px(4.0))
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
                .font_family(Theme::UI_FONT_FAMILY)
                // Unified compact header toolbar (title + clickable model switcher + quick actions)
                .child(
                    div()
                        .h(px(40.0))
                        .px(px(12.0))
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
                                .child(ui_icon(UiIcon::Sparkles, 13.5, Theme::accent_blue()))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(Theme::text_primary())
                                        .whitespace_nowrap()
                                        .child("Agent"),
                                )
                                .child({
                                    let active_label = ai_cfg.active_display_label();
                                    let has_profiles = !ai_cfg.profiles.is_empty();
                                    div()
                                        .id("btn-ai-switch-profile")
                                        .min_w_0()
                                        .overflow_hidden()
                                        .px(px(7.0))
                                        .py(px(2.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(Theme::bg_input())
                                        .border_1()
                                        .border_color(Theme::border_subtle())
                                        .hover(|s| {
                                            s.bg(Theme::bg_card_hover())
                                                .border_color(Theme::border_strong())
                                        })
                                        .text_xs()
                                        .text_color(Theme::text_secondary())
                                        .whitespace_nowrap()
                                        .child(if has_profiles {
                                            format!("⇄ {active_label}")
                                        } else {
                                            active_label
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.cycle_ai_profile(cx);
                                        }))
                                })
                                .when_some(ws_name.map(ToString::to_string), |el, name| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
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
                                        .id("btn-ai-new-chat")
                                        .px(px(7.0))
                                        .py(px(2.5))
                                        .rounded(px(5.0))
                                        .cursor_pointer()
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
                                        .w(px(24.0))
                                        .h(px(24.0))
                                        .rounded(px(6.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(Theme::bg_card_hover()))
                                        .child(ui_icon(
                                            UiIcon::Settings,
                                            13.0,
                                            if ai_cfg.is_ready() {
                                                Theme::text_secondary()
                                            } else {
                                                Theme::status_waiting()
                                            },
                                        ))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.open_ai_settings(cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .id("btn-ai-close-sidebar")
                                        .w(px(24.0))
                                        .h(px(24.0))
                                        .rounded(px(6.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(Theme::status_error_tint()))
                                        .child(ui_icon(UiIcon::Close, 13.0, Theme::text_muted()))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.ai.sidebar_open = false;
                                            this.ai.input_focused = false;
                                            window.focus(&this.focus_handle);
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                // Fixed top glass-box dashboard: segmented mode switch + (Execute-only) permission bar + status + locked CWD
                .child(render_glass_box_dashboard(
                    session,
                    session
                        .and_then(|s| s.agent_mode)
                        .unwrap_or(ai_cfg.agent_mode),
                    ai_cfg.effective_max_execute_steps(),
                    perm_mode,
                    locked_cwd,
                    &mono_shared,
                    cx,
                ))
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
                            let target = ws_id.map(AgentSessionTarget::Workspace);
                            el.children(sess.display_items.iter().enumerate().map(|(idx, item)| {
                                render_timeline_item_for(
                                    target,
                                    idx,
                                    item,
                                    active_pane_id,
                                    &mono_shared,
                                    cx,
                                )
                            }))
                        }),
                )
                // Pending Approval / Plan Approval Card
                .when_some(
                    session.and_then(|s| s.pending_action.as_ref()),
                    |el, pending| {
                        let target = ws_id.map(AgentSessionTarget::Workspace);
                        el.child(render_pending_action_card_for(
                            target,
                            pending,
                            &mono_shared,
                            cx,
                        ))
                    },
                )
                // Active Run Progress / Command Wait Control Bar
                .when_some(session.and_then(|s| s.active_run.as_ref()), |el, run| {
                    let target = ws_id.map(AgentSessionTarget::Workspace);
                    let eff_model = ai_cfg.effective_config().model;
                    el.child(render_active_run_bar_for(target, run, &eff_model, cx))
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
                        .p(px(10.0))
                        .border_t_1()
                        .border_color(Theme::border_subtle())
                        .bg(Theme::bg_sidebar())
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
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
                                        .px(px(8.0))
                                        .py(px(2.5))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(if attach_screen {
                                            Theme::accent_tint()
                                        } else {
                                            Theme::bg_input()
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
                                            "✓ 已附带屏幕"
                                        } else {
                                            "+ 附带屏幕"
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
                                        .px(px(10.0))
                                        .py(px(8.0))
                                        .rounded(px(9.0))
                                        .cursor(CursorStyle::IBeam)
                                        .bg(if ai.input_focused && ai.selected_all {
                                            Theme::selection_bg()
                                        } else {
                                            Theme::bg_input()
                                        })
                                        .border_1()
                                        .border_color(if ai.input_focused {
                                            Theme::border_focus()
                                        } else {
                                            Theme::border_strong()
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
                                                            .child(match ai_cfg.agent_mode {
                                                                AiAgentMode::Diagnose => "诊断/问答：直接问命令或查报错，只读不乱跑 (Enter)...",
                                                                AiAgentMode::Plan => "规划/方案：只读调研仓库后输出可审批执行计划 (Enter)...",
                                                                AiAgentMode::Execute => "动手执行：受控执行命令与改文件（拒绝即停）...",
                                                            }),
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
        .py(px(14.0))
        .px(px(4.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .text_xs()
        .child(
            div()
                .px(px(2.0))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Theme::text_primary())
                        .child("✦ AI 工作台助手"),
                )
                .child(
                    div()
                        .text_color(Theme::text_muted())
                        .child(match ai_cfg.agent_mode {
                            AiAgentMode::Diagnose => "只读诊断模式 · 自动读取当前终端现场",
                            AiAgentMode::Plan => "方案规划模式 · 调研并生成可审批计划",
                            AiAgentMode::Execute => match ai_cfg.effective_permission_mode() {
                                AiPermissionMode::FullAuto => "执行模式 · 目录内自动运行，高危操作需确认",
                                AiPermissionMode::AutoSafe => "执行模式 · 只读自动，写入与命令需确认",
                                AiPermissionMode::Manual => "执行模式 · 所有操作均需确认",
                            },
                        }),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .children(quick_prompts.into_iter().enumerate().map(|(idx, (label, prompt))| {
                    let p_text = prompt.to_string();
                    div()
                        .id(SharedString::from(format!("ai-quick-prompt-{idx}")))
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(8.0))
                        .cursor_pointer()
                        .bg(Theme::bg_card())
                        .border_1()
                        .border_color(Theme::border_subtle())
                        .hover(|s| {
                            s.bg(Theme::bg_card_hover())
                                .border_color(Theme::border_strong())
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .text_color(Theme::text_primary())
                        .child(label)
                        .child(div().text_color(Theme::accent_blue()).child("→"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.submit_ai_prompt(p_text.clone(), None, cx);
                        }))
                })),
        )
}

pub(super) fn target_id_prefix(target: Option<AgentSessionTarget>) -> String {
    match target {
        Some(AgentSessionTarget::Pane { pane_id, .. }) => format!("p{pane_id}"),
        Some(AgentSessionTarget::Workspace(ws_id)) => format!("w{ws_id}"),
        None => "none".to_string(),
    }
}
