//! AI glass-box status dashboard (mode selector, permission bar, locked CWD, step budget)
//! and active run / command wait control bar.

use crate::ai::MAX_DIAGNOSE_AGENT_STEPS;
use crate::config::{AiAgentMode, AiPermissionMode};
use crate::ui::ai_panel::target_id_prefix;
use crate::ui::ai_session::{
    ActiveAgentRun, ActiveRunPhase, AgentDisplayItem, AgentSessionTarget, CommandInterruptKind,
    WorkspaceAgentSession,
};
use crate::ui::app_view::WmuxApp;
use crate::ui::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn render_glass_box_dashboard(
    session: Option<&WorkspaceAgentSession>,
    agent_mode: AiAgentMode,
    max_execute_steps: usize,
    perm_mode: AiPermissionMode,
    locked_cwd: Option<&str>,
    mono_font: &SharedString,
    cx: &mut Context<WmuxApp>,
) -> gpui::AnyElement {
    let mode_cap = match agent_mode {
        AiAgentMode::Diagnose => MAX_DIAGNOSE_AGENT_STEPS,
        AiAgentMode::Plan => 8,
        AiAgentMode::Execute => max_execute_steps,
    };
    let latest_goal = session
        .and_then(|s| {
            s.display_items.iter().rev().find_map(|item| match item {
                AgentDisplayItem::UserBubble { prompt, .. } => {
                    let first_line = prompt.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
                    let trimmed = first_line.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        let clipped: String = trimmed.chars().take(46).collect();
                        let suffix = if trimmed.chars().count() > 46 { "…" } else { "" };
                        Some(format!("{clipped}{suffix}"))
                    }
                }
                _ => None,
            })
        })
        .unwrap_or_else(|| "等待输入任务目标".to_string());

    let (status_label, status_color, step_label, action_summary, show_stop) =
        if let Some(run) = session.and_then(|s| s.active_run.as_ref()) {
            match &run.phase {
                ActiveRunPhase::StreamingLlm {
                    step,
                    max_steps,
                    status_preview,
                } => {
                    let preview = status_preview
                        .as_deref()
                        .map(|p| {
                            let c: String = p.chars().take(44).collect();
                            if p.chars().count() > 44 {
                                format!("{c}…")
                            } else {
                                c
                            }
                        })
                        .unwrap_or_else(|| "正在分析上下文并规划下一步…".to_string());
                    (
                        "● 思考规划中",
                        Theme::accent_blue(),
                        Some(format!("步骤 {step}/{max_steps}")),
                        preview,
                        true,
                    )
                }
                ActiveRunPhase::RunningTools {
                    summary,
                    step,
                    max_steps,
                } => {
                    let c: String = summary.chars().take(44).collect();
                    let suffix = if summary.chars().count() > 44 { "…" } else { "" };
                    (
                        "⚙ 执行工具中",
                        Theme::status_running(),
                        Some(format!("步骤 {step}/{max_steps}")),
                        format!("{c}{suffix}"),
                        true,
                    )
                }
                ActiveRunPhase::WaitingCommand {
                    command,
                    step,
                    max_steps,
                    ..
                } => {
                    let c: String = command.chars().take(42).collect();
                    let suffix = if command.chars().count() > 42 { "…" } else { "" };
                    (
                        "⏳ 执行命令中",
                        Theme::status_waiting(),
                        Some(format!("步骤 {step}/{max_steps}")),
                        format!("运行 `{c}{suffix}`"),
                        true,
                    )
                }
            }
        } else if session.is_some_and(|s| s.pending_action.is_some()) {
            (
                "⏸ 等待你拍板",
                Theme::status_waiting(),
                None,
                "请在下方审批卡片中确认或拒绝当前操作".to_string(),
                false,
            )
        } else {
            let idle_hint = match agent_mode {
                AiAgentMode::Diagnose => {
                    "只读直答（自动附带终端现场，不执行命令，最多 2 步）".to_string()
                }
                AiAgentMode::Plan => {
                    "只读调研并输出可审批计划，批准后再自动切入执行".to_string()
                }
                AiAgentMode::Execute => {
                    "受控执行（锁定下方目录，拒绝即整轮停手）".to_string()
                }
            };
            (
                "● 待命",
                Theme::status_completed(),
                Some(format!("上限 {mode_cap} 步")),
                idle_hint,
                false,
            )
        };

    let (cwd_text, cwd_color) = match locked_cwd.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => (
            crate::ui::sidebar::format_compact_cwd(Some(dir)),
            Theme::status_completed(),
        ),
        None => (
            "未识别到有效目录（已阻止直接执行）".to_string(),
            Theme::status_error(),
        ),
    };

    let is_busy_or_waiting =
        session.is_some_and(|s| s.active_run.is_some() || s.pending_action.is_some());

    let perm_btn = |id: &'static str,
                    mode: AiPermissionMode,
                    label: &'static str,
                    active_color: gpui::Hsla,
                    cx: &mut Context<WmuxApp>| {
        let selected = perm_mode == mode;
        div()
            .id(id)
            .flex_1()
            .py(px(3.5))
            .px(px(5.0))
            .rounded(px(5.5))
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .bg(if selected {
                Theme::bg_surface_elevated()
            } else {
                gpui::hsla(0.0, 0.0, 0.0, 0.0)
            })
            .text_xs()
            .font_weight(if selected {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::NORMAL
            })
            .text_color(if selected {
                active_color
            } else {
                Theme::text_muted()
            })
            .hover(|s| s.text_color(Theme::text_primary()))
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_ai_permission_mode(mode, cx);
            }))
    };

    let mode_btn = |id: &'static str,
                    mode: AiAgentMode,
                    label: &'static str,
                    active_color: gpui::Hsla,
                    cx: &mut Context<WmuxApp>| {
        let selected = agent_mode == mode;
        div()
            .id(id)
            .flex_1()
            .py(px(4.5))
            .px(px(6.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .bg(if selected {
                Theme::bg_surface_elevated()
            } else {
                gpui::hsla(0.0, 0.0, 0.0, 0.0)
            })
            .text_xs()
            .font_weight(if selected {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::NORMAL
            })
            .text_color(if selected {
                active_color
            } else {
                Theme::text_muted()
            })
            .hover(|s| s.text_color(Theme::text_primary()))
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_ai_agent_mode(mode, cx);
            }))
    };

    div()
        .px(px(10.0))
        .py(px(8.0))
        .border_b_1()
        .border_color(Theme::border_subtle())
        .bg(Theme::bg_sidebar())
        .flex()
        .flex_col()
        .gap(px(6.0))
        .text_xs()
        // Segmented mode switcher: Diagnose | Plan | Execute
        .child(
            div()
                .p(px(2.5))
                .rounded(px(8.0))
                .bg(Theme::bg_input())
                .border_1()
                .border_color(Theme::border_subtle())
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .child(mode_btn(
                    "btn-agent-mode-diagnose",
                    AiAgentMode::Diagnose,
                    "🔍 诊断",
                    Theme::status_completed(),
                    cx,
                ))
                .child(mode_btn(
                    "btn-agent-mode-plan",
                    AiAgentMode::Plan,
                    "📐 规划",
                    Theme::accent_blue(),
                    cx,
                ))
                .child(mode_btn(
                    "btn-agent-mode-execute",
                    AiAgentMode::Execute,
                    "⚡ 执行",
                    Theme::status_waiting(),
                    cx,
                )),
        )
        // 3-tier permission bar: shown ONLY in Execute mode so Diagnose stays clutter-free
        .when(agent_mode == AiAgentMode::Execute, |el| {
            el.child(
                div()
                    .p(px(2.0))
                    .rounded(px(7.0))
                    .bg(Theme::bg_input())
                    .border_1()
                    .border_color(Theme::border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .child(perm_btn(
                        "btn-perm-auto-safe",
                        AiPermissionMode::AutoSafe,
                        "只读自动",
                        Theme::status_completed(),
                        cx,
                    ))
                    .child(perm_btn(
                        "btn-perm-full-auto",
                        AiPermissionMode::FullAuto,
                        "目录内全自动",
                        Theme::status_waiting(),
                        cx,
                    ))
                    .child(perm_btn(
                        "btn-perm-manual",
                        AiPermissionMode::Manual,
                        "全手动",
                        Theme::accent_blue(),
                        cx,
                    )),
            )
        })
        // Compact 1-line status + locked CWD strip when idle; full live telemetry card only while running/waiting.
        .when(!is_busy_or_waiting, |el| {
            el.child(
                div()
                    .px(px(4.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(div().text_color(status_color).child(status_label))
                            .when_some(step_label.clone(), |r, step| {
                                r.child(
                                    div()
                                        .text_color(Theme::text_muted())
                                        .font_family(mono_font.clone())
                                        .child(format!("· {step}")),
                                )
                            }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .font_family(mono_font.clone())
                            .text_color(cwd_color)
                            .child(cwd_text.clone()),
                    ),
            )
        })
        .when(is_busy_or_waiting, |el| {
            el.child(
                div()
                    .p(px(8.0))
                    .rounded(px(8.0))
                    .bg(Theme::bg_surface_elevated())
                    .border_1()
                    .border_color(Theme::border_strong())
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(status_color)
                                            .child(status_label),
                                    )
                                    .when_some(step_label, |el, step| {
                                        el.child(
                                            div()
                                                .px(px(5.0))
                                                .py(px(0.5))
                                                .rounded(px(4.0))
                                                .bg(Theme::accent_tint())
                                                .text_color(Theme::accent_blue())
                                                .font_family(mono_font.clone())
                                                .child(step),
                                        )
                                    }),
                            )
                            .when(show_stop, |el| {
                                el.child(
                                    div()
                                        .id("btn-glassbox-stop")
                                        .px(px(7.0))
                                        .py(px(1.5))
                                        .rounded(px(5.0))
                                        .cursor_pointer()
                                        .bg(Theme::status_error_tint())
                                        .border_1()
                                        .border_color(Theme::status_error())
                                        .text_color(Theme::status_error())
                                        .child("■ 停止")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.stop_active_ai_run(cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_color(Theme::text_primary())
                            .child(format!("目标：{latest_goal}")),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_color(Theme::text_muted())
                            .child(action_summary),
                    )
                    .child(
                        div()
                            .pt(px(4.0))
                            .border_t_1()
                            .border_color(Theme::border_subtle())
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(Theme::text_muted())
                                    .child("锁定目录"),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .font_family(mono_font.clone())
                                    .text_color(cwd_color)
                                    .child(cwd_text),
                            ),
                    ),
            )
        })
        .into_any_element()
}

pub(crate) fn render_active_run_bar_for(
    session_target: Option<AgentSessionTarget>,
    run: &ActiveAgentRun,
    model_name: &str,
    cx: &mut Context<WmuxApp>,
) -> gpui::AnyElement {
    let pfx = target_id_prefix(session_target);
    match &run.phase {
        ActiveRunPhase::StreamingLlm {
            step,
            max_steps,
            status_preview,
        } => div()
            .px(px(10.0))
            .py(px(5.0))
            .bg(Theme::bg_card())
            .border_t_1()
            .border_color(Theme::border_subtle())
            .flex()
            .flex_col()
            .gap(px(3.0))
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
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_color(Theme::accent_blue())
                            .child(format!(
                                "✦ {model_name} 正在思考规划（第 {step}/{max_steps} 步）..."
                            )),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-cancel-stream-bar-{pfx}")))
                            .flex_shrink_0()
                            .cursor_pointer()
                            .text_color(Theme::text_muted())
                            .hover(|s| s.text_color(Theme::status_error()))
                            .child("停止 (Esc)")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(t) = session_target {
                                    this.stop_active_ai_run_for(t, cx);
                                } else {
                                    this.stop_active_ai_run(cx);
                                }
                            })),
                    ),
            )
            .when_some(status_preview.clone(), |el, preview| {
                el.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_color(Theme::text_muted())
                        .child(format!("↳ {preview}")),
                )
            })
            .into_any_element(),

        ActiveRunPhase::RunningTools {
            summary,
            step,
            max_steps,
        } => {
            let clipped: String = summary.chars().take(52).collect();
            let suffix = if summary.chars().count() > 52 { "…" } else { "" };
            div()
                .px(px(10.0))
                .py(px(5.0))
                .bg(Theme::bg_card())
                .border_t_1()
                .border_color(Theme::border_subtle())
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
                        .text_color(Theme::status_running())
                        .child(format!(
                            "⚙ 执行工具（第 {step}/{max_steps} 步）：{clipped}{suffix}"
                        )),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("btn-cancel-tool-bar-{pfx}")))
                        .flex_shrink_0()
                        .cursor_pointer()
                        .text_color(Theme::text_muted())
                        .hover(|s| s.text_color(Theme::status_error()))
                        .child("停止 (Esc)")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(t) = session_target {
                                this.stop_active_ai_run_for(t, cx);
                            } else {
                                this.stop_active_ai_run(cx);
                            }
                        })),
                )
                .into_any_element()
        }

        ActiveRunPhase::WaitingCommand {
            pane_id,
            is_direct,
            command,
            wait_mode,
            step,
            max_steps,
            ..
        } => {
            let clipped: String = command.chars().take(56).collect();
            let suffix = if command.chars().count() > 56 { "…" } else { "" };
            let pid = *pane_id;
            let status_text = if *is_direct {
                format!("⏳ 直接执行（第 {step}/{max_steps} 步）：`{clipped}{suffix}`")
            } else {
                format!(
                    "⏳ 分屏 #{} {}（第 {step}/{max_steps} 步）：`{clipped}{suffix}`",
                    pid.short(),
                    wait_mode.label()
                )
            };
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
                .child(div().text_color(Theme::status_waiting()).child(status_text))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-ai-skip-wait-{pfx}")))
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .hover(|s| s.text_color(Theme::accent_blue()))
                                .text_color(Theme::text_primary())
                                .child("⏭ 跳过等待并继续")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(t) = session_target {
                                        this.interrupt_waiting_ai_command_for(
                                            t,
                                            CommandInterruptKind::SkipWait,
                                            cx,
                                        );
                                    } else {
                                        this.interrupt_waiting_ai_command(
                                            CommandInterruptKind::SkipWait,
                                            cx,
                                        );
                                    }
                                })),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-ai-send-ctrl-c-{pfx}")))
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .hover(|s| s.text_color(Theme::status_error()))
                                .text_color(Theme::status_error())
                                .child("■ 发送 Ctrl+C")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(t) = session_target {
                                        this.interrupt_waiting_ai_command_for(
                                            t,
                                            CommandInterruptKind::SendCtrlC,
                                            cx,
                                        );
                                    } else {
                                        this.interrupt_waiting_ai_command(
                                            CommandInterruptKind::SendCtrlC,
                                            cx,
                                        );
                                    }
                                })),
                        ),
                )
                .into_any_element()
        }
    }
}
