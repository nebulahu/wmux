//! Human-in-the-loop approval & Plan-approval card rendering (WritePatch diff preview,
//! RunCommand, ProcessControl, ReadPath, McpTool, and PlanApproval).

use crate::ai::RiskLevel;
use crate::ai_tools::DiffLineKind;
use crate::ui::ai_panel::target_id_prefix;
use crate::ui::ai_session::{AgentSessionTarget, ApprovalTarget, PendingAgentAction};
use crate::ui::app_view::WmuxApp;
use crate::ui::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

pub(crate) fn render_pending_action_card_for(
    session_target: Option<AgentSessionTarget>,
    pending: &PendingAgentAction,
    mono_font: &SharedString,
    cx: &mut Context<WmuxApp>,
) -> gpui::AnyElement {
    let pfx = target_id_prefix(session_target);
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
            let open_path = patch.path.clone();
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
                .when_some(warning.as_ref(), |el, warn| {
                    el.child(
                        div()
                            .px(px(6.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(Theme::bg_canvas())
                            .text_color(Theme::status_error())
                            .child(warn.clone()),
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
                        .id(SharedString::from(format!("ai-write-diff-preview-{pfx}")))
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
                                .iter()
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
                                .id(SharedString::from(format!("btn-ai-approve-write-{pfx}")))
                                .px(px(9.0))
                                .py(px(3.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::accent_blue())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Theme::bg_canvas())
                                .child("✓ 批准写入 (Enter)")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(t) = session_target {
                                        this.approve_pending_ai_action_for(t, cx);
                                    } else {
                                        this.approve_pending_ai_action(cx);
                                    }
                                })),
                        )
                        .when(existed, |el| {
                            el.child(
                                div()
                                    .id(SharedString::from(format!("btn-ai-open-diff-editor-{pfx}")))
                                    .px(px(8.0))
                                    .py(px(3.5))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .bg(Theme::bg_card_active())
                                    .hover(|s| s.bg(Theme::bg_card_hover()))
                                    .text_color(Theme::text_primary())
                                    .child("外部打开原文件")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_path_in_external_app(open_path.clone(), cx);
                                    })),
                            )
                        })
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-ai-reject-write-{pfx}")))
                                .px(px(8.0))
                                .py(px(3.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .hover(|s| s.text_color(Theme::status_error()))
                                .text_color(Theme::text_secondary())
                                .child("✕ 拒绝 (Esc)")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(t) = session_target {
                                        this.reject_pending_ai_action_for(t, cx);
                                    } else {
                                        this.reject_pending_ai_action(cx);
                                    }
                                })),
                        ),
                )
                .into_any_element()
        }

        PendingAgentAction::Approval { target, .. } => {
            let (header, detail, risk, is_cmd) = match target {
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
                ApprovalTarget::ProcessControl {
                    pane_label,
                    action_label,
                    command_preview,
                    risk,
                    ..
                } => (
                    format!("{action_label} · {pane_label}"),
                    command_preview.clone(),
                    *risk,
                    false,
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
                                .id(SharedString::from(format!("btn-ai-approve-cmd-{pfx}")))
                                .px(px(9.0))
                                .py(px(3.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::accent_blue())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Theme::bg_canvas())
                                .child("▶ 允许执行 (Enter)")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(t) = session_target {
                                        this.approve_pending_ai_action_for(t, cx);
                                    } else {
                                        this.approve_pending_ai_action(cx);
                                    }
                                })),
                        )
                        .when(is_cmd, |el| {
                            el.child(
                                div()
                                    .id(SharedString::from(format!("btn-ai-fill-pending-{pfx}")))
                                    .px(px(8.0))
                                    .py(px(3.5))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .bg(Theme::bg_card_active())
                                    .hover(|s| s.bg(Theme::bg_card_hover()))
                                    .text_color(Theme::text_primary())
                                    .child("⇥ 填入终端 (Tab)")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if let Some(t) = session_target {
                                            this.fill_pending_command_to_terminal_for(t, window, cx);
                                        } else {
                                            this.fill_pending_command_to_terminal(window, cx);
                                        }
                                    })),
                            )
                        })
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-ai-reject-cmd-{pfx}")))
                                .px(px(8.0))
                                .py(px(3.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .hover(|s| s.text_color(Theme::status_error()))
                                .text_color(Theme::text_secondary())
                                .child("✕ 拒绝 (Esc)")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(t) = session_target {
                                        this.reject_pending_ai_action_for(t, cx);
                                    } else {
                                        this.reject_pending_ai_action(cx);
                                    }
                                })),
                        ),
                )
                .into_any_element()
        }

        PendingAgentAction::PlanApproval { plan_markdown } => {
            let preview_lines: String = plan_markdown
                .lines()
                .filter(|l| !l.trim().is_empty())
                .take(3)
                .collect::<Vec<_>>()
                .join(" · ");
            let clipped: String = preview_lines.chars().take(120).collect();
            div()
                .mx(px(8.0))
                .mb(px(6.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(Theme::bg_card())
                .border_1()
                .border_color(Theme::accent_blue())
                .flex()
                .flex_col()
                .gap(px(6.0))
                .text_xs()
                .child(
                    div()
                        .text_color(Theme::accent_blue())
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("📐 执行计划已就绪 — 审阅上方方案后决定是否立即落地执行"),
                )
                .when(!clipped.is_empty(), |el| {
                    el.child(
                        div()
                            .text_color(Theme::text_muted())
                            .child(format!("{clipped}…")),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-ai-approve-plan-{pfx}")))
                                .px(px(9.0))
                                .py(px(3.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::accent_blue())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Theme::bg_canvas())
                                .child("✓ 批准并开始执行 (Enter)")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(t) = session_target {
                                        this.approve_pending_ai_action_for(t, cx);
                                    } else {
                                        this.approve_pending_ai_action(cx);
                                    }
                                })),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-ai-dismiss-plan-{pfx}")))
                                .px(px(8.0))
                                .py(px(3.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .text_color(Theme::text_secondary())
                                .child("仅保留计划 (Esc)")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(t) = session_target {
                                        this.reject_pending_ai_action_for(t, cx);
                                    } else {
                                        this.reject_pending_ai_action(cx);
                                    }
                                })),
                        ),
                )
                .into_any_element()
        }
    }
}
