//! Shared AI timeline item rendering (UserBubble, AssistantBubble with cached Markdown,
//! collapsible ToolStep, and SystemNotice) reused by both the AI sidebar and inline pane cards.

use crate::ai::{MarkdownSegment, split_markdown_segments};
use crate::ui::ai_panel::target_id_prefix;
use crate::ui::ai_session::{AgentDisplayItem, AgentSessionTarget, ToolStepStatus};
use crate::ui::app_view::WmuxApp;
use crate::ui::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use wmux_protocol::model::PaneId;

/// Bounded render-side cache for parsed Markdown segments of completed assistant bubbles so
/// scrolling or cursor-blink frames never re-parse immutable historical turns.
fn cached_markdown_segments(
    bubble_id: u64,
    content: &str,
    streaming: bool,
) -> std::sync::Arc<[MarkdownSegment]> {
    use std::collections::HashMap;
    use std::hash::{Hash, Hasher};
    use std::sync::{Arc, Mutex, OnceLock};

    type MarkdownCacheKey = (u64, usize, u64);
    type MarkdownSegmentCache = Mutex<HashMap<MarkdownCacheKey, Arc<[MarkdownSegment]>>>;

    if streaming {
        return Arc::from(split_markdown_segments(content));
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    content.hash(&mut hasher);
    let key: MarkdownCacheKey = (bubble_id, content.len(), hasher.finish());

    static CACHE: OnceLock<MarkdownSegmentCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(hit) = guard.get(&key)
    {
        return hit.clone();
    }
    let parsed: Arc<[MarkdownSegment]> = Arc::from(split_markdown_segments(content));
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 256 {
            guard.clear();
        }
        guard.insert(key, parsed.clone());
    }
    parsed
}

pub(crate) fn render_timeline_item_for(
    target: Option<AgentSessionTarget>,
    item_idx: usize,
    item: &AgentDisplayItem,
    active_pane_id: Option<PaneId>,
    mono_font: &SharedString,
    cx: &mut Context<WmuxApp>,
) -> gpui::AnyElement {
    let pfx = target_id_prefix(target);
    match item {
        AgentDisplayItem::UserBubble {
            prompt,
            attached_screen,
        } => {
            let prompt_copy = prompt.clone();
            div()
                .w_full()
                .flex()
                .flex_col()
                .items_end()
                .child(
                    div()
                        .max_w(px(520.0))
                        .px(px(12.0))
                        .py(px(8.0))
                        .rounded(px(12.0))
                        .bg(Theme::accent_tint())
                        .border_1()
                        .border_color(Theme::border_strong())
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .text_xs()
                        .when(*attached_screen, |el| {
                            el.child(
                                div()
                                    .text_color(Theme::accent_blue())
                                    .child("📎 已附带终端上下文"),
                            )
                        })
                        .child(div().text_color(Theme::text_primary()).child(prompt.clone()))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .justify_end()
                                .child(
                                    div()
                                        .id(SharedString::from(format!("ai-user-copy-{pfx}-{item_idx}")))
                                        .px(px(5.0))
                                        .py(px(1.0))
                                        .rounded(px(3.0))
                                        .cursor_pointer()
                                        .text_color(Theme::text_muted())
                                        .hover(|s| {
                                            s.bg(Theme::bg_card_hover())
                                                .text_color(Theme::text_primary())
                                        })
                                        .child("复制")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.copy_text_with_toast(prompt_copy.clone(), cx);
                                        })),
                                ),
                        ),
                )
                .into_any_element()
        }

        AgentDisplayItem::AssistantBubble {
            id,
            reasoning,
            reasoning_expanded,
            content,
            streaming,
        } => {
            let id = *id;
            let reasoning_expanded = *reasoning_expanded;
            let streaming = *streaming;
            let segments = cached_markdown_segments(id, content, streaming);
            let mono = mono_font.clone();
            div()
                .w_full()
                .p(px(12.0))
                .rounded(px(10.0))
                .bg(Theme::bg_card())
                .border_1()
                .border_color(Theme::border_subtle())
                .flex()
                .flex_col()
                .gap(px(8.0))
                .text_xs()
                .when(!reasoning.trim().is_empty(), |el| {
                    let reason_text = reasoning.trim().to_string();
                    let show_inline_summary =
                        !reasoning_expanded && (content.trim().is_empty() || streaming);
                    let inline_preview: Option<String> = if show_inline_summary {
                        let pick_line = if streaming {
                            reason_text.lines().rev().map(str::trim).find(|l| !l.is_empty())
                        } else {
                            reason_text.lines().map(str::trim).find(|l| !l.is_empty())
                        };
                        pick_line.map(|line| {
                            let clipped: String = line.chars().take(84).collect();
                            if line.chars().count() > 84 {
                                format!("{clipped}…")
                            } else {
                                clipped
                            }
                        })
                    } else {
                        None
                    };
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!("ai-reason-toggle-{pfx}-{id}-{item_idx}")))
                                    .cursor_pointer()
                                    .text_color(Theme::text_muted())
                                    .hover(|s| s.text_color(Theme::text_secondary()))
                                    .child(if reasoning_expanded {
                                        "▾ 思考过程（点击收起）".to_string()
                                    } else if let Some(preview) = inline_preview {
                                        format!("▸ 意图摘要：{preview}")
                                    } else {
                                        "▸ 思考过程（点击展开）".to_string()
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(t) = target
                                            && let Some(sess) =
                                                this.ai.session_for_target_mut_existing(t)
                                            && let Some(AgentDisplayItem::AssistantBubble {
                                                reasoning_expanded: exp,
                                                ..
                                            }) = sess.display_items.get_mut(item_idx)
                                        {
                                            *exp = !*exp;
                                            if let Some(pid) = t.pane_id()
                                                && let Some(ui) = this.pane_blocks.get(&pid)
                                            {
                                                ui.measured_agent_heights.borrow_mut().clear();
                                            }
                                            cx.notify();
                                        }
                                    })),
                            )
                            .when(reasoning_expanded, |r_el| {
                                let reason_copy = reason_text.clone();
                                r_el.child(
                                    div()
                                        .p(px(7.0))
                                        .rounded(px(5.0))
                                        .bg(Theme::bg_canvas())
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.0))
                                        .child(
                                            div()
                                                .text_color(Theme::text_muted())
                                                .child(reason_text),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .justify_end()
                                                .child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "ai-reason-copy-{pfx}-{id}-{item_idx}"
                                                        )))
                                                        .px(px(6.0))
                                                        .py(px(1.5))
                                                        .rounded(px(3.0))
                                                        .cursor_pointer()
                                                        .bg(Theme::bg_card())
                                                        .hover(|s| {
                                                            s.bg(Theme::bg_card_hover())
                                                                .text_color(Theme::text_primary())
                                                        })
                                                        .text_color(Theme::text_muted())
                                                        .child("复制思考")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.copy_text_with_toast(
                                                                    reason_copy.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                ),
                                        ),
                                )
                            }),
                    )
                })
                .children(segments.iter().enumerate().map(|(seg_idx, seg)| match seg {
                    MarkdownSegment::Prose(prose) => div()
                        .text_color(Theme::text_primary())
                        .child(prose.clone())
                        .into_any_element(),
                    MarkdownSegment::CodeBlock { language, code } => {
                        let code_run = code.clone();
                        let code_fill = code.clone();
                        let code_copy = code.clone();
                        let lang_label = if language.is_empty() {
                            "shell".to_string()
                        } else {
                            language.clone()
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
                                                            "code-run-{pfx}-{id}-{seg_idx}"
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
                                                            "code-fill-{pfx}-{id}-{seg_idx}"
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
                                                                if this.is_warp_input_active(pid)
                                                                    && let Some(ui) = this.pane_blocks.get_mut(&pid)
                                                                {
                                                                    ui.warp_input.set_text(&code_fill);
                                                                    ui.pinned_to_bottom = true;
                                                                    cx.notify();
                                                                } else {
                                                                    this.send_command_to_pane(
                                                                        pid,
                                                                        &code_fill,
                                                                        false,
                                                                        cx,
                                                                    );
                                                                }
                                                                window.focus(&this.focus_handle);
                                                            },
                                                        )),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "code-copy-{pfx}-{id}-{seg_idx}"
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
                                    .child(code.clone()),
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
                .when(!content.trim().is_empty(), |el| {
                    let full_copy = content.clone();
                    el.child(
                        div()
                            .pt(px(4.0))
                            .border_t_1()
                            .border_color(Theme::border_subtle())
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!("ai-reply-copy-{pfx}-{id}-{item_idx}")))
                                    .px(px(7.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .bg(Theme::bg_sidebar())
                                    .border_1()
                                    .border_color(Theme::border_subtle())
                                    .hover(|s| {
                                        s.bg(Theme::bg_card_hover())
                                            .text_color(Theme::accent_blue())
                                    })
                                    .text_color(Theme::text_secondary())
                                    .child("📋 复制回复")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_text_with_toast(full_copy.clone(), cx);
                                    })),
                            ),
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
            let expanded = *expanded;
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
                        .id(SharedString::from(format!("tool-step-{pfx}-{call_id}-{item_idx}")))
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
                            if let Some(t) = target
                                && let Some(sess) = this.ai.session_for_target_mut_existing(t)
                                && let Some(AgentDisplayItem::ToolStep { expanded: exp, .. }) =
                                    sess.display_items.get_mut(item_idx)
                            {
                                *exp = !*exp;
                                if let Some(pid) = t.pane_id()
                                    && let Some(ui) = this.pane_blocks.get(&pid)
                                {
                                    ui.measured_agent_heights.borrow_mut().clear();
                                }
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
                                        .child(summary.clone()),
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
                .when_some(output_preview.as_deref().filter(|_| expanded), |el, preview| {
                    let full_preview = preview.to_string();
                    let clipped: String = preview.lines().take(24).collect::<Vec<_>>().join("\n");
                    el.child(
                        div()
                            .p(px(6.0))
                            .rounded(px(4.0))
                            .bg(Theme::bg_sidebar())
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .font_family(mono)
                                    .text_color(Theme::text_secondary())
                                    .child(clipped),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_end()
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "tool-out-copy-{pfx}-{call_id}-{item_idx}"
                                            )))
                                            .px(px(6.0))
                                            .py(px(1.5))
                                            .rounded(px(3.0))
                                            .cursor_pointer()
                                            .bg(Theme::bg_card())
                                            .hover(|s| {
                                                s.bg(Theme::bg_card_hover())
                                                    .text_color(Theme::accent_blue())
                                            })
                                            .text_color(Theme::text_secondary())
                                            .child("复制输出")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_text_with_toast(
                                                    full_preview.clone(),
                                                    cx,
                                                );
                                            })),
                                    ),
                            ),
                    )
                })
                .into_any_element()
        }

        AgentDisplayItem::SystemNotice { text, is_error } => {
            let is_error = *is_error;
            let notice_copy = text.clone();
            div()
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
                .flex()
                .flex_row()
                .items_start()
                .justify_between()
                .gap(px(6.0))
                .text_xs()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(if is_error {
                            Theme::status_error()
                        } else {
                            Theme::status_waiting()
                        })
                        .child(text.clone()),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("ai-notice-copy-{pfx}-{item_idx}")))
                        .flex_shrink_0()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .cursor_pointer()
                        .text_color(Theme::text_muted())
                        .hover(|s| {
                            s.bg(Theme::bg_card_hover())
                                .text_color(Theme::text_primary())
                        })
                        .child("复制")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.copy_text_with_toast(notice_copy.clone(), cx);
                        })),
                )
                .into_any_element()
        }
    }
}
