//! Inline AI Agent turn card rendering interleaved directly inside the unified pane Block timeline.

use crate::ui::ai_panel::{
    AgentDisplayItem, AgentSessionTarget, WorkspaceAgentSession, render_active_run_bar_for,
    render_pending_action_card_for, render_timeline_item_for,
};
use crate::ui::app_view::WmuxApp;
use crate::ui::block_state::PaneBlockUiState;
use crate::ui::block_view::CARD_HEADER_HEIGHT_PX;
use crate::ui::block_view::terminal_card::block_action_btn;
use crate::ui::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Styled, div, px,
};
use wmux_protocol::model::PaneId;

impl WmuxApp {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_inline_agent_turn_card(
        &self,
        pane_id: PaneId,
        ws_id: wmux_protocol::model::WorkspaceId,
        turn_idx: usize,
        is_latest: bool,
        sess: &WorkspaceAgentSession,
        ui: &PaneBlockUiState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(turn) = sess.inline_turns.get(turn_idx) else {
            return div().into_any_element();
        };
        let turn_id = turn.turn_id;
        let target = AgentSessionTarget::Pane { ws_id, pane_id };
        let collapsed = ui.collapsed_agent_turns.contains(&turn_id);
        let is_running = is_latest && sess.is_running();
        let has_pending = is_latest && sess.pending_action.is_some();
        let accent = if has_pending {
            Theme::status_waiting()
        } else if is_running {
            Theme::status_running()
        } else {
            Theme::accent_blue()
        };
        let header_badge = if turn.is_continuation {
            "↳ AI 续答"
        } else if has_pending {
            "✦ AI · 等待审批"
        } else if is_running {
            "✦ AI · 执行中"
        } else {
            "✦ AI Agent"
        };

        let mode_label = turn.mode_label.clone();
        let attachments = turn.attachments.clone();
        let slice = sess.turn_display_slice(turn);
        let display_start = turn.display_start;

        let collapsed_summary = if collapsed {
            slice
                .iter()
                .find_map(|it| match it {
                    AgentDisplayItem::UserBubble { prompt, .. } => {
                        let first = prompt.lines().next().unwrap_or("").trim();
                        let clipped: String = first.chars().take(72).collect();
                        Some(clipped)
                    }
                    AgentDisplayItem::AssistantBubble { content, .. } => {
                        let first = content.lines().next().unwrap_or("").trim();
                        let clipped: String = first.chars().take(72).collect();
                        (!clipped.is_empty()).then_some(clipped)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| format!("{} 条消息", slice.len()))
        } else {
            String::new()
        };

        let undo_info = if is_latest {
            sess.undo_stack
                .last()
                .map(|u| (u.label.clone(), sess.undo_stack.len()))
        } else {
            None
        };
        let pending_opt = if is_latest {
            sess.pending_action.as_ref()
        } else {
            None
        };
        let active_run_opt = if is_latest {
            sess.active_run.as_ref()
        } else {
            None
        };
        let eff_model = self.config.ai.effective_config().model;
        let mono_font = self.resolved_font_family.clone();

        div()
            .w_full()
            .rounded(px(10.0))
            .border_1()
            .border_color(if has_pending || is_running {
                accent
            } else {
                Theme::border_strong()
            })
            .bg(Theme::bg_surface_elevated())
            .overflow_hidden()
            .flex()
            .flex_row()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            // 3px left accent strip distinguishing inline AI cards from terminal blocks
            .child(div().w(px(3.0)).flex_shrink_0().bg(accent))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    // Header
                    .child(
                        div()
                            .w_full()
                            .min_h(px(CARD_HEADER_HEIGHT_PX))
                            .px(px(10.0))
                            .py(px(5.0))
                            .bg(Theme::bg_titlebar())
                            .border_b_1()
                            .border_color(Theme::border_subtle())
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .font_family(Theme::UI_FONT_FAMILY)
                            .text_xs()
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .flex_wrap()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(accent)
                                            .child(header_badge),
                                    )
                                    .when_some(mode_label, |row, m| {
                                        row.child(
                                            div()
                                                .px(px(5.0))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(Theme::bg_card())
                                                .text_color(Theme::text_muted())
                                                .child(m),
                                        )
                                    })
                                    .children(attachments.into_iter().map(|att| {
                                        div()
                                            .px(px(5.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(Theme::bg_card_active())
                                            .text_color(Theme::accent_blue())
                                            .child(att.badge_label())
                                    }))
                                    .when(collapsed, |row| {
                                        row.child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_color(Theme::text_muted())
                                                .child(collapsed_summary),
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
                                    .when(is_running, |row| {
                                        row.child(block_action_btn(
                                            format!("inline-ai-stop-{pane_id}-{turn_id}"),
                                            "■ 停止",
                                            Theme::status_error(),
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.stop_active_ai_run_for(target, cx);
                                            }),
                                        ))
                                    })
                                    .when_some(undo_info, |row, (_lbl, cnt)| {
                                        let undo_label: &'static str = if cnt > 1 {
                                            "↶ 撤回"
                                        } else {
                                            "↶ 撤回修改"
                                        };
                                        row.child(block_action_btn(
                                            format!("inline-ai-undo-{pane_id}-{turn_id}"),
                                            undo_label,
                                            Theme::status_waiting(),
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.undo_last_ai_file_patch_for(target, cx);
                                            }),
                                        ))
                                    })
                                    .when(is_latest && !is_running, |row| {
                                        row.child(block_action_btn(
                                            format!("inline-ai-clear-{pane_id}-{turn_id}"),
                                            "清空会话",
                                            Theme::text_muted(),
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.clear_ai_conversation_for(target, cx);
                                            }),
                                        ))
                                    })
                                    .child(block_action_btn(
                                        format!("inline-ai-fold-{pane_id}-{turn_id}"),
                                        if collapsed { "▸ 展开" } else { "▾ 折叠" },
                                        Theme::text_secondary(),
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if let Some(entry) = this.pane_blocks.get_mut(&pane_id)
                                            {
                                                entry.toggle_collapse_agent_turn(turn_id);
                                            }
                                            cx.notify();
                                        }),
                                    )),
                            ),
                    )
                    // Body: display items + inline approval card + inline active run bar
                    .when(!collapsed, |col| {
                        col.child(
                            div()
                                .w_full()
                                .p(px(8.0))
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .font_family(Theme::UI_FONT_FAMILY)
                                .children(slice.iter().enumerate().map(|(offset, item)| {
                                    render_timeline_item_for(
                                        Some(target),
                                        display_start + offset,
                                        item,
                                        Some(pane_id),
                                        &mono_font,
                                        cx,
                                    )
                                })),
                        )
                        .when_some(pending_opt, |el, pending| {
                            el.child(render_pending_action_card_for(
                                Some(target),
                                pending,
                                &mono_font,
                                cx,
                            ))
                        })
                        .when_some(active_run_opt, |el, run| {
                            el.child(render_active_run_bar_for(Some(target), run, &eff_model, cx))
                        })
                    }),
            )
            .into_any_element()
    }
}
