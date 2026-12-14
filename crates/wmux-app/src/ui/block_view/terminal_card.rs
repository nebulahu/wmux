//! Terminal `CommandBlock` card rendering: completed cards, running live-PTY cards,
//! line-level selection rows, and sticky block headers.

use crate::ui::app_view::WmuxApp;
use crate::ui::block_state::{
    BlockTextPos, BlockTextSelection, MAX_EXPANDED_RENDER_LINES, MAX_FILTERED_RENDER_LINES,
    PaneBlockUiState, format_duration_ms, format_memory_bytes, word_bounds_in_str,
};
use crate::ui::block_view::line_element::BlockLineElement;
use crate::ui::block_view::virtualize::{StickyTarget, block_accent_color, block_status_badge};
use crate::ui::block_view::{
    AUTO_COLLAPSE_HEAD_LINES, AUTO_COLLAPSE_TAIL_LINES, CARD_HEADER_HEIGHT_PX,
};
use crate::ui::icons::{UiIcon, ui_icon};
use crate::ui::primitives::leaf_cwd_label as short_cwd_label;
use crate::ui::terminal_element::TerminalCanvas;
use crate::ui::terminal_links::extract_first_url_from_text;
use crate::ui::theme::Theme;
use crate::ui::win32_window;
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, ClipboardItem, Context, CursorStyle, FontWeight, Hsla, InteractiveElement,
    IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, Pixels, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use std::rc::Rc;
use wmux_protocol::ipc::ClientRequest;
use wmux_protocol::model::{
    BlockId, BlockLine, BlockState, CommandBlock, CommandBlockSummary, PaneId,
};

impl WmuxApp {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_completed_block_card(
        &self,
        pane_id: PaneId,
        block: &CommandBlock,
        ui: &PaneBlockUiState,
        auto_collapse_lines: usize,
        font_size: Pixels,
        line_h: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let block_id = block.summary.id;
        let selected = ui.selected_block == Some(block_id);
        let collapsed = ui.collapsed.contains(&block_id);
        let expanded_long = ui.expanded_long.contains(&block_id);
        let errors_only = ui.errors_only.contains(&block_id);
        let filter_open = ui.filter_open == Some(block_id);
        let filter_query = ui
            .filter_queries
            .get(&block_id)
            .cloned()
            .unwrap_or_default();
        let accent = block_accent_color(block.summary.state);
        let (status_label, status_color) = block_status_badge(block.summary.state);
        let is_err = matches!(
            block.summary.state,
            BlockState::Completed {
                exit_code: Some(c)
            } if c != 0
        );
        let duration_label = block
            .summary
            .finished_at_ms
            .map(|end| format_duration_ms(end.saturating_sub(block.summary.started_at_ms)));
        let cwd_short = short_cwd_label(block.summary.cwd.as_deref());
        let has_text_selection = ui
            .text_selection
            .is_some_and(|s| s.block_id == block_id && !s.is_empty());

        let status_bg = match block.summary.state {
            BlockState::Completed {
                exit_code: Some(0) | None,
            } => Theme::status_completed_tint(),
            BlockState::Completed {
                exit_code: Some(_),
            } => Theme::status_error_tint(),
            BlockState::Cancelled => Theme::status_waiting_tint(),
            BlockState::Running => Theme::accent_tint(),
        };

        let card_group = SharedString::from(format!("blk-grp-{pane_id}-{block_id}"));

        let header = div()
            .w_full()
            .min_h(px(CARD_HEADER_HEIGHT_PX))
            .pl(px(14.0))
            .pr(px(10.0))
            .py(px(6.0))
            .bg(if selected {
                Theme::bg_card_active()
            } else {
                Theme::bg_surface_elevated()
            })
            .border_b_1()
            .border_color(if collapsed {
                gpui::hsla(0.0, 0.0, 0.0, 0.0)
            } else {
                Theme::border_subtle()
            })
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .overflow_hidden()
                    .child(
                        div()
                            .id(SharedString::from(format!("blk-fold-{pane_id}-{block_id}")))
                            .flex_shrink_0()
                            .cursor_pointer()
                            .w(px(18.0))
                            .h(px(18.0))
                            .rounded(px(4.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(Theme::bg_card_hover()))
                            .child(ui_icon(
                                if collapsed {
                                    UiIcon::ChevronRight
                                } else {
                                    UiIcon::ChevronDown
                                },
                                12.0,
                                Theme::text_muted(),
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                    entry.toggle_collapsed(block_id);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px(px(6.0))
                            .py(px(1.5))
                            .rounded(px(5.0))
                            .bg(status_bg)
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(status_color)
                            .child(status_label),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .font_family(self.resolved_font_family.clone())
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(Theme::text_primary())
                            .child(block.summary.command.clone()),
                    )
                    .when_some(cwd_short, |el, dir| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(Theme::text_muted())
                                .child(dir),
                        )
                    })
                    .when_some(block.summary.git_branch.clone(), |el, br| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(Theme::accent_blue())
                                .child(format!("⎇ {br}")),
                        )
                    })
                    .when_some(duration_label, |el, dur| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(Theme::text_muted())
                                .child(dur),
                        )
                    })
                    .when(block.summary.total_lines > 0, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(Theme::text_muted())
                                .child(format!("{} 行", block.summary.total_lines)),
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
                    .opacity(if selected || is_err || has_text_selection || filter_open {
                        1.0
                    } else {
                        0.28
                    })
                    .group_hover(card_group.clone(), |s| s.opacity(1.0))
                    .font_family(Theme::UI_FONT_FAMILY)
                    .text_xs()
                    .when(has_text_selection, |bar| {
                        bar.child(
                            div()
                                .id(SharedString::from(format!("blk-cp-sel-{pane_id}-{block_id}")))
                                .cursor_pointer()
                                .px(px(6.0))
                                .py(px(1.5))
                                .rounded(px(4.0))
                                .bg(Theme::accent_blue())
                                .text_color(Theme::bg_canvas())
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("复制选中")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some((_, sel_txt)) = this
                                        .pane_blocks
                                        .get(&pane_id)
                                        .and_then(|e| e.extract_selected_block_text())
                                    {
                                        this.copy_text_with_toast(sel_txt, cx);
                                    }
                                })),
                        )
                        .child(block_action_btn(
                            format!("blk-ai-sel-{pane_id}-{block_id}"),
                            "✦ 问选中",
                            Theme::accent_blue(),
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some((_, sel_txt)) = this
                                    .pane_blocks
                                    .get(&pane_id)
                                    .and_then(|e| e.extract_selected_block_text())
                                {
                                    this.ask_ai_about_selection(pane_id, sel_txt, cx);
                                }
                            }),
                        ))
                    })
                    .child(block_action_btn(
                        format!("blk-cp-cmd-{pane_id}-{block_id}"),
                        "命令",
                        Theme::text_muted(),
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if let Some(cmd) = this
                                .pane_blocks
                                .get(&pane_id)
                                .and_then(|e| e.find_block(block_id))
                                .map(|b| b.summary.command.clone())
                            {
                                cx.write_to_clipboard(ClipboardItem::new_string(cmd));
                                this.show_toast("已复制命令", cx);
                            }
                        }),
                    ))
                    .child(block_action_btn(
                        format!("blk-cp-out-{pane_id}-{block_id}"),
                        "输出",
                        Theme::text_muted(),
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if let Some(out) = this
                                .pane_blocks
                                .get(&pane_id)
                                .and_then(|e| e.find_block(block_id))
                                .map(|b| b.plain_output())
                            {
                                cx.write_to_clipboard(ClipboardItem::new_string(out));
                                this.show_toast("已复制块输出", cx);
                            }
                        }),
                    ))
                    .child(
                        div()
                            .id(SharedString::from(format!("blk-rerun-{pane_id}-{block_id}")))
                            .cursor_pointer()
                            .w(px(22.0))
                            .h(px(22.0))
                            .rounded(px(5.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(Theme::bg_card_hover()))
                            .child(ui_icon(UiIcon::Refresh, 12.0, Theme::text_muted()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.rerun_block_command(pane_id, Some(block_id), cx);
                            })),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("blk-ai-{pane_id}-{block_id}")))
                            .cursor_pointer()
                            .px(px(7.0))
                            .py(px(2.5))
                            .rounded(px(6.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .bg(if is_err {
                                Theme::status_error_tint()
                            } else {
                                gpui::hsla(0.0, 0.0, 0.0, 0.0)
                            })
                            .text_color(if is_err {
                                Theme::status_error()
                            } else {
                                Theme::accent_blue()
                            })
                            .hover(|s| s.bg(Theme::accent_tint()))
                            .child(ui_icon(
                                UiIcon::Sparkles,
                                11.5,
                                if is_err {
                                    Theme::status_error()
                                } else {
                                    Theme::accent_blue()
                                },
                            ))
                            .child(if is_err { "一键诊断" } else { "AI" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                let blk = this
                                    .pane_blocks
                                    .get(&pane_id)
                                    .and_then(|e| e.find_block(block_id))
                                    .cloned();
                                if let Some(b) = blk {
                                    this.ask_ai_about_block(pane_id, &b, cx);
                                }
                            })),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("blk-flt-{pane_id}-{block_id}")))
                            .cursor_pointer()
                            .w(px(22.0))
                            .h(px(22.0))
                            .rounded(px(5.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(Theme::bg_card_hover()))
                            .child(ui_icon(
                                UiIcon::Filter,
                                12.0,
                                if filter_open || errors_only || !filter_query.is_empty() {
                                    Theme::accent_blue()
                                } else {
                                    Theme::text_muted()
                                },
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                    entry.toggle_filter_open(block_id);
                                    entry.selected_block = Some(block_id);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("blk-del-{pane_id}-{block_id}")))
                            .cursor_pointer()
                            .w(px(22.0))
                            .h(px(22.0))
                            .rounded(px(5.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(Theme::status_error_tint()))
                            .child(ui_icon(UiIcon::Close, 12.0, Theme::text_muted()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.delete_pane_block(pane_id, block_id, cx);
                            })),
                    ),
            );

        let show_filter_bar = !collapsed && (filter_open || errors_only || !filter_query.is_empty());

        let mut card = div()
            .id(SharedString::from(format!("blk-card-{pane_id}-{block_id}")))
            .group(card_group)
            .w_full()
            .rounded(px(12.0))
            .overflow_hidden()
            .border_1()
            .border_color(if selected {
                Theme::border_focus()
            } else if is_err {
                Theme::status_error()
            } else {
                Theme::border_subtle()
            })
            .bg(Theme::bg_card())
            .flex()
            .flex_row()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    window.focus(&this.focus_handle);
                    this.ai.unfocus_input();
                    this.search.input_focused = false;
                    if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                        entry.selected_block = Some(block_id);
                    }
                    cx.notify();
                }),
            )
            // Left 3px status accent stripe
            .child(div().w(px(3.0)).flex_shrink_0().bg(accent));

        let mut inner = div().flex_1().min_w_0().flex().flex_col().child(header);
        if !collapsed
            && let Some(fix_cmd) = self.agent_runtime.quick_fix(pane_id, block_id)
        {
            let fix_fill = fix_cmd.clone();
            let fix_run = fix_cmd.clone();
            inner = inner.child(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(4.0))
                    .bg(Theme::bg_titlebar())
                    .border_b_1()
                    .border_color(Theme::border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .text_xs()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(Theme::UI_FONT_FAMILY)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(Theme::status_waiting())
                                    .child("⚡ 建议修复:"),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .font_family(self.resolved_font_family.clone())
                                    .text_color(Theme::text_primary())
                                    .child(fix_cmd),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .font_family(Theme::UI_FONT_FAMILY)
                            .child(block_action_btn(
                                format!("blk-fix-fill-{pane_id}-{block_id}"),
                                "⇥ 填入",
                                Theme::accent_blue(),
                                cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    if this.is_warp_input_active(pane_id)
                                        && let Some(ui) = this.pane_blocks.get_mut(&pane_id)
                                    {
                                        ui.warp_input.set_text(&fix_fill);
                                        ui.warp_input.mode =
                                            crate::ui::warp_input::WarpInputMode::Shell;
                                        ui.pinned_to_bottom = true;
                                        cx.notify();
                                    } else {
                                        this.send_command_to_pane(pane_id, &fix_fill, false, cx);
                                    }
                                    window.focus(&this.focus_handle);
                                }),
                            ))
                            .child(block_action_btn(
                                format!("blk-fix-run-{pane_id}-{block_id}"),
                                "▶ 运行",
                                Theme::status_completed(),
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.send_command_to_pane(pane_id, &fix_run, true, cx);
                                }),
                            )),
                    ),
            );
        }

        if show_filter_bar {
            let query_display = if filter_query.is_empty() {
                "输入关键字筛选当前块输出（Esc 关闭）…".to_string()
            } else {
                filter_query.clone()
            };
            let query_is_empty = filter_query.is_empty();
            inner = inner.child(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(4.0))
                    .bg(Theme::bg_sidebar())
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
                            .flex_1()
                            .min_w_0()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .border_1()
                            .border_color(if filter_open {
                                Theme::border_focus()
                            } else {
                                Theme::border_subtle()
                            })
                            .bg(Theme::bg_canvas())
                            .text_color(if query_is_empty {
                                Theme::text_muted()
                            } else {
                                Theme::text_primary()
                            })
                            .child(query_display),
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
                                    .id(SharedString::from(format!(
                                        "blk-erronly-{pane_id}-{block_id}"
                                    )))
                                    .cursor_pointer()
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(if errors_only {
                                        Theme::status_error()
                                    } else {
                                        Theme::bg_card()
                                    })
                                    .text_color(if errors_only {
                                        Theme::bg_canvas()
                                    } else {
                                        Theme::text_secondary()
                                    })
                                    .child("仅看报错")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                            entry.toggle_errors_only(block_id);
                                        }
                                        cx.notify();
                                    })),
                            )
                            .when(!query_is_empty || errors_only, |el| {
                                el.child(block_action_btn(
                                    format!("blk-clr-flt-{pane_id}-{block_id}"),
                                    "清空",
                                    Theme::text_muted(),
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                            entry.clear_filter(block_id);
                                        }
                                        cx.notify();
                                    }),
                                ))
                            }),
                    ),
            );
        }

        if !collapsed {
            inner = inner.child(self.render_completed_block_body(
                pane_id,
                block,
                ui,
                expanded_long,
                auto_collapse_lines,
                &filter_query,
                errors_only,
                font_size,
                line_h,
                cx,
            ));
        }

        card = card.child(inner);
        card.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_completed_block_body(
        &self,
        pane_id: PaneId,
        block: &CommandBlock,
        ui: &PaneBlockUiState,
        expanded_long: bool,
        auto_collapse_lines: usize,
        filter_query: &str,
        errors_only: bool,
        font_size: Pixels,
        line_h: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let block_id = block.summary.id;
        if block.summary.alt_screen_used {
            let dur = block
                .summary
                .finished_at_ms
                .map(|end| format_duration_ms(end.saturating_sub(block.summary.started_at_ms)))
                .unwrap_or_else(|| "—".to_string());
            return div()
                .w_full()
                .px(px(12.0))
                .py(px(8.0))
                .font_family(Theme::UI_FONT_FAMILY)
                .text_xs()
                .text_color(Theme::text_muted())
                .child(format!(
                    "已运行全屏交互程序（耗时 {dur}）— 为避免 TUI 帧刷屏，仅保留执行记录摘要。"
                ))
                .into_any_element();
        }

        let _ = (filter_query, errors_only);

        let mut body = div()
            .w_full()
            .px(px(14.0))
            .py(px(8.0))
            .flex()
            .flex_col();

        if block.summary.truncated_head_lines > 0 {
            body = body.child(
                div()
                    .mb(px(4.0))
                    .font_family(Theme::UI_FONT_FAMILY)
                    .text_xs()
                    .text_color(Theme::text_muted())
                    .child(format!(
                        "… 原始输出共 {} 行，已按内存配额省略前部 {} 行 …",
                        block.summary.total_lines, block.summary.truncated_head_lines
                    )),
            );
        }

        if block.lines.is_empty() {
            return body
                .child(
                    div()
                        .font_family(Theme::UI_FONT_FAMILY)
                        .text_xs()
                        .text_color(Theme::text_muted())
                        .child("（无标准输出）"),
                )
                .into_any_element();
        }

        if let Some(filtered_rows) = ui.with_filtered_indices(block, |matched_indices| {
            let mut rows: Vec<AnyElement> = Vec::new();
            if matched_indices.is_empty() {
                rows.push(
                    div()
                        .font_family(Theme::UI_FONT_FAMILY)
                        .text_xs()
                        .text_color(Theme::text_muted())
                        .child("没有匹配当前筛选条件的输出行。")
                        .into_any_element(),
                );
            } else {
                if matched_indices.len() > MAX_FILTERED_RENDER_LINES {
                    rows.push(
                        div()
                            .mb(px(4.0))
                            .font_family(Theme::UI_FONT_FAMILY)
                            .text_xs()
                            .text_color(Theme::text_muted())
                            .child(format!(
                                "匹配共 {} 行，展示前 {MAX_FILTERED_RENDER_LINES} 行（可细化关键字或点「复制输出」）",
                                matched_indices.len()
                            ))
                            .into_any_element(),
                    );
                }
                for &orig_idx in matched_indices.iter().take(MAX_FILTERED_RENDER_LINES) {
                    if let Some(line) = block.lines.get(orig_idx) {
                        rows.push(self.render_block_line_row(
                            pane_id, block_id, orig_idx, line, ui, font_size, line_h, cx,
                        ));
                    }
                }
            }
            rows
        }) {
            body = body.children(filtered_rows);
            return body.into_any_element();
        }

        if !expanded_long && block.lines.len() > auto_collapse_lines {
            let omitted = block
                .lines
                .len()
                .saturating_sub(AUTO_COLLAPSE_HEAD_LINES + AUTO_COLLAPSE_TAIL_LINES);
            for (idx, line) in block.lines[..AUTO_COLLAPSE_HEAD_LINES].iter().enumerate() {
                body = body.child(self.render_block_line_row(
                    pane_id, block_id, idx, line, ui, font_size, line_h, cx,
                ));
            }
            body = body.child(
                div()
                    .my(px(4.0))
                    .px(px(10.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(Theme::bg_sidebar())
                    .border_1()
                    .border_color(Theme::border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .font_family(Theme::UI_FONT_FAMILY)
                    .text_xs()
                    .child(
                        div()
                            .text_color(Theme::text_muted())
                            .child(format!("… 已自动收起 {omitted} 行长输出 …")),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(block_action_btn(
                                format!("blk-exp-{pane_id}-{block_id}"),
                                "展开全部",
                                Theme::accent_blue(),
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                        entry.toggle_expanded_long(block_id);
                                    }
                                    cx.notify();
                                }),
                            ))
                            .child(block_action_btn(
                                format!("blk-exp-err-{pane_id}-{block_id}"),
                                "仅看报错",
                                Theme::status_error(),
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                        entry.toggle_errors_only(block_id);
                                    }
                                    cx.notify();
                                }),
                            ))
                            .child(block_action_btn(
                                format!("blk-exp-flt-{pane_id}-{block_id}"),
                                "块内筛选",
                                Theme::text_secondary(),
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                        entry.toggle_filter_open(block_id);
                                    }
                                    cx.notify();
                                }),
                            )),
                    ),
            );
            let tail_start = block.lines.len().saturating_sub(AUTO_COLLAPSE_TAIL_LINES);
            for (offset, line) in block.lines[tail_start..].iter().enumerate() {
                body = body.child(self.render_block_line_row(
                    pane_id,
                    block_id,
                    tail_start + offset,
                    line,
                    ui,
                    font_size,
                    line_h,
                    cx,
                ));
            }
        } else {
            // Cap rendered DOM children to MAX_EXPANDED_RENDER_LINES for steady 60fps; full text stays available via Copy/Filter.
            let render_limit = MAX_EXPANDED_RENDER_LINES;
            if block.lines.len() > render_limit {
                body = body.child(
                    div()
                        .mb(px(4.0))
                        .font_family(Theme::UI_FONT_FAMILY)
                        .text_xs()
                        .text_color(Theme::text_muted())
                        .child(format!(
                            "展示最近 {render_limit} / {} 行（完整内容可点「复制输出」或「🔍 筛选」）",
                            block.lines.len()
                        )),
                );
            }
            let start = block.lines.len().saturating_sub(render_limit);
            for (offset, line) in block.lines[start..].iter().enumerate() {
                body = body.child(self.render_block_line_row(
                    pane_id,
                    block_id,
                    start + offset,
                    line,
                    ui,
                    font_size,
                    line_h,
                    cx,
                ));
            }
            if expanded_long && block.lines.len() > auto_collapse_lines {
                body = body.child(
                    div()
                        .mt(px(4.0))
                        .flex()
                        .justify_end()
                        .child(block_action_btn(
                            format!("blk-recollapse-{pane_id}-{block_id}"),
                            "收起长输出",
                            Theme::text_muted(),
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                    entry.toggle_expanded_long(block_id);
                                }
                                cx.notify();
                            }),
                        )),
                );
            }
        }

        body.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_block_line_row(
        &self,
        pane_id: PaneId,
        block_id: BlockId,
        line_idx: usize,
        line: &BlockLine,
        ui: &PaneBlockUiState,
        font_size: Pixels,
        line_h: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let plain = line.plain_text();
        let line_char_len = plain.chars().count();
        let url_opt = extract_first_url_from_text(&plain);
        let selection_chars = ui
            .text_selection
            .and_then(|sel| sel.line_char_range(block_id, line_idx, line_char_len));
        let el = BlockLineElement {
            block_id,
            line_idx,
            line: line.clone(),
            font_family: self.resolved_font_family.clone(),
            font_size,
            line_height: line_h,
            selection_chars,
            geometries: Rc::clone(&ui.line_geometries),
        };
        let interactive_line = div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .cursor(CursorStyle::IBeam)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    window.focus(&this.focus_handle);
                    this.ai.unfocus_input();
                    this.search.input_focused = false;
                    this.selection = None;
                    if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                        entry.selected_block = Some(block_id);
                        let col = entry
                            .line_geometries
                            .borrow()
                            .get(&(block_id, line_idx))
                            .map(|g| g.hit_test_char(f32::from(ev.position.x)))
                            .unwrap_or(0);
                        if ev.click_count >= 3 {
                            entry.selecting_block = None;
                            entry.text_selection = Some(BlockTextSelection {
                                block_id,
                                start: BlockTextPos::new(line_idx, 0),
                                end: BlockTextPos::new(line_idx, line_char_len),
                            });
                        } else if ev.click_count == 2 {
                            let line_plain = entry
                                .find_block(block_id)
                                .and_then(|b| b.lines.get(line_idx))
                                .map(|l| l.plain_text())
                                .unwrap_or_default();
                            let (ws, we) = word_bounds_in_str(&line_plain, col);
                            entry.selecting_block = None;
                            entry.text_selection = Some(BlockTextSelection {
                                block_id,
                                start: BlockTextPos::new(line_idx, ws),
                                end: BlockTextPos::new(line_idx, we),
                            });
                        } else {
                            entry.selecting_block = Some(block_id);
                            entry.text_selection = Some(BlockTextSelection {
                                block_id,
                                start: BlockTextPos::new(line_idx, col),
                                end: BlockTextPos::new(line_idx, col),
                            });
                        }
                    }
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                if let Some(entry) = this.pane_blocks.get_mut(&pane_id)
                    && entry.selecting_block == Some(block_id)
                    && let Some(sel) = entry.text_selection.as_mut()
                {
                    let col = entry
                        .line_geometries
                        .borrow()
                        .get(&(block_id, line_idx))
                        .map(|g| g.hit_test_char(f32::from(ev.position.x)))
                        .unwrap_or(0);
                    let next_end = BlockTextPos::new(line_idx, col);
                    if sel.end != next_end {
                        sel.end = next_end;
                        cx.notify();
                    }
                }
            }))
            .child(el);

        if let Some(url) = url_opt {
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(interactive_line)
                .child(
                    div()
                        .flex_shrink_0()
                        .cursor_pointer()
                        .px(px(5.0))
                        .rounded(px(4.0))
                        .bg(Theme::bg_sidebar())
                        .text_xs()
                        .text_color(Theme::accent_blue())
                        .hover(|s| s.bg(Theme::bg_card_hover()))
                        .child("↗ 打开")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if !win32_window::open_external_url(&url) {
                                    this.show_toast("无法打开链接", cx);
                                }
                            }),
                        ),
                )
                .into_any_element()
        } else {
            div()
                .w_full()
                .flex()
                .flex_row()
                .child(interactive_line)
                .into_any_element()
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_running_block_card(
        &self,
        pane_id: PaneId,
        active: &CommandBlockSummary,
        ui: &PaneBlockUiState,
        now_ms: u64,
        body_height_px: f32,
        live_canvas: Option<TerminalCanvas>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let block_id = active.id;
        let selected = ui.selected_block == Some(block_id);
        let collapsed = ui.collapsed.contains(&block_id);
        let elapsed_str = format_duration_ms(now_ms.saturating_sub(active.started_at_ms));
        let cwd_short = short_cwd_label(active.cwd.as_deref());

        let header = div()
            .w_full()
            .min_h(px(CARD_HEADER_HEIGHT_PX))
            .pl(px(12.0))
            .pr(px(10.0))
            .py(px(5.0))
            .bg(Theme::bg_card_active())
            .border_b_1()
            .border_color(if collapsed {
                gpui::hsla(0.0, 0.0, 0.0, 0.0)
            } else {
                Theme::border_subtle()
            })
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(7.0))
                    .overflow_hidden()
                    .child(
                        div()
                            .id(SharedString::from(format!("run-fold-{pane_id}-{block_id}")))
                            .flex_shrink_0()
                            .cursor_pointer()
                            .px(px(3.0))
                            .text_xs()
                            .text_color(Theme::text_muted())
                            .child(if collapsed { "▸" } else { "▾" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                    entry.toggle_collapsed(block_id);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px(px(6.0))
                            .py(px(1.5))
                            .rounded(px(5.0))
                            .bg(Theme::accent_tint())
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::status_running())
                            .child(format!("● {elapsed_str}")),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .font_family(self.resolved_font_family.clone())
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(Theme::text_primary())
                            .child(active.command.clone()),
                    )
                    .when_some(cwd_short, |el, dir| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(Theme::text_muted())
                                .child(dir),
                        )
                    })
                    .when_some(active.process.clone(), |el, proc_info| {
                        let mem = format_memory_bytes(proc_info.memory_bytes);
                        let mut row = el
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(Theme::bg_sidebar())
                                    .text_xs()
                                    .text_color(Theme::text_secondary())
                                    .child(format!("{} #{}", proc_info.name, proc_info.pid)),
                            )
                            .when(!mem.is_empty(), |r| {
                                r.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(Theme::text_muted())
                                        .child(mem),
                                )
                            });
                        for port in proc_info.listening_ports.into_iter().take(3) {
                            let url = format!("http://localhost:{port}");
                            row = row.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "run-port-{pane_id}-{block_id}-{port}"
                                    )))
                                    .flex_shrink_0()
                                    .cursor_pointer()
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(Theme::bg_canvas())
                                    .border_1()
                                    .border_color(Theme::accent_blue())
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(Theme::accent_blue())
                                    .hover(|s| s.bg(Theme::bg_card_hover()))
                                    .child(format!(":{port} ↗"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if !win32_window::open_external_url(&url) {
                                            this.show_toast("无法打开浏览器端口链接", cx);
                                        }
                                    })),
                            );
                        }
                        row
                    }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .font_family(Theme::UI_FONT_FAMILY)
                    .text_xs()
                    .child(block_action_btn(
                        format!("run-stop-{pane_id}-{block_id}"),
                        "■ 停止",
                        Theme::status_waiting(),
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.stop_pane_process(pane_id, false, cx);
                        }),
                    ))
                    .child(block_action_btn(
                        format!("run-kill-{pane_id}-{block_id}"),
                        "☠ 强杀",
                        Theme::status_error(),
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.stop_pane_process(pane_id, true, cx);
                        }),
                    ))
                    .child(block_action_btn(
                        format!("run-restart-{pane_id}-{block_id}"),
                        "↻ 重启",
                        Theme::accent_blue(),
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.rerun_block_command(pane_id, Some(block_id), cx);
                        }),
                    ))
                    .child(block_action_btn(
                        format!("run-full-{pane_id}-{block_id}"),
                        "⤢ 全屏",
                        Theme::text_secondary(),
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                entry.running_fullscreen = true;
                                entry.clear_selection();
                            }
                            cx.notify();
                        }),
                    )),
            );

        div()
            .id(SharedString::from(format!("run-card-{pane_id}-{block_id}")))
            .relative()
            .w_full()
            .flex_shrink_0()
            .rounded(px(10.0))
            .overflow_hidden()
            .border_1()
            .border_color(if selected {
                Theme::border_focus()
            } else {
                Theme::status_running()
            })
            .bg(Theme::bg_card())
            .flex()
            .flex_col()
            .child(header)
            .when_some(live_canvas, |el, canvas| {
                el.child(
                    div()
                        .w_full()
                        .h(px(body_height_px))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, window, cx| {
                                window.focus(&this.focus_handle);
                                if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                    entry.clear_selection();
                                }
                                this.bridge.send(ClientRequest::FocusPane { pane_id });
                                cx.notify();
                            }),
                        )
                        .child(canvas),
                )
            })
            // Overlay 3px left status stripe without shifting inner canvas width relative to Prompt Dock & Alt-Screen.
            .child(
                div()
                    .absolute()
                    .left(px(0.0))
                    .top(px(0.0))
                    .bottom(px(0.0))
                    .w(px(3.0))
                    .bg(Theme::status_running()),
            )
            .into_any_element()
    }

    pub(super) fn render_sticky_header(
        &self,
        pane_id: PaneId,
        target: StickyTarget,
        now_ms: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match target {
            StickyTarget::Completed {
                block_id,
                state,
                command,
            } => {
                let (status_label, status_color) = block_status_badge(state);
                div()
                    .w_full()
                    .h(px(30.0))
                    .px(px(10.0))
                    .rounded_b(px(6.0))
                    .bg(Theme::bg_modal())
                    .border_1()
                    .border_color(Theme::border_focus())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(status_color)
                                    .child(status_label),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .font_family(self.resolved_font_family.clone())
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(Theme::text_primary())
                                    .child(command),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(block_action_btn(
                                format!("sticky-cp-{pane_id}-{block_id}"),
                                "复制输出",
                                Theme::text_secondary(),
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(out) = this
                                        .pane_blocks
                                        .get(&pane_id)
                                        .and_then(|e| e.find_block(block_id))
                                        .map(|b| b.plain_output())
                                    {
                                        cx.write_to_clipboard(ClipboardItem::new_string(out));
                                        this.show_toast("已复制块输出", cx);
                                    }
                                }),
                            ))
                            .child(block_action_btn(
                                format!("sticky-fold-{pane_id}-{block_id}"),
                                "折叠",
                                Theme::text_secondary(),
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                        entry.toggle_collapsed(block_id);
                                    }
                                    cx.notify();
                                }),
                            )),
                    )
                    .into_any_element()
            }
            StickyTarget::AgentTurn {
                turn_id,
                title,
                is_running,
            } => {
                let badge = if is_running { "✦ AI 运行中" } else { "✦ AI" };
                let badge_color = if is_running {
                    Theme::status_running()
                } else {
                    Theme::accent_blue()
                };
                div()
                    .w_full()
                    .h(px(30.0))
                    .px(px(10.0))
                    .rounded_b(px(6.0))
                    .bg(Theme::bg_modal())
                    .border_1()
                    .border_color(badge_color)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .overflow_hidden()
                            .font_family(Theme::UI_FONT_FAMILY)
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(badge_color)
                                    .child(badge),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_xs()
                                    .text_color(Theme::text_primary())
                                    .child(title),
                            ),
                    )
                    .child(block_action_btn(
                        format!("sticky-agent-fold-{pane_id}-{turn_id}"),
                        "折叠",
                        Theme::text_secondary(),
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                entry.toggle_collapse_agent_turn(turn_id);
                            }
                            cx.notify();
                        }),
                    ))
                    .into_any_element()
            }
            StickyTarget::Running {
                block_id,
                started_at_ms,
                command,
            } => {
                let elapsed = format_duration_ms(now_ms.saturating_sub(started_at_ms));
                div()
                    .w_full()
                    .h(px(30.0))
                    .px(px(10.0))
                    .rounded_b(px(6.0))
                    .bg(Theme::bg_modal())
                    .border_1()
                    .border_color(Theme::status_running())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(Theme::status_running())
                                    .child(format!("● {elapsed}")),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .font_family(self.resolved_font_family.clone())
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(Theme::text_primary())
                                    .child(command),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(block_action_btn(
                                format!("sticky-stop-{pane_id}-{block_id}"),
                                "■ 停止",
                                Theme::status_waiting(),
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.stop_pane_process(pane_id, false, cx);
                                }),
                            ))
                            .child(block_action_btn(
                                format!("sticky-restart-{pane_id}-{block_id}"),
                                "↻ 重启",
                                Theme::accent_blue(),
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.rerun_block_command(pane_id, Some(block_id), cx);
                                }),
                            )),
                    )
                    .into_any_element()
            }
        }
    }
}

pub(super) fn block_action_btn(
    id: String,
    label: &'static str,
    color: Hsla,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(SharedString::from(id))
        .cursor_pointer()
        .px(px(6.0))
        .py(px(2.0))
        .rounded(px(5.0))
        .text_color(color)
        .hover(|s| {
            s.bg(Theme::bg_card_hover())
                .text_color(Theme::text_primary())
        })
        .child(label)
        .on_click(on_click)
}
