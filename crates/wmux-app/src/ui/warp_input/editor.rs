//! Headless WarpInput editor state machine: cursor/selection/grapheme movement,
//! undo/redo history, `@` / `/` mention detection, and universal Auto/Shell/Agent routing.

use crate::ai::{InputRoute, classify_agent_input};
use crate::ui::ai_session::ContextAttachment;
use crate::ui::warp_input::completion::{compute_completions, search_history};
use crate::ui::warp_input::shell::{WarpInputAction, detect_unclosed_shell_delimiter};
use crate::ui::warp_input::{
    MAX_HISTORY_ENTRIES, MAX_REVERSE_SEARCH_RESULTS, MAX_UNDO_STEPS, MAX_VISIBLE_LINES,
};
use gpui::{Bounds, Pixels};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WarpInputMode {
    #[default]
    Auto,
    Shell,
    Agent,
}

impl WarpInputMode {
    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Agent,
            Self::Agent => Self::Shell,
            Self::Shell => Self::Auto,
        }
    }

    pub fn toggle_agent(self) -> Self {
        match self {
            Self::Agent => Self::Auto,
            Self::Auto | Self::Shell => Self::Agent,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "⚡ Auto",
            Self::Shell => "❯ Shell",
            Self::Agent => "✦ Agent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedInputKind {
    Shell,
    Nl2Cmd,
    Agent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    Directory,
    File,
    Subcommand,
    History,
    ContextAttachment,
    SlashCommand,
}

impl CompletionKind {
    pub fn icon(self) -> &'static str {
        match self {
            Self::Directory => "📁",
            Self::File => "📄",
            Self::Subcommand => "⌘",
            Self::History => "↺",
            Self::ContextAttachment => "📎",
            Self::SlashCommand => "/",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Directory => "目录",
            Self::File => "文件",
            Self::Subcommand => "子命令",
            Self::History => "历史",
            Self::ContextAttachment => "上下文",
            Self::SlashCommand => "命令",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    pub label: String,
    pub insert_text: String,
    pub replace_range: Range<usize>,
    pub kind: CompletionKind,
    pub detail: Option<String>,
    pub attachment: Option<ContextAttachment>,
}

#[derive(Debug, Clone, Default)]
pub struct CompletionState {
    pub open: bool,
    pub items: Vec<CompletionItem>,
    pub selected: usize,
}

impl CompletionState {
    pub fn close(&mut self) {
        self.open = false;
        self.items.clear();
        self.selected = 0;
    }

    pub fn select_next(&mut self) {
        if !self.items.is_empty() {
            self.selected = (self.selected + 1) % self.items.len();
        }
    }

    pub fn select_prev(&mut self) {
        if !self.items.is_empty() {
            self.selected = (self.selected + self.items.len() - 1) % self.items.len();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReverseSearchMatch {
    pub history_idx: usize,
    pub command: String,
    /// Byte ranges within `command` that matched the search query.
    pub match_ranges: Vec<Range<usize>>,
    pub score: i32,
}

#[derive(Debug, Clone, Default)]
pub struct ReverseSearchState {
    pub open: bool,
    pub query: String,
    pub matches: Vec<ReverseSearchMatch>,
    pub selected: usize,
}

impl ReverseSearchState {
    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.matches.clear();
        self.selected = 0;
    }

    pub fn selected_match(&self) -> Option<&ReverseSearchMatch> {
        self.matches.get(self.selected)
    }

    pub fn select_next(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + 1) % self.matches.len();
        }
    }

    pub fn select_prev(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + self.matches.len() - 1) % self.matches.len();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EditSnapshot {
    pub(super) text: String,
    pub(super) cursor: usize,
    pub(super) anchor: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct WarpLineGeometry {
    pub line_idx: usize,
    pub line_byte_start: usize,
    pub line_byte_end: usize,
    pub origin_x: f32,
    pub origin_y: f32,
    pub line_height: f32,
    /// `(line_local_byte_offset, x_px_relative_to_origin_x)` for each char boundary `0..=line_len`.
    pub byte_x: Vec<(usize, f32)>,
}

impl WarpLineGeometry {
    pub fn hit_test_byte(&self, mouse_x: f32) -> usize {
        if self.byte_x.len() <= 1 {
            return self.line_byte_start;
        }
        let rel = mouse_x - self.origin_x;
        if rel <= 0.0 {
            return self.line_byte_start;
        }
        let last = self.byte_x.len() - 1;
        for i in 0..last {
            let mid = (self.byte_x[i].1 + self.byte_x[i + 1].1) * 0.5;
            if rel < mid {
                return self.line_byte_start + self.byte_x[i].0;
            }
        }
        self.line_byte_start + self.byte_x[last].0
    }
}

#[derive(Debug, Clone, Default)]
pub struct WarpInputGeometry {
    pub lines: Vec<WarpLineGeometry>,
    pub caret_bounds: Option<Bounds<Pixels>>,
}

impl WarpInputGeometry {
    pub fn hit_test_point(&self, mouse_x: f32, mouse_y: f32) -> Option<usize> {
        if self.lines.is_empty() {
            return None;
        }
        let mut best = &self.lines[0];
        if mouse_y < best.origin_y {
            return Some(best.hit_test_byte(mouse_x));
        }
        for line in &self.lines {
            if mouse_y >= line.origin_y && mouse_y <= line.origin_y + line.line_height {
                return Some(line.hit_test_byte(mouse_x));
            }
            best = line;
        }
        Some(best.hit_test_byte(mouse_x))
    }
}

/// Complete, self-contained state for the Warp-style bottom Command Input Editor.
#[derive(Debug, Clone)]
pub struct WarpInputState {
    pub(super) text: String,
    pub(super) cursor: usize,
    pub(super) anchor: Option<usize>,
    preferred_col: Option<usize>,
    dragging: bool,
    pub(super) scroll_top_line: usize,
    pub(super) ime_preedit: Option<String>,
    undo_stack: VecDeque<EditSnapshot>,
    redo_stack: VecDeque<EditSnapshot>,
    history: Vec<String>,
    history_cursor: Option<usize>,
    saved_draft: String,
    pub(super) reverse_search: ReverseSearchState,
    pub(super) completion: CompletionState,
    /// Optional per-pane user toggle to fall back to raw PTY input even when idle.
    pub raw_pty_override: bool,
    /// Universal Input mode (`Auto` / `Shell` / `Agent`), toggled via `Ctrl+I` or `Shift+Tab`.
    pub mode: WarpInputMode,
    /// Structured `@` context capsules attached to the next inline AI turn.
    pub attachments: Vec<ContextAttachment>,
    /// Active NL2Cmd (`# <intent>`) generation indicator & status note.
    pub nl2cmd_busy: bool,
    pub nl2cmd_note: Option<String>,
    /// Active AI ghost-text next-command suggestion (full suggested text).
    pub ghost_suggestion: Option<String>,
    /// Inline warning shown when submitting an incomplete command (e.g. unclosed quote `E"`).
    pub submit_warning: Option<String>,
    warned_draft: Option<String>,
    /// Synced from the live PTY screen before key handling: true when shell sits at `>> `.
    pub in_continuation: bool,
    pub(super) geometry: Rc<RefCell<WarpInputGeometry>>,
}

impl Default for WarpInputState {
    fn default() -> Self {
        Self::new()
    }
}

impl WarpInputState {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            anchor: None,
            preferred_col: None,
            dragging: false,
            scroll_top_line: 0,
            ime_preedit: None,
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            history: Vec::new(),
            history_cursor: None,
            saved_draft: String::new(),
            reverse_search: ReverseSearchState::default(),
            completion: CompletionState::default(),
            raw_pty_override: false,
            mode: WarpInputMode::Auto,
            attachments: Vec::new(),
            nl2cmd_busy: false,
            nl2cmd_note: None,
            ghost_suggestion: None,
            submit_warning: None,
            warned_draft: None,
            in_continuation: false,
            geometry: Rc::new(RefCell::new(WarpInputGeometry::default())),
        }
    }

    pub fn add_attachment(&mut self, att: ContextAttachment) {
        if !self.attachments.contains(&att) {
            self.attachments.push(att);
        }
        if self.mode == WarpInputMode::Shell {
            self.mode = WarpInputMode::Agent;
        }
    }

    pub fn remove_attachment(&mut self, idx: usize) {
        if idx < self.attachments.len() {
            self.attachments.remove(idx);
        }
    }

    pub fn take_attachments(&mut self) -> Vec<ContextAttachment> {
        std::mem::take(&mut self.attachments)
    }

    pub fn ghost_suffix(&self) -> Option<&str> {
        if self.text.contains('\n') || self.cursor != self.text.len() || self.completion.open {
            return None;
        }
        let ghost = self.ghost_suggestion.as_deref()?;
        if ghost.is_empty() {
            return None;
        }
        if self.text.is_empty() {
            return Some(ghost);
        }
        if ghost.len() > self.text.len() && ghost.starts_with(&self.text) {
            Some(&ghost[self.text.len()..])
        } else {
            None
        }
    }

    pub fn accept_ghost_suggestion(&mut self) -> bool {
        let Some(suffix) = self.ghost_suffix().map(str::to_string) else {
            return false;
        };
        if suffix.is_empty() {
            return false;
        }
        self.push_undo_snapshot();
        self.text.push_str(&suffix);
        self.cursor = self.text.len();
        self.anchor = None;
        self.ghost_suggestion = None;
        self.ensure_cursor_visible();
        true
    }

    /// Instantly updates `ghost_suggestion` from local pane command history when the current
    /// single-line input matches a recent command prefix (zero latency, Fish/Warp style).
    pub fn refresh_local_history_ghost(&mut self) {
        if self.text.is_empty() || self.text.contains('\n') || self.cursor != self.text.len() {
            if let Some(g) = self.ghost_suggestion.as_deref()
                && !self.text.is_empty()
                && !g.starts_with(&self.text)
            {
                self.ghost_suggestion = None;
            }
            return;
        }
        let prefix = self.text.as_str();
        let matched = self
            .history
            .iter()
            .rev()
            .find(|h| h.len() > prefix.len() && h.starts_with(prefix))
            .cloned();
        if matched.is_some() {
            self.ghost_suggestion = matched;
        } else if self
            .ghost_suggestion
            .as_deref()
            .is_some_and(|g| !g.starts_with(prefix))
        {
            self.ghost_suggestion = None;
        }
    }

    /// Resolves whether the current buffer will execute as a Shell command, NL2Cmd (`# ...`),
    /// or full inline AI Agent turn.
    pub fn resolve_input_kind(&self) -> ResolvedInputKind {
        classify_universal_input_kind(&self.text, self.mode, !self.attachments.is_empty())
    }

    pub fn open_custom_completion(&mut self, items: Vec<CompletionItem>) {
        if items.is_empty() {
            self.completion.close();
        } else {
            self.completion.open = true;
            self.completion.items = items;
            self.completion.selected = 0;
        }
    }

    /// Returns `(replace_range, query_after_at)` if the cursor is currently typing an `@...` reference.
    pub fn active_at_mention(&self) -> Option<(Range<usize>, String)> {
        if self.text.is_empty() {
            return None;
        }
        let cursor = clamp_char_boundary(&self.text, self.cursor);
        let line_start = self.text[..cursor].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let prefix = &self.text[line_start..cursor];
        let token_rel_start = prefix
            .rfind(|c: char| c.is_whitespace())
            .map(|i| i + 1)
            .unwrap_or(0);
        let token = &prefix[token_rel_start..];
        let query = token.strip_prefix('@')?;
        Some((line_start + token_rel_start..cursor, query.to_string()))
    }

    /// Returns `(replace_range, query_after_slash)` if line 0 starts with `/...` (slash command).
    pub fn active_slash_command(&self) -> Option<(Range<usize>, String)> {
        if self.text.contains('\n') {
            return None;
        }
        let cursor = clamp_char_boundary(&self.text, self.cursor);
        let prefix = &self.text[..cursor];
        let trimmed_start = prefix.len() - prefix.trim_start().len();
        let rest = &prefix[trimmed_start..];
        let query = rest.strip_prefix('/')?;
        if query.contains(char::is_whitespace) {
            return None;
        }
        Some((trimmed_start..cursor, query.to_string()))
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn anchor(&self) -> Option<usize> {
        self.anchor
    }

    pub fn selection_range(&self) -> Option<Range<usize>> {
        let a = self.anchor?;
        if a == self.cursor {
            None
        } else if a < self.cursor {
            Some(a..self.cursor)
        } else {
            Some(self.cursor..a)
        }
    }

    pub fn selected_text(&self) -> Option<&str> {
        let range = self.selection_range()?;
        self.text.get(range)
    }

    pub fn cursor_line_col(&self) -> (usize, usize) {
        byte_to_line_col(&self.text, self.cursor)
    }

    pub fn line_count(&self) -> usize {
        self.text.bytes().filter(|&b| b == b'\n').count() + 1
    }

    pub fn visible_line_count(&self) -> usize {
        self.line_count().clamp(1, MAX_VISIBLE_LINES)
    }

    pub fn scroll_top_line(&self) -> usize {
        self.scroll_top_line
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn ime_preedit(&self) -> Option<&str> {
        self.ime_preedit.as_deref()
    }

    pub fn set_ime_preedit(&mut self, preedit: Option<String>) {
        self.ime_preedit = preedit.filter(|s| !s.is_empty());
    }

    pub fn caret_bounds(&self) -> Option<Bounds<Pixels>> {
        self.geometry.borrow().caret_bounds
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn is_overlay_open(&self) -> bool {
        self.reverse_search.open || self.completion.open
    }

    pub fn reverse_search(&self) -> &ReverseSearchState {
        &self.reverse_search
    }

    pub fn completion(&self) -> &CompletionState {
        &self.completion
    }

    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Seeds per-pane command history (oldest -> newest) from completed blocks, deduplicated.
    pub fn seed_history<I, S>(&mut self, commands: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for cmd in commands {
            self.push_history(cmd);
        }
    }

    /// Pushes a submitted command to history, deduplicating so the newest occurrence is at the end.
    pub fn push_history(&mut self, command: impl Into<String>) {
        let cmd = normalize_newlines(&command.into());
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return;
        }
        let owned = trimmed.to_string();
        if let Some(pos) = self.history.iter().position(|h| h == &owned) {
            self.history.remove(pos);
        }
        self.history.push(owned);
        if self.history.len() > MAX_HISTORY_ENTRIES {
            let overflow = self.history.len() - MAX_HISTORY_ENTRIES;
            self.history.drain(0..overflow);
        }
    }

    /// Replaces editor buffer content (e.g. for rerun/prefill) and moves cursor to end.
    pub fn set_text(&mut self, text: impl Into<String>) {
        let normalized = normalize_newlines(&text.into());
        if normalized == self.text {
            self.cursor = self.text.len();
            self.anchor = None;
            return;
        }
        self.push_undo_snapshot();
        self.text = normalized;
        self.cursor = self.text.len();
        self.anchor = None;
        self.preferred_col = None;
        self.history_cursor = None;
        self.saved_draft.clear();
        self.completion.close();
        self.ensure_cursor_visible();
    }

    pub fn clear(&mut self) {
        if !self.text.is_empty() {
            self.push_undo_snapshot();
            self.text.clear();
        }
        self.cursor = 0;
        self.anchor = None;
        self.preferred_col = None;
        self.ime_preedit = None;
        self.history_cursor = None;
        self.saved_draft.clear();
        self.completion.close();
        self.reverse_search.close();
        self.scroll_top_line = 0;
        self.submit_warning = None;
        self.warned_draft = None;
    }

    pub fn clear_selection(&mut self) {
        self.anchor = None;
        self.dragging = false;
    }

    pub fn select_all(&mut self) {
        if self.text.is_empty() {
            self.anchor = None;
            self.cursor = 0;
        } else {
            self.anchor = Some(0);
            self.cursor = self.text.len();
        }
        self.preferred_col = None;
    }

    pub fn copy_selection(&self) -> Option<String> {
        if self.reverse_search.open {
            return (!self.reverse_search.query.is_empty())
                .then(|| self.reverse_search.query.clone());
        }
        self.selected_text().map(ToString::to_string)
    }

    pub fn cut_selection(&mut self) -> Option<String> {
        if self.reverse_search.open {
            if self.reverse_search.query.is_empty() {
                return None;
            }
            let cut = std::mem::take(&mut self.reverse_search.query);
            self.recompute_reverse_search();
            return Some(cut);
        }
        let range = self.selection_range()?;
        let cut = self.text[range.clone()].to_string();
        self.push_undo_snapshot();
        self.text.replace_range(range.clone(), "");
        self.cursor = range.start;
        self.anchor = None;
        self.preferred_col = None;
        self.exit_history_browse();
        self.completion.close();
        self.ensure_cursor_visible();
        Some(cut)
    }

    /// Commits text from IME (`EntityInputHandler::replace_text_in_range`) or direct typing.
    pub fn commit_text(&mut self, text: &str) {
        self.ime_preedit = None;
        if text.is_empty() {
            return;
        }
        if self.reverse_search.open {
            let cleaned = normalize_newlines(text).replace('\n', " ");
            self.reverse_search.query.push_str(&cleaned);
            self.recompute_reverse_search();
            return;
        }
        self.insert_text(text);
    }

    /// Pastes clipboard text (preserving multi-line content in the main editor).
    pub fn paste(&mut self, text: &str) {
        self.ime_preedit = None;
        if text.is_empty() {
            return;
        }
        if self.reverse_search.open {
            let cleaned = normalize_newlines(text).replace('\n', " ");
            self.reverse_search.query.push_str(&cleaned);
            self.recompute_reverse_search();
            return;
        }
        self.insert_text(text);
    }

    /// Inserts UTF-8 text at cursor (replacing active selection) and pushes an undo entry.
    pub fn insert_text(&mut self, text: &str) {
        let normalized = normalize_newlines(text);
        if normalized.is_empty() {
            return;
        }
        self.push_undo_snapshot();
        let insert_at = if let Some(range) = self.selection_range() {
            self.text.replace_range(range.clone(), &normalized);
            range.start
        } else {
            let pos = clamp_char_boundary(&self.text, self.cursor);
            self.text.insert_str(pos, &normalized);
            pos
        };
        self.cursor = insert_at + normalized.len();
        self.anchor = None;
        self.preferred_col = None;
        self.exit_history_browse();
        self.completion.close();
        self.ensure_cursor_visible();
    }

    pub fn insert_newline(&mut self) {
        self.insert_text("\n");
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop_back() else {
            return false;
        };
        let current = self.snapshot();
        self.redo_stack.push_back(current);
        self.restore_snapshot(prev);
        self.completion.close();
        self.ensure_cursor_visible();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop_back() else {
            return false;
        };
        let current = self.snapshot();
        self.undo_stack.push_back(current);
        self.restore_snapshot(next);
        self.completion.close();
        self.ensure_cursor_visible();
        true
    }

    /// Submits the current buffer if non-empty: pushes to history, resets editor, returns command.
    pub fn submit(&mut self) -> Option<String> {
        self.ime_preedit = None;
        self.completion.close();
        self.reverse_search.close();
        self.submit_warning = None;
        self.warned_draft = None;
        if self.text.trim().is_empty() {
            self.text.clear();
            self.cursor = 0;
            self.anchor = None;
            self.scroll_top_line = 0;
            return None;
        }
        let command = self.text.clone();
        self.push_history(command.clone());
        self.text.clear();
        self.cursor = 0;
        self.anchor = None;
        self.preferred_col = None;
        self.scroll_top_line = 0;
        self.history_cursor = None;
        self.saved_draft.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        Some(command)
    }

    /// Guarded submit: when the shell is NOT already in continuation mode (`>> `), catches accidental
    /// unclosed quotes/brackets (e.g. `E"` instead of `E:`) on the first Enter and surfaces a clear
    /// inline warning while keeping the text editable. Pressing Enter a second time on the unchanged
    /// draft force-submits it anyway.
    pub fn submit_checked(&mut self, shell_id: &str) -> Option<String> {
        let is_shell = self.resolve_input_kind() == ResolvedInputKind::Shell;
        if is_shell
            && !self.in_continuation
            && let Some(unclosed) = detect_unclosed_shell_delimiter(&self.text, shell_id)
            && self.warned_draft.as_deref() != Some(self.text.as_str())
        {
            self.warned_draft = Some(self.text.clone());
            self.submit_warning = Some(format!(
                "检测到未闭合的{unclosed}，直接发送会让终端卡在续行等待 (>> )。请修改后回车，或再按一次 Enter 强制发送"
            ));
            return None;
        }
        self.nl2cmd_note = None;
        self.ghost_suggestion = None;
        self.submit()
    }

    /// Main keyboard entry point for `input_router.rs`.
    pub fn handle_key(
        &mut self,
        key: &str,
        ctrl: bool,
        alt: bool,
        shift: bool,
        cwd: Option<&Path>,
        shell_id: &str,
    ) -> WarpInputAction {
        let lower = key.to_ascii_lowercase();

        // Alt+Enter inserts a newline; all other Alt shortcuts pass through to host (split focus, Alt+F4).
        if alt && !ctrl {
            if lower == "enter" {
                self.completion.close();
                self.insert_newline();
                return WarpInputAction::Consumed;
            }
            return WarpInputAction::Ignored;
        }

        // 1. Reverse Incremental History Search (`Ctrl+R`) mode
        if self.reverse_search.open {
            return self.handle_reverse_search_key(&lower, ctrl, shift);
        }

        // 2. Ctrl shortcuts
        if ctrl {
            return match lower.as_str() {
                "c" if !shift => {
                    if let Some(selected) = self.copy_selection() {
                        WarpInputAction::CopyToClipboard(selected)
                    } else if self.completion.open {
                        self.completion.close();
                        WarpInputAction::Consumed
                    } else if !self.text.is_empty() {
                        self.clear();
                        WarpInputAction::Consumed
                    } else {
                        WarpInputAction::ForwardCtrlC
                    }
                }
                "x" if !shift => {
                    if let Some(cut) = self.cut_selection() {
                        WarpInputAction::CopyToClipboard(cut)
                    } else {
                        WarpInputAction::Consumed
                    }
                }
                "v" if !shift => WarpInputAction::RequestPaste,
                "a" if !shift => {
                    self.select_all();
                    WarpInputAction::Consumed
                }
                "z" => {
                    if shift {
                        self.redo();
                    } else {
                        self.undo();
                    }
                    WarpInputAction::Consumed
                }
                "y" if !shift => {
                    self.redo();
                    WarpInputAction::Consumed
                }
                "i" if !shift => {
                    self.mode = self.mode.toggle_agent();
                    self.nl2cmd_note = None;
                    WarpInputAction::Consumed
                }
                "r" if !shift => {
                    self.open_reverse_search();
                    WarpInputAction::Consumed
                }
                "u" if !shift => {
                    self.delete_to_line_start();
                    WarpInputAction::Consumed
                }
                "k" if !shift => {
                    self.delete_to_line_end();
                    WarpInputAction::Consumed
                }
                "left" | "arrowleft" => {
                    self.move_word_left(shift);
                    WarpInputAction::Consumed
                }
                "right" | "arrowright" => {
                    self.move_word_right(shift);
                    WarpInputAction::Consumed
                }
                "up" | "arrowup" if !shift => WarpInputAction::SelectPrevBlock,
                "down" | "arrowdown" if !shift => WarpInputAction::SelectNextBlock,
                "home" => {
                    self.move_to_byte(0, shift);
                    WarpInputAction::Consumed
                }
                "end" => {
                    self.move_to_byte(self.text.len(), shift);
                    WarpInputAction::Consumed
                }
                "backspace" => {
                    self.delete_word_backward();
                    WarpInputAction::Consumed
                }
                "delete" => {
                    self.delete_word_forward();
                    WarpInputAction::Consumed
                }
                _ => WarpInputAction::Ignored,
            };
        }

        // 3. Unmodified / Shift-modified navigation & editing keys
        match lower.as_str() {
            "escape" => {
                if self.completion.open {
                    self.completion.close();
                    WarpInputAction::Consumed
                } else if self.selection_range().is_some() {
                    self.clear_selection();
                    WarpInputAction::Consumed
                } else {
                    WarpInputAction::FocusChanged(false)
                }
            }
            "tab" => {
                if self.completion.open {
                    if shift {
                        self.completion.select_prev();
                    } else if self.completion.items.len() == 1 {
                        self.accept_completion();
                    } else {
                        self.completion.select_next();
                    }
                } else if shift {
                    self.mode = self.mode.next();
                    self.nl2cmd_note = None;
                } else {
                    self.trigger_completion(cwd, shell_id);
                }
                WarpInputAction::Consumed
            }
            "enter" => {
                if shift {
                    self.completion.close();
                    self.insert_newline();
                    WarpInputAction::Consumed
                } else if self.completion.open {
                    self.accept_completion();
                    WarpInputAction::Consumed
                } else if let Some(cmd) = self.submit_checked(shell_id) {
                    WarpInputAction::SubmitCommand(cmd)
                } else {
                    WarpInputAction::Consumed
                }
            }
            "backspace" => {
                if self.text.is_empty() && !self.attachments.is_empty() {
                    self.attachments.pop();
                } else {
                    self.backspace();
                }
                WarpInputAction::Consumed
            }
            "delete" => {
                self.delete_forward();
                WarpInputAction::Consumed
            }
            "left" | "arrowleft" => {
                self.move_left(shift);
                WarpInputAction::Consumed
            }
            "right" | "arrowright" => {
                if !shift && self.accept_ghost_suggestion() {
                    WarpInputAction::Consumed
                } else {
                    self.move_right(shift);
                    WarpInputAction::Consumed
                }
            }
            "home" => {
                self.move_line_home(shift);
                WarpInputAction::Consumed
            }
            "end" => {
                self.move_line_end(shift);
                WarpInputAction::Consumed
            }
            "up" | "arrowup" => {
                if self.completion.open && !shift {
                    self.completion.select_prev();
                } else if !shift && self.cursor_line_col().0 == 0 {
                    self.history_prev();
                } else {
                    self.move_vertical(-1, shift);
                }
                WarpInputAction::Consumed
            }
            "down" | "arrowdown" => {
                if self.completion.open && !shift {
                    self.completion.select_next();
                } else if !shift && self.cursor_line_col().0 + 1 >= self.line_count() {
                    self.history_next();
                } else {
                    self.move_vertical(1, shift);
                }
                WarpInputAction::Consumed
            }
            "pageup" | "pagedown" | "insert" | "capslock" | "numlock" | "scrolllock" | "shift"
            | "control" | "alt" | "meta" | "super" | "windows" | "f1" | "f2" | "f3" | "f4"
            | "f5" | "f6" | "f7" | "f8" | "f9" | "f10" | "f11" | "f12" => WarpInputAction::Ignored,
            _ => WarpInputAction::PassToIme,
        }
    }

    fn handle_reverse_search_key(
        &mut self,
        lower: &str,
        ctrl: bool,
        shift: bool,
    ) -> WarpInputAction {
        if ctrl {
            return match lower {
                "r" => {
                    self.reverse_search.select_next();
                    WarpInputAction::Consumed
                }
                "g" | "c" => {
                    self.cancel_reverse_search();
                    WarpInputAction::Consumed
                }
                "v" if !shift => WarpInputAction::RequestPaste,
                "backspace" | "u" => {
                    self.reverse_search.query.clear();
                    self.recompute_reverse_search();
                    WarpInputAction::Consumed
                }
                _ => WarpInputAction::Consumed,
            };
        }

        match lower {
            "escape" => {
                self.cancel_reverse_search();
                WarpInputAction::Consumed
            }
            "enter" => {
                self.accept_reverse_search();
                WarpInputAction::Consumed
            }
            "up" | "arrowup" => {
                self.reverse_search.select_prev();
                WarpInputAction::Consumed
            }
            "down" | "arrowdown" => {
                self.reverse_search.select_next();
                WarpInputAction::Consumed
            }
            "backspace" => {
                self.reverse_search.query.pop();
                self.recompute_reverse_search();
                WarpInputAction::Consumed
            }
            "tab" => {
                self.reverse_search.select_next();
                WarpInputAction::Consumed
            }
            _ => WarpInputAction::PassToIme,
        }
    }

    // -------------------------------------------------------------------------
    // Cursor movement & editing primitives
    // -------------------------------------------------------------------------

    fn move_to_byte(&mut self, target: usize, extend: bool) {
        let clamped = clamp_char_boundary(&self.text, target);
        if extend {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = clamped;
        if self.anchor == Some(self.cursor) {
            self.anchor = None;
        }
        self.preferred_col = None;
        self.completion.close();
        self.ensure_cursor_visible();
    }

    pub fn set_cursor_line_col(&mut self, line: usize, col: usize, extend_selection: bool) {
        let byte = line_col_to_byte(&self.text, line, col);
        self.move_to_byte(byte, extend_selection);
    }

    pub fn move_left(&mut self, shift: bool) {
        if !shift && let Some(range) = self.selection_range() {
            self.move_to_byte(range.start, false);
            return;
        }
        let prev = prev_grapheme_boundary(&self.text, self.cursor);
        self.move_to_byte(prev, shift);
    }

    pub fn move_right(&mut self, shift: bool) {
        if !shift && let Some(range) = self.selection_range() {
            self.move_to_byte(range.end, false);
            return;
        }
        let next = next_grapheme_boundary(&self.text, self.cursor);
        self.move_to_byte(next, shift);
    }

    pub fn move_word_left(&mut self, shift: bool) {
        let prev = prev_word_boundary(&self.text, self.cursor);
        self.move_to_byte(prev, shift);
    }

    pub fn move_word_right(&mut self, shift: bool) {
        let next = next_word_boundary(&self.text, self.cursor);
        self.move_to_byte(next, shift);
    }

    pub fn move_line_home(&mut self, shift: bool) {
        let (line_start, _) = line_byte_bounds_at(&self.text, self.cursor);
        self.move_to_byte(line_start, shift);
    }

    pub fn move_line_end(&mut self, shift: bool) {
        let (_, line_end) = line_byte_bounds_at(&self.text, self.cursor);
        self.move_to_byte(line_end, shift);
    }

    pub fn move_vertical(&mut self, delta: isize, shift: bool) {
        let (line, col) = self.cursor_line_col();
        let target_col = self.preferred_col.unwrap_or(col);
        let max_line = self.line_count().saturating_sub(1);
        let next_line = if delta < 0 {
            line.saturating_sub(delta.unsigned_abs())
        } else {
            (line + delta as usize).min(max_line)
        };
        let byte = line_col_to_byte(&self.text, next_line, target_col);
        if shift {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = byte;
        if self.anchor == Some(self.cursor) {
            self.anchor = None;
        }
        self.preferred_col = Some(target_col);
        self.completion.close();
        self.ensure_cursor_visible();
    }

    pub fn backspace(&mut self) {
        if let Some(range) = self.selection_range() {
            self.delete_byte_range(range);
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let prev = prev_grapheme_boundary(&self.text, self.cursor);
        self.delete_byte_range(prev..self.cursor);
    }

    pub fn delete_forward(&mut self) {
        if let Some(range) = self.selection_range() {
            self.delete_byte_range(range);
            return;
        }
        if self.cursor >= self.text.len() {
            return;
        }
        let next = next_grapheme_boundary(&self.text, self.cursor);
        self.delete_byte_range(self.cursor..next);
    }

    pub fn delete_word_backward(&mut self) {
        if let Some(range) = self.selection_range() {
            self.delete_byte_range(range);
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let prev = prev_word_boundary(&self.text, self.cursor);
        self.delete_byte_range(prev..self.cursor);
    }

    pub fn delete_word_forward(&mut self) {
        if let Some(range) = self.selection_range() {
            self.delete_byte_range(range);
            return;
        }
        if self.cursor >= self.text.len() {
            return;
        }
        let next = next_word_boundary(&self.text, self.cursor);
        self.delete_byte_range(self.cursor..next);
    }

    pub fn delete_to_line_start(&mut self) {
        if let Some(range) = self.selection_range() {
            self.delete_byte_range(range);
            return;
        }
        let (line_start, _) = line_byte_bounds_at(&self.text, self.cursor);
        if self.cursor > line_start {
            self.delete_byte_range(line_start..self.cursor);
        }
    }

    pub fn delete_to_line_end(&mut self) {
        if let Some(range) = self.selection_range() {
            self.delete_byte_range(range);
            return;
        }
        let (_, line_end) = line_byte_bounds_at(&self.text, self.cursor);
        if self.cursor < line_end {
            self.delete_byte_range(self.cursor..line_end);
        }
    }

    fn delete_byte_range(&mut self, range: Range<usize>) {
        if range.start >= range.end || range.end > self.text.len() {
            return;
        }
        self.push_undo_snapshot();
        self.text.replace_range(range.clone(), "");
        self.cursor = range.start;
        self.anchor = None;
        self.preferred_col = None;
        self.exit_history_browse();
        self.completion.close();
        self.ensure_cursor_visible();
    }

    // -------------------------------------------------------------------------
    // Mouse interactions
    // -------------------------------------------------------------------------

    pub fn select_word_at(&mut self, byte_idx: usize) {
        let clamped = clamp_char_boundary(&self.text, byte_idx);
        let (start, end) = word_bounds_at_byte(&self.text, clamped);
        if start < end {
            self.anchor = Some(start);
            self.cursor = end;
        } else {
            self.anchor = None;
            self.cursor = clamped;
        }
        self.preferred_col = None;
        self.completion.close();
    }

    pub fn select_line_at(&mut self, byte_idx: usize) {
        let clamped = clamp_char_boundary(&self.text, byte_idx);
        let (start, end) = line_byte_bounds_at(&self.text, clamped);
        if start < end {
            self.anchor = Some(start);
            self.cursor = end;
        } else {
            self.anchor = None;
            self.cursor = start;
        }
        self.preferred_col = None;
        self.completion.close();
    }

    pub fn mouse_down_at(&mut self, x: f32, y: f32, shift: bool, click_count: usize) {
        let hit = self
            .geometry
            .borrow()
            .hit_test_point(x, y)
            .unwrap_or(self.text.len());
        self.completion.close();
        match click_count {
            0 | 1 => {
                self.move_to_byte(hit, shift);
                self.dragging = true;
            }
            2 => {
                self.select_word_at(hit);
                self.dragging = false;
            }
            _ => {
                self.select_line_at(hit);
                self.dragging = false;
            }
        }
    }

    pub fn mouse_drag_to(&mut self, x: f32, y: f32) {
        if !self.dragging {
            return;
        }
        let hit = self.geometry.borrow().hit_test_point(x, y);
        if let Some(hit) = hit {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
            self.cursor = clamp_char_boundary(&self.text, hit);
            self.preferred_col = None;
            self.ensure_cursor_visible();
        }
    }

    pub fn mouse_up(&mut self) {
        self.dragging = false;
        if self.anchor == Some(self.cursor) {
            self.anchor = None;
        }
    }

    pub fn scroll_lines(&mut self, delta_lines: isize) {
        let total = self.line_count();
        let max_scroll = total.saturating_sub(MAX_VISIBLE_LINES);
        if delta_lines < 0 {
            self.scroll_top_line = self
                .scroll_top_line
                .saturating_sub(delta_lines.unsigned_abs());
        } else {
            self.scroll_top_line = (self.scroll_top_line + delta_lines as usize).min(max_scroll);
        }
    }

    // -------------------------------------------------------------------------
    // History navigation & Ctrl+R reverse search
    // -------------------------------------------------------------------------

    pub fn history_prev(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        let next_idx = match self.history_cursor {
            None => {
                self.saved_draft = self.text.clone();
                self.history.len() - 1
            }
            Some(0) => return false,
            Some(idx) => idx - 1,
        };
        self.history_cursor = Some(next_idx);
        self.text = self.history[next_idx].clone();
        self.submit_warning = None;
        self.warned_draft = None;
        // Place cursor at end of first line so repeated Up continues cycling history even on multi-line items.
        let (_, first_line_end) = line_byte_bounds_at(&self.text, 0);
        self.cursor = first_line_end;
        self.anchor = None;
        self.preferred_col = None;
        self.completion.close();
        self.ensure_cursor_visible();
        true
    }

    pub fn history_next(&mut self) -> bool {
        let Some(cur_idx) = self.history_cursor else {
            return false;
        };
        if cur_idx + 1 < self.history.len() {
            let next_idx = cur_idx + 1;
            self.history_cursor = Some(next_idx);
            self.text = self.history[next_idx].clone();
            self.cursor = self.text.len();
        } else {
            self.history_cursor = None;
            self.text = std::mem::take(&mut self.saved_draft);
            self.cursor = self.text.len();
        }
        self.anchor = None;
        self.preferred_col = None;
        self.completion.close();
        self.ensure_cursor_visible();
        true
    }

    pub fn open_reverse_search(&mut self) {
        self.completion.close();
        self.ime_preedit = None;
        if self.reverse_search.open {
            self.reverse_search.select_next();
        } else {
            self.reverse_search.open = true;
            self.reverse_search.query.clear();
            self.recompute_reverse_search();
        }
    }

    pub fn cancel_reverse_search(&mut self) {
        self.reverse_search.close();
        self.ime_preedit = None;
    }

    pub fn accept_reverse_search(&mut self) -> bool {
        let idx = self.reverse_search.selected;
        self.accept_reverse_search_at(idx)
    }

    pub fn accept_reverse_search_at(&mut self, idx: usize) -> bool {
        let Some(matched) = self.reverse_search.matches.get(idx).cloned() else {
            self.reverse_search.close();
            return false;
        };
        self.reverse_search.close();
        self.ime_preedit = None;
        self.set_text(matched.command);
        true
    }

    fn recompute_reverse_search(&mut self) {
        self.reverse_search.matches =
            search_history(&self.history, &self.reverse_search.query, MAX_REVERSE_SEARCH_RESULTS);
        self.reverse_search.selected = 0;
    }

    // -------------------------------------------------------------------------
    // Tab Completion
    // -------------------------------------------------------------------------

    pub fn trigger_completion(&mut self, cwd: Option<&Path>, shell_id: &str) -> bool {
        let items = compute_completions(&self.text, self.cursor, cwd, shell_id, &self.history);
        if items.is_empty() {
            self.completion.close();
            return false;
        }
        if items.len() == 1 {
            let item = items.into_iter().next().unwrap();
            self.apply_completion_item(item);
            self.completion.close();
            return true;
        }
        self.completion.items = items;
        self.completion.selected = 0;
        self.completion.open = true;
        true
    }

    pub fn accept_completion(&mut self) -> bool {
        let idx = self.completion.selected;
        self.accept_completion_at(idx)
    }

    pub fn accept_completion_at(&mut self, idx: usize) -> bool {
        let Some(item) = self.completion.items.get(idx).cloned() else {
            self.completion.close();
            return false;
        };
        self.completion.close();
        self.apply_completion_item(item);
        true
    }

    pub fn dismiss_completion(&mut self) {
        self.completion.close();
    }

    fn apply_completion_item(&mut self, item: CompletionItem) {
        let start = clamp_char_boundary(&self.text, item.replace_range.start);
        let end = clamp_char_boundary(&self.text, item.replace_range.end).max(start);
        self.push_undo_snapshot();
        if let Some(att) = item.attachment {
            self.text.replace_range(start..end, "");
            self.cursor = start;
            self.add_attachment(att);
        } else {
            self.text.replace_range(start..end, &item.insert_text);
            self.cursor = start + item.insert_text.len();
        }
        self.anchor = None;
        self.preferred_col = None;
        self.exit_history_browse();
        self.ensure_cursor_visible();
    }

    // -------------------------------------------------------------------------
    // Internal helpers
    // -------------------------------------------------------------------------

    fn snapshot(&self) -> EditSnapshot {
        EditSnapshot {
            text: self.text.clone(),
            cursor: self.cursor,
            anchor: self.anchor,
        }
    }

    fn push_undo_snapshot(&mut self) {
        self.submit_warning = None;
        self.warned_draft = None;
        self.nl2cmd_note = None;
        let snap = self.snapshot();
        if self.undo_stack.back() == Some(&snap) {
            return;
        }
        self.undo_stack.push_back(snap);
        while self.undo_stack.len() > MAX_UNDO_STEPS {
            self.undo_stack.pop_front();
        }
        self.redo_stack.clear();
    }

    fn restore_snapshot(&mut self, snap: EditSnapshot) {
        self.submit_warning = None;
        self.warned_draft = None;
        self.text = snap.text;
        self.cursor = clamp_char_boundary(&self.text, snap.cursor);
        self.anchor = snap.anchor.map(|a| clamp_char_boundary(&self.text, a));
        self.preferred_col = None;
    }

    fn exit_history_browse(&mut self) {
        self.history_cursor = None;
        self.saved_draft.clear();
    }

    fn ensure_cursor_visible(&mut self) {
        let (cursor_line, _) = self.cursor_line_col();
        let total = self.line_count();
        let max_scroll = total.saturating_sub(MAX_VISIBLE_LINES);
        if cursor_line < self.scroll_top_line {
            self.scroll_top_line = cursor_line;
        } else if cursor_line >= self.scroll_top_line + MAX_VISIBLE_LINES {
            self.scroll_top_line = cursor_line + 1 - MAX_VISIBLE_LINES;
        }
        self.scroll_top_line = self.scroll_top_line.min(max_scroll);
    }
}

// =============================================================================
// UTF-8 & Grapheme / Word / Line Utilities
// =============================================================================

pub(super) fn normalize_newlines(s: &str) -> String {
    if !s.contains('\r') {
        return s.to_string();
    }
    s.replace("\r\n", "\n").replace('\r', "\n")
}

pub(super) fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn is_combining_or_extend(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x1F3FB..=0x1F3FF
            | 0xE0100..=0xE01EF
    )
}

fn prev_char(s: &str, byte_idx: usize) -> Option<(usize, char)> {
    let idx = clamp_char_boundary(s, byte_idx);
    s[..idx].char_indices().next_back()
}

pub fn prev_grapheme_boundary(s: &str, byte_idx: usize) -> usize {
    let pos = clamp_char_boundary(s, byte_idx);
    if pos == 0 {
        return 0;
    }
    let Some((mut start, mut ch)) = prev_char(s, pos) else {
        return 0;
    };
    loop {
        while start > 0 && is_combining_or_extend(ch) {
            if let Some((p, c)) = prev_char(s, start) {
                start = p;
                ch = c;
            } else {
                break;
            }
        }
        // Keep emoji ZWJ clusters intact (`base + \u{200D} + next`).
        if let Some((zwj_pos, '\u{200D}')) = prev_char(s, start)
            && let Some((before_zwj, before_ch)) = prev_char(s, zwj_pos)
        {
            start = before_zwj;
            ch = before_ch;
            continue;
        }
        break;
    }
    start
}

pub fn next_grapheme_boundary(s: &str, byte_idx: usize) -> usize {
    let pos = clamp_char_boundary(s, byte_idx);
    if pos >= s.len() {
        return s.len();
    }
    let Some(first) = s[pos..].chars().next() else {
        return s.len();
    };
    let mut end = pos + first.len_utf8();
    while let Some(next) = s[end..].chars().next() {
        if next == '\u{200D}' {
            end += next.len_utf8();
            if let Some(after_zwj) = s[end..].chars().next() {
                end += after_zwj.len_utf8();
                continue;
            }
            break;
        } else if is_combining_or_extend(next) {
            end += next.len_utf8();
        } else {
            break;
        }
    }
    end
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordCharClass {
    Newline,
    Space,
    Word,
    Punct,
}

fn classify_word_char(ch: char) -> WordCharClass {
    if ch == '\n' {
        WordCharClass::Newline
    } else if ch.is_whitespace() {
        WordCharClass::Space
    } else if ch.is_alphanumeric() || ch == '_' {
        WordCharClass::Word
    } else {
        WordCharClass::Punct
    }
}

pub fn prev_word_boundary(s: &str, byte_idx: usize) -> usize {
    let mut pos = clamp_char_boundary(s, byte_idx);
    if pos == 0 {
        return 0;
    }
    if let Some((p, ch)) = prev_char(s, pos)
        && ch == '\n'
    {
        return p;
    }
    while let Some((p, ch)) = prev_char(s, pos) {
        if classify_word_char(ch) == WordCharClass::Space {
            pos = p;
        } else {
            break;
        }
    }
    let Some((p, ch)) = prev_char(s, pos) else {
        return pos;
    };
    let target_class = classify_word_char(ch);
    if target_class == WordCharClass::Newline {
        return pos;
    }
    pos = p;
    while let Some((prev_p, prev_c)) = prev_char(s, pos) {
        if classify_word_char(prev_c) == target_class {
            pos = prev_p;
        } else {
            break;
        }
    }
    pos
}

pub fn next_word_boundary(s: &str, byte_idx: usize) -> usize {
    let mut pos = clamp_char_boundary(s, byte_idx);
    if pos >= s.len() {
        return s.len();
    }
    if let Some('\n') = s[pos..].chars().next() {
        return pos + 1;
    }
    while let Some(ch) = s[pos..].chars().next() {
        if classify_word_char(ch) == WordCharClass::Space {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }
    let Some(first) = s[pos..].chars().next() else {
        return pos;
    };
    let target_class = classify_word_char(first);
    if target_class == WordCharClass::Newline {
        return pos;
    }
    pos += first.len_utf8();
    while let Some(ch) = s[pos..].chars().next() {
        if classify_word_char(ch) == target_class {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }
    pos
}

fn word_bounds_at_byte(s: &str, byte_idx: usize) -> (usize, usize) {
    let (line_start, line_end) = line_byte_bounds_at(s, byte_idx);
    if line_start == line_end {
        return (line_start, line_start);
    }
    let line = &s[line_start..line_end];
    let local = byte_idx.saturating_sub(line_start).min(line.len());
    let anchor_local = if local < line.len() {
        local
    } else {
        prev_char(line, line.len()).map(|(p, _)| p).unwrap_or(0)
    };
    let Some(ch) = line[anchor_local..].chars().next() else {
        return (line_start, line_start);
    };
    let target = classify_word_char(ch);
    let mut start = anchor_local;
    while let Some((p, c)) = prev_char(line, start) {
        if classify_word_char(c) == target {
            start = p;
        } else {
            break;
        }
    }
    let mut end = anchor_local + ch.len_utf8();
    while let Some(c) = line[end..].chars().next() {
        if classify_word_char(c) == target {
            end += c.len_utf8();
        } else {
            break;
        }
    }
    (line_start + start, line_start + end)
}

pub(super) fn line_byte_ranges(s: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (idx, b) in s.bytes().enumerate() {
        if b == b'\n' {
            out.push(start..idx);
            start = idx + 1;
        }
    }
    out.push(start..s.len());
    out
}

pub(super) fn line_byte_bounds_at(s: &str, byte_idx: usize) -> (usize, usize) {
    let pos = clamp_char_boundary(s, byte_idx);
    let start = s[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let end = s[pos..].find('\n').map(|i| pos + i).unwrap_or(s.len());
    (start, end)
}

pub(super) fn byte_to_line_col(s: &str, byte_idx: usize) -> (usize, usize) {
    let pos = clamp_char_boundary(s, byte_idx);
    let prefix = &s[..pos];
    let line = prefix.bytes().filter(|&b| b == b'\n').count();
    let line_start = prefix.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col = s[line_start..pos].chars().count();
    (line, col)
}

fn line_col_to_byte(s: &str, line_idx: usize, char_col: usize) -> usize {
    let ranges = line_byte_ranges(s);
    let range = &ranges[line_idx.min(ranges.len().saturating_sub(1))];
    let line = &s[range.clone()];
    let local = line
        .char_indices()
        .nth(char_col)
        .map(|(i, _)| i)
        .unwrap_or(line.len());
    range.start + local
}

/// Terminal-first Universal Input classifier for `WarpInputMode::Auto`.
///
/// Never hijacks single-token CLI commands, paths, drive letters (`E:`), or typos like `E"` as AI;
/// accurately routes `# <intent>` to NL2Cmd and Chinese/natural-language prompts, `?` queries,
/// slash commands (`/plan`, `/clear`, `/compact`, `/rules`, ...), or `@`-attached prompts to Agent.
pub fn classify_universal_input_kind(
    raw: &str,
    mode: WarpInputMode,
    has_attachments: bool,
) -> ResolvedInputKind {
    if mode == WarpInputMode::Shell {
        return ResolvedInputKind::Shell;
    }
    if mode == WarpInputMode::Agent {
        return ResolvedInputKind::Agent;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return if has_attachments {
            ResolvedInputKind::Agent
        } else {
            ResolvedInputKind::Shell
        };
    }
    if has_attachments {
        return ResolvedInputKind::Agent;
    }
    if trimmed.starts_with("# ") && trimmed.len() > 2 {
        return ResolvedInputKind::Nl2Cmd;
    }
    if trimmed.starts_with('/') {
        let first = trimmed.split_whitespace().next().unwrap_or("");
        let is_builtin_slash = matches!(
            first.to_ascii_lowercase().as_str(),
            "/plan" | "/diagnose" | "/execute" | "/clear" | "/compact" | "/rules" | "/help"
        );
        if is_builtin_slash {
            return ResolvedInputKind::Agent;
        }
    }
    if trimmed.starts_with('?')
        || trimmed.starts_with('？')
        || trimmed.starts_with("@ai ")
        || trimmed.ends_with('?')
        || trimmed.ends_with('？')
    {
        return ResolvedInputKind::Agent;
    }

    let has_cjk = trimmed.chars().any(|c| {
        matches!(
            c as u32,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3000..=0x303F | 0xFF00..=0xFFEF
        )
    });
    if has_cjk {
        return match classify_agent_input(trimmed, false) {
            Some(InputRoute::DirectShellCommand(_)) => ResolvedInputKind::Shell,
            _ => ResolvedInputKind::Agent,
        };
    }

    // Multi-word English natural-language sentences (never single tokens or shell pipelines).
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() >= 3
        && !trimmed.contains('|')
        && !trimmed.contains("&&")
        && !trimmed.contains(">>")
        && !trimmed.contains(" --")
    {
        let first_lower = words[0].to_ascii_lowercase();
        let is_nl_starter = matches!(
            first_lower.as_str(),
            "how"
                | "what"
                | "why"
                | "where"
                | "when"
                | "who"
                | "which"
                | "explain"
                | "fix"
                | "debug"
                | "help"
                | "please"
                | "can"
                | "could"
                | "would"
                | "should"
                | "refactor"
                | "implement"
                | "create"
                | "write"
                | "analyze"
                | "summarise"
                | "summarize"
                | "review"
                | "optimize"
                | "check"
        );
        if is_nl_starter {
            return match classify_agent_input(trimmed, false) {
                Some(InputRoute::DirectShellCommand(_)) => ResolvedInputKind::Shell,
                _ => ResolvedInputKind::Agent,
            };
        }
    }

    ResolvedInputKind::Shell
}
