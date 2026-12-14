//! Pure block virtualization, height estimation, live PTY slice cropping, and sticky-header resolution.

use crate::ui::ai_panel::{AgentDisplayItem, InlineTurnAnchor, WorkspaceAgentSession};
use crate::ui::block_state::{
    MAX_EXPANDED_RENDER_LINES, MAX_FILTERED_RENDER_LINES, PaneBlockUiState, TimelineEntry,
};
use crate::ui::block_view::{
    AUTO_COLLAPSE_HEAD_LINES, AUTO_COLLAPSE_TAIL_LINES, CARD_CHROME_EXTRA_PX,
    CARD_HEADER_HEIGHT_PX,
};
use crate::ui::theme::Theme;
use gpui::Hsla;
use std::ops::Range;
use wmux_protocol::model::{BlockId, BlockState, CommandBlock, TerminalCell, TerminalScreen};

pub(super) fn block_accent_color(state: BlockState) -> Hsla {
    match state {
        BlockState::Running => Theme::status_running(),
        BlockState::Completed { exit_code: Some(0) } => Theme::status_completed(),
        BlockState::Completed { exit_code: Some(_) } => Theme::status_error(),
        BlockState::Completed { exit_code: None } => Theme::text_muted(),
        BlockState::Cancelled => Theme::status_waiting(),
    }
}

pub(super) fn block_status_badge(state: BlockState) -> (String, Hsla) {
    match state {
        BlockState::Running => ("● 运行中".to_string(), Theme::status_running()),
        BlockState::Completed { exit_code: Some(0) } => ("✓ 0".to_string(), Theme::status_completed()),
        BlockState::Completed { exit_code: Some(c) } => (format!("✗ {c}"), Theme::status_error()),
        BlockState::Completed { exit_code: None } => ("• 完成".to_string(), Theme::text_muted()),
        BlockState::Cancelled => ("⊘ 已中断".to_string(), Theme::status_waiting()),
    }
}

fn row_plain_trimmed(row: &[TerminalCell]) -> String {
    let mut s = String::new();
    for cell in row {
        if !cell.flags.wide_spacer && cell.ch != '\0' {
            s.push(cell.ch);
        }
    }
    s.trim().to_string()
}

fn is_multiline_prompt_cursor_line(trimmed: &str) -> bool {
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    if matches!(
        first,
        '❯' | '➜' | 'λ' | '»' | '›' | '╰' | '└' | '├' | '│' | '┗' | '┣' | '┃' | '⚡' | '▶'
    ) {
        return true;
    }
    matches!(trimmed, "$" | "%" | "#" | ">" | ">>")
        || trimmed.starts_with("$ ")
        || trimmed.starts_with("% ")
        || trimmed.starts_with("# ")
        || trimmed.starts_with("> ")
        || trimmed.starts_with(">> ")
}

fn is_prompt_box_top(trimmed: &str) -> bool {
    trimmed
        .chars()
        .next()
        .is_some_and(|c| matches!(c, '╭' | '┌' | '┏' | '╔'))
}

fn looks_like_prompt_header_line(trimmed: &str, cursor_is_ps_continuation: bool) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    if is_prompt_box_top(trimmed)
        || trimmed.chars().next().is_some_and(|c| {
            matches!(
                c,
                '│' | '├' | '┃' | '┣' | '║' | '╟' | '╞' | '░' | '▒' | '▓' | '' | ''
            )
        })
    {
        return true;
    }
    // Powerline / Nerd Font / Starship / Oh-My-Posh glyphs and box connectors.
    if trimmed.chars().any(|c| {
        matches!(c, '\u{E0A0}'..='\u{E0D4}' | '╭' | '─' | '━')
    }) {
        return true;
    }
    // Git Bash / MSYS2 two-line prompt header: `user@HOST MINGW64 /path (branch)`
    if trimmed.contains("MINGW64")
        || trimmed.contains("MINGW32")
        || trimmed.contains("UCRT64")
        || trimmed.contains("CLANG64")
        || trimmed.contains("MSYS ")
    {
        return true;
    }
    // Starship / zsh / fish path + git/runtime header (e.g. `~/proj on main via v1.82`).
    if trimmed.contains(" via ") || trimmed.contains(" on ") {
        return true;
    }
    // Plain ASCII two-line prompt headers like `[user@host ~/repo]` or `user@host:~/repo` or `~/repo (main)`.
    if (trimmed.starts_with("~/") || trimmed.starts_with("~\\"))
        || (trimmed.starts_with('[')
            && trimmed.ends_with(']')
            && (trimmed.contains('@') || trimmed.contains('/') || trimmed.contains('~')))
        || trimmed
            .split_whitespace()
            .next()
            .is_some_and(|tok| tok.contains('@') && (tok.contains(':') || tok.contains('/')))
    {
        return true;
    }
    // PowerShell multi-line command continuation (`PS D:\> ...` followed by `>> ...`).
    if cursor_is_ps_continuation && trimmed.starts_with("PS ") && trimmed.contains('>') {
        return true;
    }
    false
}

/// Fallback prompt-start detection when `OSC 133;A` (`active_start_row`) has not arrived yet:
/// preserves multi-line prompts (oh-my-posh, starship, Git Bash, PowerShell `>>`) directly
/// above `cursor_row` without pulling unrelated previous command output into the prompt dock.
fn infer_idle_prompt_start_row(rows_data: &[Vec<TerminalCell>], cursor_row: usize) -> usize {
    const MAX_PROMPT_HEADER_LOOKBACK: usize = 3;
    let Some(cursor_cells) = rows_data.get(cursor_row) else {
        return cursor_row;
    };
    let cursor_text = row_plain_trimmed(cursor_cells);
    if !is_multiline_prompt_cursor_line(&cursor_text) {
        return cursor_row;
    }
    let cursor_is_ps_continuation = cursor_text == ">>" || cursor_text.starts_with(">> ");
    let mut start = cursor_row;
    let earliest = cursor_row.saturating_sub(MAX_PROMPT_HEADER_LOOKBACK);
    let mut r = cursor_row;
    while r > earliest {
        r -= 1;
        let text = row_plain_trimmed(&rows_data[r]);
        if text.is_empty() {
            break;
        }
        if !looks_like_prompt_header_line(&text, cursor_is_ps_continuation) {
            break;
        }
        start = r;
        if is_prompt_box_top(&text)
            || (cursor_is_ps_continuation && text.starts_with("PS ") && text.contains('>'))
        {
            break;
        }
    }
    start
}

/// Computes the slice `(start_row, visible_row_count)` of the live `TerminalScreen`
/// to show in the Running Block or Bottom Prompt Dock.
/// Always tail-follows `end_row` (including the cursor and interactive prompts) so rows
/// past `max_rows` are never clipped.
pub fn compute_live_slice(
    screen: Option<&TerminalScreen>,
    is_running: bool,
) -> (usize, usize) {
    let Some(scr) = screen else {
        return (0, if is_running { 4 } else { 1 });
    };
    let total_rows = scr.rows_data.len();
    if total_rows == 0 {
        return (0, if is_running { 4 } else { 1 });
    }
    let last_non_empty = scr
        .rows_data
        .iter()
        .rposition(|row| row.iter().any(|c| !c.flags.wide_spacer && c.ch != ' ' && c.ch != '\0'))
        .unwrap_or(0);
    let cursor_row = (scr.cursor.row as usize).min(total_rows.saturating_sub(1));
    let end_row = last_non_empty.max(cursor_row);

    let raw_start = if let Some(anchor) = scr.active_start_row {
        if is_running {
            (anchor as usize).min(end_row)
        } else {
            // In idle Prompt Dock mode, keep strictly anchored to the active prompt line
            // (never pulling lines above the prompt into the command input box).
            (anchor as usize).min(cursor_row)
        }
    } else if is_running {
        0
    } else {
        // Fallback before first OSC 133;A arrives (or shells without OSC 133;A):
        // preserve multi-line prompts (oh-my-posh / starship / Git Bash) without leaking old output.
        infer_idle_prompt_start_row(&scr.rows_data, cursor_row)
    };

    let min_rows = if is_running { 4 } else { 1 };
    let max_rows = if is_running { 24 } else { 8 };
    // Tail-follow: when output exceeds `max_rows`, shift the window forward so `end_row`
    // (and the active cursor / `y/N` / password prompt) always stay inside the visible slice.
    let tail_start = end_row.saturating_add(1).saturating_sub(max_rows);
    let start_row = raw_start.max(tail_start);
    let span = end_row.saturating_sub(start_row) + 1;
    (start_row, span.clamp(min_rows, max_rows))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlockSlot {
    pub index: usize,
    pub block_id: BlockId,
    pub top: f32,
    pub height: f32,
}

pub fn estimate_completed_block_height(
    block: &CommandBlock,
    ui: &PaneBlockUiState,
    auto_collapse_lines: usize,
    line_h_px: f32,
) -> f32 {
    let id = block.summary.id;
    if ui.collapsed.contains(&id) {
        return CARD_HEADER_HEIGHT_PX + 6.0;
    }
    if block.summary.alt_screen_used {
        return CARD_HEADER_HEIGHT_PX + 32.0;
    }
    let has_filter_query = ui
        .filter_queries
        .get(&id)
        .is_some_and(|s| !s.is_empty());
    let filter_bar = if ui.filter_open == Some(id) || ui.errors_only.contains(&id) || has_filter_query {
        32.0
    } else {
        0.0
    };
    let visible_lines = count_rendered_lines(block, ui, auto_collapse_lines);
    CARD_HEADER_HEIGHT_PX + filter_bar + CARD_CHROME_EXTRA_PX + visible_lines as f32 * line_h_px
}

pub fn count_rendered_lines(
    block: &CommandBlock,
    ui: &PaneBlockUiState,
    auto_collapse_lines: usize,
) -> usize {
    let id = block.summary.id;
    let head_banner = usize::from(block.summary.truncated_head_lines > 0);
    if block.lines.is_empty() {
        return 1 + head_banner;
    }
    if let Some(matched_count) = ui.filtered_match_count(block) {
        let shown = matched_count.clamp(1, MAX_FILTERED_RENDER_LINES);
        let cap_banner = usize::from(matched_count > MAX_FILTERED_RENDER_LINES);
        shown + head_banner + cap_banner
    } else if !ui.expanded_long.contains(&id) && block.lines.len() > auto_collapse_lines {
        AUTO_COLLAPSE_HEAD_LINES + AUTO_COLLAPSE_TAIL_LINES + 2 + head_banner
    } else {
        let shown = block.lines.len().clamp(1, MAX_EXPANDED_RENDER_LINES);
        let cap_banner = usize::from(block.lines.len() > MAX_EXPANDED_RENDER_LINES);
        let recollapse_btn =
            usize::from(ui.expanded_long.contains(&id) && block.lines.len() > auto_collapse_lines);
        shown + head_banner + cap_banner + recollapse_btn
    }
}

/// Computes the visible completed-block index range `[start..end)` intersecting
/// `[scroll_y - overscan_px, scroll_y + viewport_h + overscan_px]` along with the exact
/// `(top_spacer_px, bottom_spacer_px)` needed inside a `flex_col().gap(gap_px)` container.
pub fn compute_virtualized_range(
    slots: &[BlockSlot],
    scroll_y: f32,
    viewport_h: f32,
    overscan_px: f32,
    gap_px: f32,
) -> (Range<usize>, f32, f32) {
    if slots.is_empty() {
        return (0..0, 0.0, 0.0);
    }
    let min_y = (scroll_y - overscan_px).max(0.0);
    let max_y = scroll_y + viewport_h.max(1.0) + overscan_px;

    // First slot whose bottom >= min_y.
    let vis_start = slots.partition_point(|s| s.top + s.height < min_y);
    // First slot whose top > max_y.
    let vis_end = slots.partition_point(|s| s.top <= max_y).max(vis_start);

    let first_top = slots[0].top;
    let last_bottom = slots[slots.len() - 1].top + slots[slots.len() - 1].height;

    if vis_start >= vis_end {
        // All completed slots lie outside the viewport (e.g. scrolled deep into a tall Running Block).
        // Emit a single spacer matching the full completed-block span so subsequent items stay aligned.
        let full_span = (last_bottom - first_top).max(0.0);
        return (slots.len()..slots.len(), full_span, 0.0);
    }

    // Account for the single flex gap that `flex_col().gap(gap_px)` inserts between a spacer and its neighbor.
    let top_spacer = if vis_start > 0 {
        (slots[vis_start].top - first_top - gap_px).max(0.0)
    } else {
        0.0
    };
    let bottom_spacer = if vis_end < slots.len() {
        (last_bottom - slots[vis_end].top).max(0.0)
    } else {
        0.0
    };

    (vis_start..vis_end, top_spacer, bottom_spacer)
}

/// Computes the target vertical scroll offset (positive px from top) that brings
/// `[item_top, item_top + item_height]` cleanly into the viewport `[scroll_y, scroll_y + viewport_h]`.
pub fn compute_scroll_into_view_y(
    current_scroll_y: f32,
    viewport_h: f32,
    item_top: f32,
    item_height: f32,
    total_content_h: f32,
) -> f32 {
    let margin = 12.0f32;
    let max_scroll = (total_content_h - viewport_h).max(0.0);
    if viewport_h <= 1.0 {
        return (item_top - margin).clamp(0.0, max_scroll);
    }
    let item_bottom = item_top + item_height;
    let desired = if item_top < current_scroll_y + margin {
        item_top - margin
    } else if item_bottom > current_scroll_y + viewport_h - margin {
        if item_height + margin * 2.0 > viewport_h {
            // Block is taller than the viewport: align its header near the top.
            item_top - margin
        } else {
            item_bottom - viewport_h + margin
        }
    } else {
        current_scroll_y
    };
    desired.clamp(0.0, max_scroll)
}

#[derive(Clone)]
pub(super) enum StickyTarget {
    Completed {
        block_id: BlockId,
        state: BlockState,
        command: String,
    },
    Running {
        block_id: BlockId,
        started_at_ms: u64,
        command: String,
    },
    AgentTurn {
        turn_id: u64,
        title: String,
        is_running: bool,
    },
}

pub(super) fn estimate_inline_agent_turn_height(
    turn: &InlineTurnAnchor,
    sess: &WorkspaceAgentSession,
    ui: &PaneBlockUiState,
    is_latest: bool,
) -> f32 {
    if ui.collapsed_agent_turns.contains(&turn.turn_id) {
        return CARD_HEADER_HEIGHT_PX + 8.0;
    }
    let slice = sess.turn_display_slice(turn);
    let mut h = CARD_HEADER_HEIGHT_PX + 24.0;
    for item in slice {
        h += match item {
            AgentDisplayItem::UserBubble { prompt, .. } => {
                (prompt.lines().count().clamp(1, 6) as f32) * 18.0 + 36.0
            }
            AgentDisplayItem::AssistantBubble { content, .. } => {
                (content.lines().count().clamp(1, 20) as f32) * 18.0 + 48.0
            }
            AgentDisplayItem::ToolStep { expanded, .. } => {
                if *expanded { 140.0 } else { 36.0 }
            }
            AgentDisplayItem::SystemNotice { .. } => 38.0,
        };
    }
    if is_latest && sess.pending_action.is_some() {
        h += 180.0;
    }
    if is_latest && sess.active_run.is_some() {
        h += 44.0;
    }
    h
}

pub(super) fn resolve_sticky_target(
    slots: &[BlockSlot],
    timeline: &[TimelineEntry],
    ui: &PaneBlockUiState,
    pane_sess: Option<&WorkspaceAgentSession>,
    running_slot: Option<(f32, f32)>,
    scroll_y: f32,
) -> Option<StickyTarget> {
    if scroll_y < 18.0 {
        return None;
    }
    for slot in slots {
        let bottom = slot.top + slot.height;
        if scroll_y > slot.top + 10.0 && scroll_y < bottom - CARD_HEADER_HEIGHT_PX {
            match timeline.get(slot.index)? {
                TimelineEntry::Terminal { block_idx, .. } => {
                    let block = ui.blocks.get(*block_idx)?;
                    return Some(StickyTarget::Completed {
                        block_id: block.summary.id,
                        state: block.summary.state,
                        command: block.summary.command.clone(),
                    });
                }
                TimelineEntry::AgentTurn { turn_idx, turn_id } => {
                    let sess = pane_sess?;
                    let turn = sess.inline_turns.get(*turn_idx)?;
                    let title = sess
                        .turn_display_slice(turn)
                        .iter()
                        .find_map(|it| match it {
                            AgentDisplayItem::UserBubble { prompt, .. } => {
                                let line = prompt.lines().next().unwrap_or("").trim();
                                let clipped: String = line.chars().take(60).collect();
                                Some(clipped)
                            }
                            _ => None,
                        })
                        .unwrap_or_else(|| {
                            if turn.is_continuation {
                                "AI 续答".to_string()
                            } else {
                                "AI 智能体回合".to_string()
                            }
                        });
                    let is_latest = *turn_idx + 1 == sess.inline_turns.len();
                    return Some(StickyTarget::AgentTurn {
                        turn_id: *turn_id,
                        title,
                        is_running: is_latest && sess.is_running(),
                    });
                }
            }
        }
        if slot.top > scroll_y {
            break;
        }
    }
    if let (Some(active), Some((run_top, run_h))) = (&ui.active_block, running_slot) {
        let bottom = run_top + run_h;
        if scroll_y > run_top + 10.0 && scroll_y < bottom - CARD_HEADER_HEIGHT_PX {
            return Some(StickyTarget::Running {
                block_id: active.id,
                started_at_ms: active.started_at_ms,
                command: active.command.clone(),
            });
        }
    }
    None
}
