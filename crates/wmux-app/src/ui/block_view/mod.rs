//! Unified Warp Block & Inline AI Timeline pane view.

mod agent_card;
mod line_element;
mod terminal_card;
mod virtualize;

pub use virtualize::{
    BlockSlot, compute_live_slice, compute_scroll_into_view_y, compute_virtualized_range,
    count_rendered_lines, estimate_completed_block_height,
};

use crate::ui::ai_panel::InlineTurnAnchor;
use crate::ui::app_view::WmuxApp;
use crate::ui::block_state::{TimelineEntry, build_merged_timeline, now_epoch_ms};
use crate::ui::block_view::virtualize::{
    estimate_inline_agent_turn_height, resolve_sticky_target,
};
use crate::ui::icons::{UiIcon, ui_icon};
use crate::ui::primitives::leaf_cwd_label as short_cwd_label;
use crate::ui::terminal_element::{
    BoundsObserverElement, TerminalCanvas, TerminalMetrics, WarpInputHostElement,
};
use crate::ui::theme::Theme;
use crate::ui::warp_input::{
    WarpInputHandlers, WarpInputRenderProps, detect_shell_continuation_prompt,
    render_warp_input_dock, should_use_warp_input,
};
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Point, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use std::rc::Rc;
use std::sync::Arc;
use wmux_protocol::ipc::ClientRequest;
use wmux_protocol::model::{BlockId, PaneId, TerminalScreen};

pub(super) const AUTO_COLLAPSE_HEAD_LINES: usize = 10;
pub(super) const AUTO_COLLAPSE_TAIL_LINES: usize = 20;
pub(super) const CARD_HEADER_HEIGHT_PX: f32 = 36.0;
pub(super) const CARD_CHROME_EXTRA_PX: f32 = 24.0;
pub(super) const CARD_GAP_PX: f32 = 10.0;
pub(super) const LIST_PADDING_Y_PX: f32 = 12.0;
pub(super) const VIRTUAL_OVERSCAN_PX: f32 = 400.0;

impl WmuxApp {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_block_pane_body(
        &self,
        pane_id: PaneId,
        screen: Option<Arc<TerminalScreen>>,
        is_active: bool,
        on_metrics: Rc<dyn Fn(PaneId, TerminalMetrics)>,
        live_canvas_builder: impl FnOnce(usize, Hsla) -> TerminalCanvas,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(ui) = self.pane_blocks.get(&pane_id) else {
            let canvas = live_canvas_builder(0, Theme::bg_canvas());
            return div().size_full().child(canvas).into_any_element();
        };

        let line_h_f32 = self
            .metrics
            .borrow()
            .get(&pane_id)
            .map(|m| f32::from(m.line_height))
            .filter(|h| *h >= 12.0)
            .unwrap_or_else(|| (self.config.font_size * self.config.line_height).ceil().max(15.0));
        let line_h = px(line_h_f32);
        let font_size = px(self.config.font_size);
        let auto_collapse_lines = self.config.blocks.auto_collapse_lines.max(32);
        let now_ms = now_epoch_ms();
        let has_running = ui.active_block.is_some();

        let (live_start_row, live_vis_rows) = compute_live_slice(screen.as_deref(), has_running);
        // `TerminalCanvas` applies `pad_y = 6.0` (12px total); +2px breathing room ensures
        // the bottom rendered row and cursor are never clipped.
        let running_body_h_px = (live_vis_rows as f32 * line_h_f32 + 14.0).max(64.0);
        let dock_min_h = (line_h_f32 + 14.0).max(32.0);
        let dock_max_h = (8.0 * line_h_f32 + 14.0).max(170.0);
        let dock_body_h_px = (live_vis_rows as f32 * line_h_f32 + 14.0).clamp(dock_min_h, dock_max_h);

        let scroll_bounds = ui.scroll_handle.bounds();
        let scroll_w = f32::from(scroll_bounds.size.width);
        let viewport_h = f32::from(scroll_bounds.size.height);
        if scroll_w > 1.0 {
            ui.sync_layout_metrics(scroll_w, line_h_f32);
        }

        let pane_sess = self.ai.pane_session(pane_id);
        let pane_turns: &[InlineTurnAnchor] = pane_sess
            .map(|s| s.inline_turns.as_slice())
            .unwrap_or(&[]);
        let timeline = build_merged_timeline(&ui.blocks, pane_turns);

        // Compute slot positions using exact measured heights where available, falling back
        // to cached, cap-consistent estimates for blocks/turns not yet rendered.
        let mut slots = Vec::with_capacity(timeline.len());
        let mut cursor_y = LIST_PADDING_Y_PX;
        {
            let measured_term = ui.measured_heights.borrow();
            let measured_agent = ui.measured_agent_heights.borrow();
            for (slot_idx, entry) in timeline.iter().enumerate() {
                let (slot_block_id, h) = match *entry {
                    TimelineEntry::Terminal { block_idx, block_id } => {
                        let block = &ui.blocks[block_idx];
                        let h = measured_term
                            .get(&block_id)
                            .copied()
                            .unwrap_or_else(|| {
                                estimate_completed_block_height(
                                    block,
                                    ui,
                                    auto_collapse_lines,
                                    line_h_f32,
                                )
                            });
                        (block_id, h)
                    }
                    TimelineEntry::AgentTurn { turn_idx, turn_id } => {
                        let is_latest = turn_idx + 1 == pane_turns.len();
                        let h = if is_latest
                            && pane_sess.is_some_and(|s| s.is_running() || s.pending_action.is_some())
                        {
                            // Always re-estimate/auto-measure active streaming/approval turns so
                            // virtualization never clips newly arrived tokens or diff cards.
                            pane_sess
                                .and_then(|s| {
                                    s.inline_turns.get(turn_idx).map(|t| {
                                        measured_agent
                                            .get(&turn_id)
                                            .copied()
                                            .unwrap_or_else(|| {
                                                estimate_inline_agent_turn_height(
                                                    t, s, ui, is_latest,
                                                )
                                            })
                                    })
                                })
                                .unwrap_or(120.0)
                        } else {
                            measured_agent
                                .get(&turn_id)
                                .copied()
                                .unwrap_or_else(|| {
                                    pane_sess
                                        .and_then(|s| {
                                            s.inline_turns.get(turn_idx).map(|t| {
                                                estimate_inline_agent_turn_height(
                                                    t, s, ui, is_latest,
                                                )
                                            })
                                        })
                                        .unwrap_or(100.0)
                                })
                        };
                        (BlockId(0), h)
                    }
                };
                slots.push(BlockSlot {
                    index: slot_idx,
                    block_id: slot_block_id,
                    top: cursor_y,
                    height: h,
                });
                cursor_y += h + CARD_GAP_PX;
            }
        }
        let running_slot = ui.active_block.as_ref().map(|active| {
            let h = if ui.collapsed.contains(&active.id) {
                CARD_HEADER_HEIGHT_PX + 6.0
            } else {
                CARD_HEADER_HEIGHT_PX + running_body_h_px + 2.0
            };
            let top = cursor_y;
            cursor_y += h + CARD_GAP_PX;
            (top, h)
        });
        let total_content_h = if slots.is_empty() && running_slot.is_none() {
            LIST_PADDING_Y_PX * 2.0
        } else {
            cursor_y - CARD_GAP_PX + LIST_PADDING_Y_PX
        };

        let mut scroll_y = (-f32::from(ui.scroll_handle.offset().y)).max(0.0);
        let effective_vh = if viewport_h > 1.0 { viewport_h } else { 800.0 };

        // Apply pending keyboard scroll-into-view (`Ctrl+Up` / `Ctrl+Down`) before computing
        // virtualized range and sticky header so the selected block appears on the exact same frame.
        if let Some(target_id) = ui.pending_scroll_to_block.take() {
            let target_bounds = slots
                .iter()
                .find(|s| s.block_id == target_id)
                .map(|s| (s.top, s.height))
                .or_else(|| {
                    ui.active_block
                        .as_ref()
                        .filter(|a| a.id == target_id)
                        .and(running_slot)
                });
            if let Some((top, h)) = target_bounds {
                let next_y = compute_scroll_into_view_y(
                    scroll_y,
                    viewport_h,
                    top,
                    h,
                    total_content_h,
                );
                ui.scroll_handle.set_offset(Point::new(px(0.0), px(-next_y)));
                scroll_y = next_y;
            }
        } else if ui.pinned_to_bottom && viewport_h <= 1.0 {
            scroll_y = (total_content_h - effective_vh).max(0.0);
        }

        let (vis_range, top_spacer_px, bottom_spacer_px) = compute_virtualized_range(
            &slots,
            scroll_y,
            effective_vh,
            VIRTUAL_OVERSCAN_PX,
            CARD_GAP_PX,
        );

        let sticky = resolve_sticky_target(
            &slots,
            &timeline,
            ui,
            pane_sess,
            running_slot,
            scroll_y,
        );
        let scroll_handle = ui.scroll_handle.clone();
        let scrolled_up = !ui.pinned_to_bottom && scroll_y > 12.0;

        let mut list = div()
            .id(SharedString::from(format!("block-scroll-{pane_id}")))
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&scroll_handle)
            .px(px(14.0))
            .py(px(LIST_PADDING_Y_PX))
            .flex()
            .flex_col()
            .gap(px(CARD_GAP_PX))
            .on_scroll_wheel(cx.listener(move |this, ev: &gpui::ScrollWheelEvent, _, cx| {
                if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                    let dy = match ev.delta {
                        gpui::ScrollDelta::Lines(p) => p.y,
                        gpui::ScrollDelta::Pixels(p) => f32::from(p.y),
                    };
                    if dy > 0.0 {
                        entry.pinned_to_bottom = false;
                    }
                    cx.notify();
                }
            }));

        if timeline.is_empty() && ui.active_block.is_none() {
            let ws_meta = self.pane_info(pane_id).and_then(|p| {
                self.state
                    .workspaces
                    .iter()
                    .find(|w| w.id == p.workspace_id)
            });
            let empty_title = ws_meta
                .map(|w| format!("{} 工作台已就绪", w.name))
                .unwrap_or_else(|| "wmux 工作台已就绪".to_string());
            let empty_cwd = self
                .pane_info(pane_id)
                .and_then(|p| self.effective_pane_cwd_string(p.workspace_id, Some(pane_id)))
                .or_else(|| ws_meta.and_then(|w| w.cwd.clone()))
                .unwrap_or_default();
            let empty_branch = ws_meta.and_then(|w| w.git.as_ref().map(|g| g.branch.clone()));
            let subtitle = match (empty_cwd.is_empty(), empty_branch) {
                (false, Some(br)) => format!("{empty_cwd} · {br}"),
                (false, None) => empty_cwd,
                (true, Some(br)) => br,
                (true, None) => String::new(),
            };
            list = list.child(
                div()
                    .w_full()
                    .flex_1()
                    .min_h(px(220.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(14.0))
                    .font_family(Theme::UI_FONT_FAMILY)
                    .child(
                        div()
                            .w(px(44.0))
                            .h(px(44.0))
                            .rounded(px(14.0))
                            .bg(Theme::bg_card())
                            .border_1()
                            .border_color(Theme::border_strong())
                            .shadow(Theme::shadow_floating())
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(ui_icon(UiIcon::Terminal, 20.0, Theme::accent_blue())),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(Theme::text_primary())
                                    .child(empty_title),
                            )
                            .when(!subtitle.is_empty(), |col| {
                                col.child(
                                    div()
                                        .font_family(self.resolved_font_family.clone())
                                        .text_xs()
                                        .text_color(Theme::text_muted())
                                        .child(subtitle),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_wrap()
                            .justify_center()
                            .gap(px(8.0))
                            .text_xs()
                            .text_color(Theme::text_secondary())
                            .child(
                                div()
                                    .px(px(9.0))
                                    .py(px(4.0))
                                    .rounded(px(8.0))
                                    .bg(Theme::bg_card())
                                    .border_1()
                                    .border_color(Theme::border_subtle())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(crate::ui::primitives::kbd_chip(
                                        "Ctrl+I",
                                        self.resolved_font_family.clone(),
                                    ))
                                    .child("切 AI"),
                            )
                            .child(
                                div()
                                    .px(px(9.0))
                                    .py(px(4.0))
                                    .rounded(px(8.0))
                                    .bg(Theme::bg_card())
                                    .border_1()
                                    .border_color(Theme::border_subtle())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(crate::ui::primitives::kbd_chip(
                                        "#",
                                        self.resolved_font_family.clone(),
                                    ))
                                    .child("生成命令"),
                            )
                            .child(
                                div()
                                    .px(px(9.0))
                                    .py(px(4.0))
                                    .rounded(px(8.0))
                                    .bg(Theme::bg_card())
                                    .border_1()
                                    .border_color(Theme::border_subtle())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(crate::ui::primitives::kbd_chip(
                                        "@",
                                        self.resolved_font_family.clone(),
                                    ))
                                    .child("引用上下文"),
                            )
                            .child(
                                div()
                                    .px(px(9.0))
                                    .py(px(4.0))
                                    .rounded(px(8.0))
                                    .bg(Theme::bg_card())
                                    .border_1()
                                    .border_color(Theme::border_subtle())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(crate::ui::primitives::kbd_chip(
                                        "Ctrl+P",
                                        self.resolved_font_family.clone(),
                                    ))
                                    .child("命令面板"),
                            ),
                    ),
            );
        }

        if top_spacer_px > 0.0 {
            list = list.child(div().w_full().h(px(top_spacer_px)).flex_shrink_0());
        }

        let pane_ws_id = self.pane_info(pane_id).map(|p| p.workspace_id);
        for slot_idx in vis_range {
            match timeline[slot_idx] {
                TimelineEntry::Terminal { block_idx, block_id } => {
                    let block = &ui.blocks[block_idx];
                    let heights_rc = Rc::clone(&ui.measured_heights);
                    let card_el = self.render_completed_block_card(
                        pane_id,
                        block,
                        ui,
                        auto_collapse_lines,
                        font_size,
                        line_h,
                        cx,
                    );
                    list = list.child(BoundsObserverElement::auto_height(card_el, move |b| {
                        let h = f32::from(b.size.height);
                        if h > 1.0 {
                            heights_rc.borrow_mut().insert(block_id, h);
                        }
                    }));
                }
                TimelineEntry::AgentTurn { turn_idx, turn_id } => {
                    if let (Some(sess), Some(ws_id)) = (pane_sess, pane_ws_id) {
                        let is_latest = turn_idx + 1 == sess.inline_turns.len();
                        let heights_rc = Rc::clone(&ui.measured_agent_heights);
                        let card_el = self.render_inline_agent_turn_card(
                            pane_id,
                            ws_id,
                            turn_idx,
                            is_latest,
                            sess,
                            ui,
                            cx,
                        );
                        list = list.child(BoundsObserverElement::auto_height(card_el, move |b| {
                            let h = f32::from(b.size.height);
                            if h > 1.0 {
                                heights_rc.borrow_mut().insert(turn_id, h);
                            }
                        }));
                    }
                }
            }
        }

        if bottom_spacer_px > 0.0 {
            list = list.child(div().w_full().h(px(bottom_spacer_px)).flex_shrink_0());
        }

        let use_warp_editor = should_use_warp_input(
            ui.view_mode,
            has_running,
            screen.as_deref().is_some_and(|s| s.alt_screen),
            ui.running_fullscreen,
            ui.warp_input.raw_pty_override,
        );

        let pane_info = self.pane_info(pane_id);
        let raw_cwd = pane_info
            .and_then(|p| self.effective_pane_cwd_string(p.workspace_id, Some(pane_id)))
            .or_else(|| pane_info.and_then(|p| p.cwd.clone()));
        let dock_cwd = short_cwd_label(raw_cwd.as_deref());
        let dock_shell = pane_info
            .map(|p| p.shell.name.clone())
            .unwrap_or_else(|| "Shell".to_string());
        let dock_branch = self
            .state
            .workspaces
            .iter()
            .find(|w| pane_info.is_some_and(|p| p.workspace_id == w.id))
            .and_then(|w| w.git.as_ref().map(|g| g.branch.clone()));

        let live_canvas_opt = if let Some(active) = &ui.active_block {
            let live_canvas = if !ui.collapsed.contains(&active.id) {
                Some(live_canvas_builder(live_start_row, Theme::bg_card()))
            } else {
                None
            };
            list = list.child(self.render_running_block_card(
                pane_id,
                active,
                ui,
                now_ms,
                running_body_h_px,
                live_canvas,
                cx,
            ));
            None
        } else if !use_warp_editor {
            Some(live_canvas_builder(live_start_row, Theme::bg_sidebar()))
        } else {
            None
        };

        let continuation_prompt = screen
            .as_deref()
            .and_then(detect_shell_continuation_prompt);
        let bottom_dock_el = if has_running {
            None
        } else if use_warp_editor {
            let warp_dock = render_warp_input_dock(
                pane_id,
                &ui.warp_input,
                WarpInputRenderProps {
                    is_active,
                    cursor_visible: self.cursor_blink.is_visible(),
                    cwd: raw_cwd,
                    git_branch: dock_branch,
                    shell_label: dock_shell,
                    continuation_prompt,
                    font_family: self.resolved_font_family.clone(),
                    font_size,
                    line_height: line_h,
                },
                WarpInputHandlers {
                    on_focus: std::rc::Rc::new(move |this: &mut Self, window, cx| {
                        window.focus(&this.focus_handle);
                        this.ai.unfocus_input();
                        this.search.input_focused = false;
                        if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                            entry.clear_selection();
                            entry.pinned_to_bottom = true;
                        }
                        if !is_active {
                            this.bridge.send(ClientRequest::FocusPane { pane_id });
                        }
                        cx.notify();
                    }),
                    on_mouse_down: std::rc::Rc::new(
                        move |this: &mut Self, x, y, shift, click_count, window, cx| {
                            window.focus(&this.focus_handle);
                            this.ai.unfocus_input();
                            this.search.input_focused = false;
                            if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                entry.clear_selection();
                                entry.pinned_to_bottom = true;
                                entry.warp_input.mouse_down_at(x, y, shift, click_count);
                            }
                            if !is_active {
                                this.bridge.send(ClientRequest::FocusPane { pane_id });
                            }
                            this.reset_cursor_blink();
                            cx.notify();
                        },
                    ),
                    on_mouse_drag: std::rc::Rc::new(move |this: &mut Self, x, y, _, cx| {
                        if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                            entry.warp_input.mouse_drag_to(x, y);
                            cx.notify();
                        }
                    }),
                    on_mouse_up: std::rc::Rc::new(move |this: &mut Self, _, cx| {
                        if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                            entry.warp_input.mouse_up();
                            cx.notify();
                        }
                    }),
                    on_scroll: std::rc::Rc::new(move |this: &mut Self, step, _, cx| {
                        if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                            entry.warp_input.scroll_lines(step);
                            cx.notify();
                        }
                    }),
                    on_submit: std::rc::Rc::new(move |this: &mut Self, _, cx| {
                        this.submit_warp_input_command(pane_id, cx);
                    }),
                    on_accept_completion: std::rc::Rc::new(move |this: &mut Self, idx, _, cx| {
                        if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                            entry.warp_input.accept_completion_at(idx);
                            this.reset_cursor_blink();
                            cx.notify();
                        }
                    }),
                    on_accept_reverse_search: std::rc::Rc::new(
                        move |this: &mut Self, idx, _, cx| {
                            if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                entry.warp_input.accept_reverse_search_at(idx);
                                this.reset_cursor_blink();
                                cx.notify();
                            }
                        },
                    ),
                    on_toggle_raw_pty: std::rc::Rc::new(move |this: &mut Self, _, cx| {
                        if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                            entry.warp_input.raw_pty_override = true;
                            entry.warp_input.set_ime_preedit(None);
                            cx.notify();
                        }
                    }),
                    on_cancel_continuation: std::rc::Rc::new(move |this: &mut Self, window, cx| {
                        window.focus(&this.focus_handle);
                        this.send_terminal_input_bytes(pane_id, vec![0x03]);
                        if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                            entry.warp_input.submit_warning = None;
                            entry.warp_input.in_continuation = false;
                        }
                        this.show_toast("已发送 Ctrl+C 取消多行续行", cx);
                    }),
                    on_cycle_mode: std::rc::Rc::new(move |this: &mut Self, window, cx| {
                        window.focus(&this.focus_handle);
                        if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                            entry.warp_input.mode = entry.warp_input.mode.next();
                            entry.warp_input.nl2cmd_note = None;
                        }
                        cx.notify();
                    }),
                    on_remove_attachment: std::rc::Rc::new(move |this: &mut Self, idx, _, cx| {
                        if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                            entry.warp_input.remove_attachment(idx);
                        }
                        cx.notify();
                    }),
                },
                cx,
            );
            let warp_wrapper = div()
                .w_full()
                .flex_shrink_0()
                .px(px(8.0))
                .pb(px(8.0))
                .pt(px(4.0))
                .child(warp_dock);
            Some(
                WarpInputHostElement::new(
                    warp_wrapper,
                    pane_id,
                    self.resolved_font_family.clone(),
                    font_size,
                    self.config.line_height,
                    is_active,
                    self.focus_handle.clone(),
                    cx.entity(),
                    Rc::clone(&self.pane_viewport_sizes),
                    on_metrics,
                )
                .into_any_element(),
            )
        } else {
            live_canvas_opt.map(|canvas| {
                div()
                    .id(SharedString::from(format!("prompt-dock-{pane_id}")))
                    .w_full()
                    .flex_shrink_0()
                    .px(px(8.0))
                    .pb(px(8.0))
                    .pt(px(4.0))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            window.focus(&this.focus_handle);
                            this.ai.unfocus_input();
                            this.search.input_focused = false;
                            if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                entry.clear_selection();
                                entry.pinned_to_bottom = true;
                            }
                            if !is_active {
                                this.bridge.send(ClientRequest::FocusPane { pane_id });
                            }
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .w_full()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(if is_active {
                                Theme::border_focus()
                            } else {
                                Theme::border_subtle()
                            })
                            .bg(Theme::bg_sidebar())
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .w_full()
                                    .px(px(10.0))
                                    .py(px(3.0))
                                    .border_b_1()
                                    .border_color(Theme::border_subtle())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .text_xs()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.0))
                                            .text_color(Theme::text_muted())
                                            .when_some(dock_cwd, |row, dir| {
                                                row.child(
                                                    div()
                                                        .text_color(Theme::text_secondary())
                                                        .child(format!("📁 {dir}")),
                                                )
                                            })
                                            .when_some(dock_branch, |row, br| {
                                                row.child(
                                                    div()
                                                        .text_color(Theme::accent_blue())
                                                        .child(format!("⎇ {br}")),
                                                )
                                            })
                                            .child(dock_shell),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.0))
                                            .font_family(Theme::UI_FONT_FAMILY)
                                            .text_color(Theme::text_muted())
                                            .child("原生 PTY · Ctrl+↑/↓ 选块")
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "warp-restore-editor-{pane_id}"
                                                    )))
                                                    .cursor_pointer()
                                                    .px(px(6.0))
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(Theme::bg_card())
                                                    .text_color(Theme::accent_blue())
                                                    .hover(|s| s.bg(Theme::bg_card_hover()))
                                                    .child("Warp 编辑器")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            if let Some(entry) =
                                                                this.pane_blocks.get_mut(&pane_id)
                                                            {
                                                                entry.warp_input.raw_pty_override =
                                                                    false;
                                                            }
                                                            this.reset_cursor_blink();
                                                            cx.notify();
                                                        },
                                                    )),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(dock_body_h_px))
                                    .child(canvas),
                            ),
                    )
                    .into_any_element()
            })
        };

        let sticky_el = sticky.map(|target| self.render_sticky_header(pane_id, target, now_ms, cx));

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg_canvas())
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(list)
                    .when_some(sticky_el, |el, header| {
                        el.child(
                            div()
                                .absolute()
                                .top(px(0.0))
                                .left(px(8.0))
                                .right(px(8.0))
                                .shadow_sm()
                                .child(header),
                        )
                    })
                    .when(scrolled_up, |el| {
                        el.child(
                            div()
                                .id(SharedString::from(format!("block-scroll-bottom-{pane_id}")))
                                .absolute()
                                .bottom(px(8.0))
                                .right(px(16.0))
                                .px(px(10.0))
                                .py(px(4.0))
                                .rounded(px(999.0))
                                .cursor_pointer()
                                .bg(Theme::accent_blue())
                                .text_color(Theme::bg_canvas())
                                .font_family(Theme::UI_FONT_FAMILY)
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("↓ 回到底部")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(entry) = this.pane_blocks.get_mut(&pane_id) {
                                        entry.pinned_to_bottom = true;
                                        entry.clear_selection();
                                        entry.scroll_handle.scroll_to_bottom();
                                    }
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .when_some(bottom_dock_el, |el, dock| el.child(dock))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::compute_live_slice;
    use wmux_protocol::model::{
        CellFlags, CursorSnapshot, PaneId, Rgb, TerminalCell, TerminalScreen,
    };

    fn make_cell(ch: char) -> TerminalCell {
        TerminalCell {
            ch,
            fg: Rgb::new(226, 232, 240),
            bg: Rgb::new(15, 18, 25),
            flags: CellFlags::default(),
        }
    }

    fn screen_with_lines(lines: &[&str], cursor_row: u16, active_start_row: Option<u16>) -> TerminalScreen {
        let mut rows_data = Vec::new();
        for text in lines {
            let mut row: Vec<TerminalCell> = text.chars().map(make_cell).collect();
            row.resize(80, make_cell(' '));
            rows_data.push(row);
        }
        TerminalScreen {
            pane_id: PaneId::new(),
            cols: 80,
            rows: rows_data.len() as u16,
            seq: 1,
            display_offset: 0,
            history_size: 0,
            cursor: CursorSnapshot {
                row: cursor_row,
                col: 8,
                visible: true,
            },
            title: String::new(),
            bracketed_paste: false,
            alt_screen: false,
            active_start_row,
            rows_data,
        }
    }

    #[test]
    fn idle_prompt_dock_never_leaks_previous_command_output() {
        let scr_no_anchor = screen_with_lines(
            &[
                "-a----  2026/7/19  15:49  226 skills-lock.json",
                "",
                "PS C:\\Users\\hubudong> D:",
                "PS D:\\> ",
            ],
            3,
            None,
        );
        assert_eq!(
            compute_live_slice(Some(&scr_no_anchor), false),
            (3, 1),
            "without active_start_row, idle prompt dock must only render cursor row, never previous output"
        );

        let scr_with_anchor = screen_with_lines(
            &[
                "output line 1",
                "output line 2",
                "PS D:\\> ",
            ],
            2,
            Some(2),
        );
        assert_eq!(compute_live_slice(Some(&scr_with_anchor), false), (2, 1));
    }
}
