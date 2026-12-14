use crate::terminal::{DEFAULT_BG, TerminalEngine, TerminalSignal};
use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};
use wmux_protocol::model::{
    BlockId, BlockLine, BlockState, CommandBlock, CommandBlockSummary, PaneId, ProcessTelemetry,
    TerminalCell,
};

pub const DEFAULT_MAX_BLOCKS_PER_PANE: usize = 200;
pub const DEFAULT_MAX_TOTAL_LINES_PER_PANE: usize = 10_000;
pub const DEFAULT_MAX_LINES_PER_BLOCK: usize = 5_000;
const HEAD_LINES_ON_TRUNCATE: usize = 500;
const MAX_COMMAND_CHARS: usize = 2048;

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn truncate_command(raw: &str) -> String {
    raw.trim().chars().take(MAX_COMMAND_CHARS).collect()
}

fn cells_to_plain_text(cells: &[TerminalCell], start_col: usize) -> String {
    let mut out = String::with_capacity(cells.len().saturating_sub(start_col));
    for cell in cells.iter().skip(start_col) {
        if !cell.flags.wide_spacer {
            out.push(cell.ch);
        }
    }
    out
}

/// Snapshot of a signed `alacritty_terminal` grid line paired with the scrollback history size
/// at the moment it was captured, allowing O(1) drift-free adjustment as new lines scroll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GridAnchor {
    grid_line: i32,
    history_size: usize,
}

impl GridAnchor {
    fn capture(term: &TerminalEngine) -> Self {
        Self {
            grid_line: term.grid_cursor_line(),
            history_size: term.grid_history_size(),
        }
    }

    fn at(grid_line: i32, history_size: usize) -> Self {
        Self {
            grid_line,
            history_size,
        }
    }

    /// Adjusts this anchor for scrollback growth since capture, clamped to the oldest retained
    /// scrollback line (`-current_history_size`).
    fn resolve_grid_line(self, term: &TerminalEngine) -> i32 {
        let current_hist = term.grid_history_size();
        let hist_delta = current_hist.saturating_sub(self.history_size) as i32;
        let min_grid_line = -(current_hist as i32);
        (self.grid_line - hist_delta).max(min_grid_line)
    }

    /// Resolves this anchor into a visible viewport row `0..term.rows()`.
    fn resolve_visible_row(self, term: &TerminalEngine) -> u16 {
        let grid_line = self.resolve_grid_line(term);
        let vis_row = grid_line + term.display_offset() as i32;
        let max_row = term.rows().saturating_sub(1) as i32;
        vis_row.clamp(0, max_row) as u16
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InputAnchor {
    anchor: GridAnchor,
    col: u16,
}

struct ActiveBlockTracker {
    summary: CommandBlockSummary,
    output_start: GridAnchor,
    input_start: Option<GridAnchor>,
    started_by_heuristic: bool,
    alt_screen_seen: bool,
}

pub struct BlockStore {
    pane_id: PaneId,
    is_cmd_shell: bool,
    next_block_id: u64,
    max_blocks: usize,
    max_total_lines: usize,
    max_lines_per_block: usize,
    completed: VecDeque<CommandBlock>,
    total_completed_lines: usize,
    prompt_start: Option<GridAnchor>,
    input_start: Option<InputAnchor>,
    active: Option<ActiveBlockTracker>,
}

impl BlockStore {
    pub fn new(pane_id: PaneId, shell_id: &str) -> Self {
        Self::with_limits(
            pane_id,
            shell_id,
            DEFAULT_MAX_BLOCKS_PER_PANE,
            DEFAULT_MAX_TOTAL_LINES_PER_PANE,
            DEFAULT_MAX_LINES_PER_BLOCK,
        )
    }

    pub fn with_limits(
        pane_id: PaneId,
        shell_id: &str,
        max_blocks: usize,
        max_total_lines: usize,
        max_lines_per_block: usize,
    ) -> Self {
        Self {
            pane_id,
            is_cmd_shell: shell_id.eq_ignore_ascii_case("cmd"),
            next_block_id: 1,
            max_blocks: max_blocks.max(1),
            max_total_lines: max_total_lines.max(100),
            max_lines_per_block: max_lines_per_block.max(50),
            completed: VecDeque::new(),
            total_completed_lines: 0,
            prompt_start: None,
            input_start: None,
            active: None,
        }
    }

    pub fn on_signal(
        &mut self,
        term: &TerminalEngine,
        signal: &TerminalSignal,
        git_branch: Option<&str>,
    ) -> Vec<CommandBlock> {
        let mut upserts = Vec::new();
        self.observe_alt_screen(term);

        match signal {
            TerminalSignal::PromptStarted => {
                if self
                    .active
                    .as_ref()
                    .is_some_and(|a| a.started_by_heuristic)
                    && let Some(finished) = self.finalize_active(term, None, false)
                {
                    upserts.push(finished);
                }
                self.prompt_start = Some(GridAnchor::capture(term));
            }
            TerminalSignal::CommandInputStarted => {
                self.input_start = Some(InputAnchor {
                    anchor: GridAnchor::capture(term),
                    col: term.grid_cursor_col(),
                });
            }
            TerminalSignal::CommandStarted { command } => {
                if let Some(prev) = self.finalize_active(term, None, false) {
                    upserts.push(prev);
                }
                let resolved_cmd = command
                    .as_deref()
                    .map(truncate_command)
                    .filter(|s| !s.is_empty())
                    .or_else(|| self.extract_command_from_input_region(term))
                    .unwrap_or_else(|| "(command)".to_string());
                let started = self.start_active(term, resolved_cmd, git_branch, false);
                upserts.push(started);
            }
            TerminalSignal::CommandFinished { exit_code } => {
                if let Some(finished) = self.finalize_active(term, *exit_code, false) {
                    upserts.push(finished);
                } else {
                    if let Some(fallback) =
                        self.try_finalize_without_preexec(term, *exit_code, git_branch)
                    {
                        upserts.push(fallback);
                    } else {
                        // Always advance prompt anchor past the completed command so the bottom
                        // prompt dock never leaks pre-command output while awaiting `133;A`.
                        self.advance_prompt_anchor(term);
                    }
                }
            }
            _ => {}
        }

        upserts
    }

    pub fn observe_alt_screen(&mut self, term: &TerminalEngine) {
        if term.alt_screen_seen_in_command()
            && let Some(active) = self.active.as_mut()
        {
            active.alt_screen_seen = true;
            active.summary.alt_screen_used = true;
        }
    }

    /// Best-effort block start heuristic for CMD (`cmd.exe`), which has no native pre-exec hook.
    pub fn on_user_input(
        &mut self,
        term: &TerminalEngine,
        data: &[u8],
        git_branch: Option<&str>,
    ) -> Vec<CommandBlock> {
        let mut upserts = Vec::new();
        if !self.is_cmd_shell || self.active.is_some() || term.is_alt_screen() {
            return upserts;
        }
        let has_enter = data.contains(&b'\r') || data.contains(&b'\n');
        let is_ctrl_c = data.contains(&0x03);
        if !has_enter || is_ctrl_c {
            return upserts;
        }
        let Some(cmd) = self.extract_command_from_input_region(term) else {
            return upserts;
        };
        let started = self.start_active(term, cmd, git_branch, true);
        upserts.push(started);
        upserts
    }

    pub fn mark_active_cancelled(&mut self, term: &TerminalEngine) -> Option<CommandBlock> {
        self.finalize_active(term, None, true)
    }

    pub fn compute_active_start_row(&self, term: &TerminalEngine) -> Option<u16> {
        if term.is_alt_screen() {
            return None;
        }
        let anchor = if let Some(active) = &self.active {
            active.output_start
        } else {
            self.prompt_start?
        };
        Some(anchor.resolve_visible_row(term))
    }

    pub fn active_summary(&self) -> Option<CommandBlockSummary> {
        self.active.as_ref().map(|a| a.summary.clone())
    }

    pub fn active_block_id(&self) -> Option<BlockId> {
        self.active.as_ref().map(|a| a.summary.id)
    }

    pub fn active_started_at_ms(&self) -> Option<u64> {
        self.active.as_ref().map(|a| a.summary.started_at_ms)
    }

    pub fn update_active_telemetry(
        &mut self,
        telemetry: Option<ProcessTelemetry>,
    ) -> Option<(BlockId, Option<ProcessTelemetry>)> {
        let active = self.active.as_mut()?;
        if !telemetry_meaningfully_changed(&active.summary.process, &telemetry) {
            return None;
        }
        active.summary.process = telemetry.clone();
        Some((active.summary.id, telemetry))
    }

    pub fn all_blocks(&self) -> Vec<CommandBlock> {
        self.completed.iter().cloned().collect()
    }

    pub fn delete_block(&mut self, block_id: BlockId) -> bool {
        if let Some(pos) = self
            .completed
            .iter()
            .position(|b| b.summary.id == block_id)
            && let Some(removed) = self.completed.remove(pos)
        {
            self.total_completed_lines = self
                .total_completed_lines
                .saturating_sub(removed.lines.len());
            return true;
        }
        false
    }

    pub fn command_for_restart(&self, block_id: Option<BlockId>) -> Option<String> {
        if let Some(target_id) = block_id {
            if let Some(active) = &self.active
                && active.summary.id == target_id
            {
                return Some(active.summary.command.clone());
            }
            return self
                .completed
                .iter()
                .find(|b| b.summary.id == target_id)
                .map(|b| b.summary.command.clone());
        }
        if let Some(active) = &self.active {
            return Some(active.summary.command.clone());
        }
        self.completed.back().map(|b| b.summary.command.clone())
    }

    fn alloc_summary(
        &mut self,
        term: &TerminalEngine,
        command: String,
        git_branch: Option<&str>,
        started_at_ms: u64,
        alt_screen_used: bool,
    ) -> CommandBlockSummary {
        let id = BlockId(self.next_block_id);
        self.next_block_id += 1;
        CommandBlockSummary {
            id,
            pane_id: self.pane_id,
            command,
            cwd: term.cwd().map(str::to_string),
            git_branch: git_branch.map(str::to_string),
            state: BlockState::Running,
            started_at_ms,
            finished_at_ms: None,
            total_lines: 0,
            truncated_head_lines: 0,
            alt_screen_used,
            process: None,
        }
    }

    fn start_active(
        &mut self,
        term: &TerminalEngine,
        command: String,
        git_branch: Option<&str>,
        started_by_heuristic: bool,
    ) -> CommandBlock {
        let alt_screen_seen = term.is_alt_screen();
        let summary = self.alloc_summary(term, command, git_branch, now_epoch_ms(), alt_screen_seen);
        let output_start = GridAnchor::capture(term);
        let input_start = self.input_start.map(|i| i.anchor);

        self.active = Some(ActiveBlockTracker {
            summary: summary.clone(),
            output_start,
            input_start,
            started_by_heuristic,
            alt_screen_seen,
        });

        CommandBlock {
            summary,
            lines: Vec::new(),
        }
    }

    fn finalize_active(
        &mut self,
        term: &TerminalEngine,
        exit_code: Option<i32>,
        cancelled: bool,
    ) -> Option<CommandBlock> {
        let tracker = self.active.take()?;
        Some(self.archive_tracker(term, tracker, exit_code, cancelled))
    }

    fn archive_tracker(
        &mut self,
        term: &TerminalEngine,
        mut tracker: ActiveBlockTracker,
        exit_code: Option<i32>,
        cancelled: bool,
    ) -> CommandBlock {
        if term.alt_screen_seen_in_command() {
            tracker.alt_screen_seen = true;
            tracker.summary.alt_screen_used = true;
        }

        let (lines, total_lines, truncated_head_lines) = if tracker.alt_screen_seen {
            (Vec::new(), 0, 0)
        } else {
            self.capture_block_lines(term, &tracker)
        };

        tracker.summary.state = if cancelled {
            BlockState::Cancelled
        } else {
            BlockState::Completed { exit_code }
        };
        let finished_at = now_epoch_ms().max(tracker.summary.started_at_ms);
        tracker.summary.finished_at_ms = Some(finished_at);
        tracker.summary.total_lines = total_lines;
        tracker.summary.truncated_head_lines = truncated_head_lines;
        tracker.summary.process = None;

        let block = CommandBlock {
            summary: tracker.summary,
            lines,
        };

        self.total_completed_lines += block.lines.len();
        self.completed.push_back(block.clone());
        self.enforce_retention_limits();
        self.advance_prompt_anchor(term);
        block
    }

    /// Immediately advances the prompt anchor to the current cursor line so the bottom prompt
    /// dock never flashes stale pre-command output before the next `OSC 133;A`.
    fn advance_prompt_anchor(&mut self, term: &TerminalEngine) {
        self.prompt_start = Some(GridAnchor::capture(term));
        self.input_start = None;
    }

    /// Best-effort fallback when a shell emits `OSC 133;A/B` and `OSC 133;D` without `OSC 133;C`
    /// (for example when a user's `$PROFILE` overrides `PSConsoleHostReadLine`).
    fn try_finalize_without_preexec(
        &mut self,
        term: &TerminalEngine,
        exit_code: Option<i32>,
        git_branch: Option<&str>,
    ) -> Option<CommandBlock> {
        let input = self.input_start?;
        let adjusted_start = input.anchor.resolve_grid_line(term);
        let cursor_line = term.grid_cursor_line();
        if cursor_line <= adjusted_start {
            return None;
        }
        let cells = term.extract_grid_line_cells(adjusted_start)?;
        let cmd = truncate_command(&cells_to_plain_text(&cells, input.col as usize));
        if cmd.is_empty() {
            return None;
        }

        let alt_screen_seen = term.alt_screen_seen_in_command();
        let summary = self.alloc_summary(term, cmd, git_branch, now_epoch_ms(), alt_screen_seen);
        let tracker = ActiveBlockTracker {
            summary,
            output_start: GridAnchor::at(adjusted_start + 1, term.grid_history_size()),
            input_start: Some(input.anchor),
            started_by_heuristic: true,
            alt_screen_seen,
        };
        Some(self.archive_tracker(term, tracker, exit_code, false))
    }

    /// Captures styled output lines for a finalized block.
    ///
    /// Returns `(kept_lines, total_lines, omitted_middle_lines)`.
    /// When `total_lines > max_lines_per_block`, the store keeps a head context window
    /// (`HEAD_LINES_ON_TRUNCATE`, capped at half of `max_lines_per_block`) plus the most recent
    /// tail lines so both initial context and trailing errors/summaries survive. The count of
    /// omitted middle lines is stored in the protocol-compatible
    /// `CommandBlockSummary::truncated_head_lines` field.
    fn capture_block_lines(
        &self,
        term: &TerminalEngine,
        tracker: &ActiveBlockTracker,
    ) -> (Vec<BlockLine>, usize, usize) {
        let raw_start = tracker.output_start.resolve_grid_line(term);
        let cursor_line = term.grid_cursor_line();

        // Output ends on the line right before the next prompt (`cursor_line`), or includes
        // `cursor_line` if the command left text on the current line without a trailing newline.
        let cursor_has_text = term
            .extract_grid_line_text(cursor_line)
            .is_some_and(|t| !t.trim().is_empty());
        let raw_end = if cursor_has_text && !tracker.started_by_heuristic {
            cursor_line
        } else {
            (cursor_line - 1).max(raw_start.saturating_sub(1))
        };

        if raw_end < raw_start {
            return (Vec::new(), 0, 0);
        }

        let capacity = (raw_end - raw_start + 1).max(0) as usize;
        let mut extracted: Vec<BlockLine> = Vec::with_capacity(capacity);
        for gl in raw_start..=raw_end {
            if let Some(cells) = term.extract_grid_line_cells(gl) {
                extracted.push(BlockLine::from_cells(&cells, DEFAULT_BG));
            }
        }

        let mut start_idx = 0usize;
        let mut end_idx = extracted.len();

        // If `133;C` (or CMD Enter heuristic) captured the start anchor while the cursor was still
        // on the prompt+input line before the shell emitted `\r\n`, strip that leading echoed line
        // so the block body contains only command output—without falsely stripping genuine output
        // that happens to resemble the command when output started on a later line.
        let on_input_line = tracker
            .input_start
            .map(|ia| raw_start <= ia.resolve_grid_line(term));
        if start_idx < end_idx
            && is_echoed_input_line(
                &extracted[start_idx].plain_text(),
                &tracker.summary.command,
                on_input_line,
            )
        {
            start_idx += 1;
        }

        while start_idx < end_idx && extracted[start_idx].plain_text().trim().is_empty() {
            start_idx += 1;
        }
        while end_idx > start_idx && extracted[end_idx - 1].plain_text().trim().is_empty() {
            end_idx -= 1;
        }

        let total_lines = end_idx.saturating_sub(start_idx);
        if total_lines == 0 {
            return (Vec::new(), 0, 0);
        }
        if total_lines <= self.max_lines_per_block {
            extracted.truncate(end_idx);
            if start_idx > 0 {
                extracted.drain(..start_idx);
            }
            return (extracted, total_lines, 0);
        }

        let head_keep = HEAD_LINES_ON_TRUNCATE.min(self.max_lines_per_block / 2);
        let tail_keep = self.max_lines_per_block.saturating_sub(head_keep);
        let omitted = total_lines.saturating_sub(head_keep + tail_keep);
        let mut kept = Vec::with_capacity(head_keep + tail_keep);
        kept.extend_from_slice(&extracted[start_idx..start_idx + head_keep]);
        kept.extend_from_slice(&extracted[end_idx - tail_keep..end_idx]);
        (kept, total_lines, omitted)
    }

    fn extract_command_from_input_region(&self, term: &TerminalEngine) -> Option<String> {
        let input = self.input_start?;
        let adjusted_start = input.anchor.resolve_grid_line(term);
        let end_line = term.grid_cursor_line().max(adjusted_start);

        let mut parts = Vec::new();
        for gl in adjusted_start..=end_line {
            let Some(cells) = term.extract_grid_line_cells(gl) else {
                continue;
            };
            let start_col = if gl == adjusted_start {
                input.col as usize
            } else {
                0
            };
            let line = cells_to_plain_text(&cells, start_col);
            let trimmed = line.trim_end();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
        }
        let joined = parts.join("\n");
        let cmd = truncate_command(&joined);
        if cmd.is_empty() { None } else { Some(cmd) }
    }

    fn enforce_retention_limits(&mut self) {
        while self.completed.len() > self.max_blocks {
            if let Some(evicted) = self.completed.pop_front() {
                self.total_completed_lines = self
                    .total_completed_lines
                    .saturating_sub(evicted.lines.len());
            }
        }
        while self.total_completed_lines > self.max_total_lines && self.completed.len() > 1 {
            if let Some(evicted) = self.completed.pop_front() {
                self.total_completed_lines = self
                    .total_completed_lines
                    .saturating_sub(evicted.lines.len());
            }
        }
    }
}

/// Returns whether the first captured line is the echoed prompt+command line rather than output.
///
/// - When `on_input_line == Some(true)`, the output anchor is still on the `133;B` input line
///   (e.g. CMD Enter heuristic or ConPTY repaint before `\r\n`), so any line matching or ending
///   with the command (or its first line for multi-line commands) is treated as the echoed input.
/// - When `on_input_line == Some(false)`, output began strictly below the `133;B` input line, so
///   the line is real output and must not be stripped even if it happens to echo the command text.
/// - When `on_input_line == None` (shell emitted `133;C` without `133;B`), only strip if the line
///   has an explicit prompt terminator right before the command.
fn is_echoed_input_line(line: &str, command: &str, on_input_line: Option<bool>) -> bool {
    let trimmed = line.trim();
    let cmd_first_line = command.lines().next().unwrap_or(command).trim();
    if trimmed.is_empty() || cmd_first_line.is_empty() {
        return false;
    }
    match on_input_line {
        Some(true) => trimmed == command || trimmed == cmd_first_line || trimmed.ends_with(cmd_first_line),
        Some(false) => false,
        None => {
            if let Some(prefix) = trimmed.strip_suffix(cmd_first_line) {
                let prefix = prefix.trim_end();
                prefix
                    .chars()
                    .last()
                    .is_some_and(|ch| matches!(ch, '>' | '$' | '#' | '%' | '❯' | '➜' | '»' | 'λ'))
            } else {
                false
            }
        }
    }
}

fn telemetry_meaningfully_changed(
    prev: &Option<ProcessTelemetry>,
    next: &Option<ProcessTelemetry>,
) -> bool {
    match (prev, next) {
        (None, None) => false,
        (Some(_), None) | (None, Some(_)) => true,
        (Some(a), Some(b)) => {
            if a.pid != b.pid
                || a.name != b.name
                || a.listening_ports != b.listening_ports
                || a.child_count != b.child_count
            {
                return true;
            }
            // Only emit memory-only updates when working set changed by >= 2 MiB to avoid IPC noise.
            a.memory_bytes.abs_diff(b.memory_bytes) >= 2 * 1024 * 1024
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_anchor_adjusts_for_scrollback_and_clamps_to_history_floor() {
        let mut term = TerminalEngine::new(PaneId::new(), 40, 4);
        let anchor = GridAnchor::capture(&term);
        assert_eq!(anchor.resolve_grid_line(&term), 0);
        assert_eq!(anchor.resolve_visible_row(&term), 0);

        // Scroll 6 lines into a 4-row terminal -> history grows.
        for i in 0..6 {
            term.feed(format!("line-{i}\r\n").as_bytes());
        }
        let hist = term.grid_history_size();
        assert!(hist >= 3);
        assert_eq!(anchor.resolve_grid_line(&term), -(hist as i32));
        assert_eq!(anchor.resolve_visible_row(&term), 0);

        // Scrolling viewport up brings the anchor back into visible rows.
        term.set_display_offset(hist);
        assert_eq!(anchor.resolve_visible_row(&term), 0);
    }

    #[test]
    fn echoed_input_stripping_distinguishes_input_line_from_real_output() {
        // On input line: strips standard & Unicode prompts (e.g. Starship / oh-my-posh).
        assert!(is_echoed_input_line("PS C:\\repo> cargo test", "cargo test", Some(true)));
        assert!(is_echoed_input_line("❯ cargo test", "cargo test", Some(true)));
        assert!(is_echoed_input_line("cargo test", "cargo test", Some(true)));

        // Strictly below input line: never falsely strips output that repeats the command.
        assert!(!is_echoed_input_line("echo hi", "echo hi", Some(false)));
        assert!(!is_echoed_input_line("> echo hi", "echo hi", Some(false)));

        // Without 133;B: only strips when preceded by a prompt terminator glyph.
        assert!(is_echoed_input_line("❯ echo hi", "echo hi", None));
        assert!(is_echoed_input_line("user@host$ echo hi", "echo hi", None));
        assert!(!is_echoed_input_line("echo hi", "echo hi", None));
        assert!(!is_echoed_input_line("output: echo hi", "echo hi", None));
    }
}
