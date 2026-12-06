use crate::ui::app_view::WmuxApp;
use crate::ui::theme::Theme;
use anyhow::{Context as AnyhowContext, Result, bail};
use gpui::{
    Bounds, Context, Hsla, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, ScrollDelta, ScrollWheelEvent,
    SharedString, StatefulInteractiveElement, Styled, canvas, div, px, rgb, rgba,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

const MAX_UNDO_STEPS: usize = 100;
const MAX_HIGHLIGHT_LINE_BYTES: usize = 4096;
const DEFAULT_LINE_HEIGHT_PX: f32 = 21.0;
const GUTTER_TOTAL_PX: f32 = 10.0 + 44.0 + 12.0; // row px(10) + line-num w(44) + gap(12)
const DEFAULT_VISIBLE_ROWS: usize = 30;
const DEFAULT_CHAR_ADVANCE_PX: f32 = 8.4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorKeyOutcome {
    Consumed,
    PassToIme,
    Saved,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorOverlayMode {
    Normal,
    Find,
    GoToLine,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct EditorPos {
    pub line: usize,
    pub col: usize,
}

impl EditorPos {
    pub const fn new(line: usize, col: usize) -> Self {
        Self { line, col }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindMatch {
    pub line: usize,
    pub start_col: usize,
    pub end_col: usize,
}

#[derive(Debug, Clone)]
struct EditRecord {
    start_line: usize,
    removed_lines: Vec<String>,
    inserted_line_count: usize,
    before_cursor: EditorPos,
    before_anchor: Option<EditorPos>,
    after_cursor: EditorPos,
    after_anchor: Option<EditorPos>,
    before_rev: usize,
    after_rev: usize,
}

#[derive(Debug, Clone, Copy)]
struct ViewportMetrics {
    body_left_x: f32,
    body_top_y: f32,
    body_bottom_y: f32,
    visible_rows: usize,
    line_height_px: f32,
    char_advance_px: f32,
}

impl Default for ViewportMetrics {
    fn default() -> Self {
        Self {
            body_left_x: 0.0,
            body_top_y: 0.0,
            body_bottom_y: 600.0,
            visible_rows: DEFAULT_VISIBLE_ROWS,
            line_height_px: DEFAULT_LINE_HEIGHT_PX,
            char_advance_px: DEFAULT_CHAR_ADVANCE_PX,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CodeEditorState {
    path: PathBuf,
    language: CodeLanguage,
    lines: Vec<String>,
    use_crlf: bool,
    trailing_newline: bool,
    read_only: bool,
    cursor_line: usize,
    cursor_col: usize,
    selection_anchor: Option<EditorPos>,
    dragging_selection: bool,
    scroll_top: usize,
    dirty: bool,
    revision: usize,
    saved_revision: usize,
    next_revision: usize,
    undo_stack: VecDeque<EditRecord>,
    redo_stack: VecDeque<EditRecord>,
    status_message: Option<String>,
    ime_preedit: Option<String>,
    overlay_mode: EditorOverlayMode,
    find_query: String,
    find_matches: Vec<FindMatch>,
    find_active_idx: Option<usize>,
    goto_input: String,
    viewport: Rc<RefCell<ViewportMetrics>>,
}

impl CodeEditorState {
    pub fn open_file(path: &Path, initial_line: Option<usize>) -> Result<Self> {
        let (lines, use_crlf, trailing_newline, status) = if path.exists() {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            let use_crlf = raw.contains("\r\n");
            let trailing_newline = raw.ends_with('\n');
            let normalized = raw.replace("\r\n", "\n");
            let mut lines: Vec<String> = normalized.split('\n').map(ToString::to_string).collect();
            if trailing_newline && lines.len() > 1 && lines.last().is_some_and(|l| l.is_empty()) {
                lines.pop();
            }
            if lines.is_empty() {
                lines.push(String::new());
            }
            (lines, use_crlf, trailing_newline, None)
        } else {
            (
                vec![String::new()],
                cfg!(windows),
                true,
                Some("新文件（按 Ctrl+S 保存）".to_string()),
            )
        };

        let line_count = lines.len();
        let cursor_line = initial_line
            .map(|l| l.saturating_sub(1).min(line_count.saturating_sub(1)))
            .unwrap_or(0);
        let scroll_top = cursor_line.saturating_sub(8);

        Ok(Self {
            path: path.to_path_buf(),
            language: detect_language(path),
            lines,
            use_crlf,
            trailing_newline,
            read_only: false,
            cursor_line,
            cursor_col: 0,
            selection_anchor: None,
            dragging_selection: false,
            scroll_top,
            dirty: false,
            revision: 0,
            saved_revision: 0,
            next_revision: 0,
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            status_message: status,
            ime_preedit: None,
            overlay_mode: EditorOverlayMode::Normal,
            find_query: String::new(),
            find_matches: Vec::new(),
            find_active_idx: None,
            goto_input: String::new(),
            viewport: Rc::new(RefCell::new(ViewportMetrics::default())),
        })
    }

    /// Opens a full line-by-line unified diff comparison inside the built-in editor for AI patch inspection.
    pub fn open_diff_preview(target_path: &Path, summary: &str, diff_text: &str) -> Self {
        let mut lines: Vec<String> = diff_text
            .replace("\r\n", "\n")
            .split('\n')
            .map(ToString::to_string)
            .collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        Self {
            path: PathBuf::from(format!("{} (Diff 预览)", target_path.display())),
            language: CodeLanguage::PlainText,
            lines,
            use_crlf: false,
            trailing_newline: true,
            read_only: true,
            cursor_line: 0,
            cursor_col: 0,
            selection_anchor: None,
            dragging_selection: false,
            scroll_top: 0,
            dirty: false,
            revision: 0,
            saved_revision: 0,
            next_revision: 0,
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            status_message: Some(format!(
                "AI 变更完整对比：{summary}（只读预览，按 Esc 返回）"
            )),
            ime_preedit: None,
            overlay_mode: EditorOverlayMode::Normal,
            find_query: String::new(),
            find_matches: Vec::new(),
            find_active_idx: None,
            goto_input: String::new(),
            viewport: Rc::new(RefCell::new(ViewportMetrics::default())),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn language(&self) -> CodeLanguage {
        self.language
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub fn cursor(&self) -> (usize, usize) {
        (self.cursor_line, self.cursor_col)
    }

    pub fn cursor_pos(&self) -> EditorPos {
        EditorPos::new(self.cursor_line, self.cursor_col)
    }

    pub fn scroll_top(&self) -> usize {
        self.scroll_top
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn status_message(&self) -> Option<&str> {
        self.status_message.as_deref()
    }

    pub fn ime_preedit(&self) -> Option<&str> {
        self.ime_preedit.as_deref()
    }

    pub fn set_ime_preedit(&mut self, preedit: Option<String>) {
        self.ime_preedit = preedit.filter(|s| !s.is_empty());
    }

    pub fn overlay_mode(&self) -> EditorOverlayMode {
        self.overlay_mode
    }

    pub fn find_query(&self) -> &str {
        &self.find_query
    }

    pub fn find_matches(&self) -> &[FindMatch] {
        &self.find_matches
    }

    pub fn find_active_idx(&self) -> Option<usize> {
        self.find_active_idx
    }

    pub fn goto_input(&self) -> &str {
        &self.goto_input
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging_selection
    }

    pub fn selection_range(&self) -> Option<(EditorPos, EditorPos)> {
        let anchor = self.selection_anchor?;
        let cur = self.cursor_pos();
        if anchor == cur {
            None
        } else if anchor < cur {
            Some((anchor, cur))
        } else {
            Some((cur, anchor))
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = self.selection_range()?;
        if start.line == end.line {
            let line = &self.lines[start.line];
            let s = char_to_byte_idx(line, start.col);
            let e = char_to_byte_idx(line, end.col);
            return Some(line[s..e].to_string());
        }
        let mut out = String::new();
        let first = &self.lines[start.line];
        out.push_str(&first[char_to_byte_idx(first, start.col)..]);
        for line in &self.lines[start.line + 1..end.line] {
            out.push('\n');
            out.push_str(line);
        }
        let last = &self.lines[end.line];
        out.push('\n');
        out.push_str(&last[..char_to_byte_idx(last, end.col)]);
        Some(out)
    }

    /// Zero-allocation character count of the active selection (including line breaks),
    /// keeping per-frame footer rendering fast even on `Ctrl+A` over large files.
    pub fn selected_char_count(&self) -> Option<usize> {
        let (start, end) = self.selection_range()?;
        if start.line == end.line {
            return Some(end.col.saturating_sub(start.col));
        }
        let mut total = self.lines[start.line]
            .chars()
            .count()
            .saturating_sub(start.col);
        for line in &self.lines[start.line + 1..end.line] {
            total += 1 + line.chars().count();
        }
        total += 1 + end.col;
        Some(total)
    }

    pub fn clear_selection(&mut self) {
        self.selection_anchor = None;
        self.dragging_selection = false;
    }

    pub fn select_all(&mut self) {
        let last_line = self.lines.len().saturating_sub(1);
        let last_col = self.lines[last_line].chars().count();
        self.selection_anchor = Some(EditorPos::new(0, 0));
        self.cursor_line = last_line;
        self.cursor_col = last_col;
        self.dragging_selection = false;
    }

    pub fn copy_selection(&mut self) -> Option<String> {
        match self.overlay_mode {
            EditorOverlayMode::Find => {
                if self.find_query.is_empty() {
                    None
                } else {
                    Some(self.find_query.clone())
                }
            }
            EditorOverlayMode::GoToLine => {
                if self.goto_input.is_empty() {
                    None
                } else {
                    Some(self.goto_input.clone())
                }
            }
            EditorOverlayMode::Normal => {
                let text = self.selected_text()?;
                let chars = text.chars().count();
                self.status_message = Some(format!("已复制 {chars} 个字符"));
                Some(text)
            }
        }
    }

    pub fn cut_selection(&mut self) -> Option<String> {
        match self.overlay_mode {
            EditorOverlayMode::Find => {
                if self.find_query.is_empty() {
                    return None;
                }
                let text = std::mem::take(&mut self.find_query);
                self.recompute_find_matches(false);
                Some(text)
            }
            EditorOverlayMode::GoToLine => {
                if self.goto_input.is_empty() {
                    return None;
                }
                Some(std::mem::take(&mut self.goto_input))
            }
            EditorOverlayMode::Normal => {
                let text = self.selected_text()?;
                if self.read_only {
                    self.status_message = Some("只读预览模式仅支持复制，不可剪切".to_string());
                    return Some(text);
                }
                let chars = text.chars().count();
                self.replace_selection_or_insert("");
                self.status_message = Some(format!("已剪切 {chars} 个字符"));
                Some(text)
            }
        }
    }

    fn clamp_pos(&self, line: usize, col: usize) -> EditorPos {
        let l = line.min(self.lines.len().saturating_sub(1));
        let max_col = self.lines[l].chars().count();
        EditorPos::new(l, col.min(max_col))
    }

    fn visible_rows(&self) -> usize {
        self.viewport.borrow().visible_rows.max(4)
    }

    pub fn set_cursor(&mut self, line: usize, col: usize) {
        let pos = self.clamp_pos(line, col);
        self.cursor_line = pos.line;
        self.cursor_col = pos.col;
        self.selection_anchor = None;
        self.dragging_selection = false;
        let rows = self.visible_rows();
        self.ensure_cursor_visible(rows);
    }

    pub fn col_for_pixel_offset(&self, line_idx: usize, rel_x: f32, char_advance: f32) -> usize {
        let Some(line) = self.lines.get(line_idx) else {
            return 0;
        };
        if rel_x <= 0.0 || char_advance <= 0.1 {
            return 0;
        }
        let mut acc_x = 0.0f32;
        for (idx, ch) in line.chars().enumerate() {
            let width = char_display_width(ch) as f32 * char_advance;
            if rel_x < acc_x + width * 0.5 {
                return idx;
            }
            acc_x += width;
        }
        line.chars().count()
    }

    pub fn col_from_window_x(&self, line_idx: usize, window_x: f32) -> usize {
        let m = *self.viewport.borrow();
        let text_left_x = m.body_left_x + GUTTER_TOTAL_PX;
        self.col_for_pixel_offset(line_idx, window_x - text_left_x, m.char_advance_px)
    }

    pub fn pos_from_window_point(&self, window_x: f32, window_y: f32) -> (usize, usize, i32) {
        let m = *self.viewport.borrow();
        let last_line = self.lines.len().saturating_sub(1);
        let content_top = m.body_top_y + 6.0;
        let content_bottom = (m.body_bottom_y - 6.0).max(content_top + m.line_height_px);
        let lh = m.line_height_px.max(12.0);
        if window_y < content_top {
            let target_line = self.scroll_top.saturating_sub(1);
            let col = self.col_from_window_x(target_line, window_x);
            return (target_line, col, -1);
        }
        if window_y > content_bottom {
            let target_line = (self.scroll_top + m.visible_rows).min(last_line);
            let col = self.col_from_window_x(target_line, window_x);
            return (target_line, col, 1);
        }
        let row_offset = ((window_y - content_top) / lh).floor() as usize;
        let raw_line = self.scroll_top + row_offset;
        if raw_line > last_line {
            let eof_col = self.lines[last_line].chars().count();
            return (last_line, eof_col, 0);
        }
        let col = self.col_from_window_x(raw_line, window_x);
        (raw_line, col, 0)
    }

    pub fn drag_at_window_point(&mut self, window_x: f32, window_y: f32) {
        if !self.dragging_selection {
            return;
        }
        let (line, col, scroll_delta) = self.pos_from_window_point(window_x, window_y);
        if scroll_delta != 0 {
            self.scroll_by(scroll_delta);
        }
        self.drag_to(line, col);
    }

    pub fn click_at(&mut self, line: usize, col: usize, extend: bool, click_count: usize) {
        self.overlay_mode = EditorOverlayMode::Normal;
        self.ime_preedit = None;
        let pos = self.clamp_pos(line, col);
        if click_count >= 3 {
            let max_col = self.lines[pos.line].chars().count();
            self.selection_anchor = Some(EditorPos::new(pos.line, 0));
            self.cursor_line = pos.line;
            self.cursor_col = max_col;
            self.dragging_selection = false;
            return;
        }
        if click_count == 2 {
            let (ws, we) = word_bounds_at(&self.lines[pos.line], pos.col);
            self.selection_anchor = Some(EditorPos::new(pos.line, ws));
            self.cursor_line = pos.line;
            self.cursor_col = we;
            self.dragging_selection = false;
            return;
        }
        if extend {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.cursor_pos());
            }
            self.cursor_line = pos.line;
            self.cursor_col = pos.col;
            self.dragging_selection = true;
        } else {
            self.cursor_line = pos.line;
            self.cursor_col = pos.col;
            self.selection_anchor = Some(pos);
            self.dragging_selection = true;
        }
        let rows = self.visible_rows();
        self.ensure_cursor_visible(rows);
    }

    pub fn drag_to(&mut self, line: usize, col: usize) {
        if !self.dragging_selection {
            return;
        }
        let pos = self.clamp_pos(line, col);
        if self.selection_anchor.is_none() {
            self.selection_anchor = Some(self.cursor_pos());
        }
        self.cursor_line = pos.line;
        self.cursor_col = pos.col;
        let rows = self.visible_rows();
        self.ensure_cursor_visible(rows);
    }

    pub fn end_drag(&mut self) {
        self.dragging_selection = false;
        if self.selection_anchor == Some(self.cursor_pos()) {
            self.selection_anchor = None;
        }
    }

    pub fn scroll_by(&mut self, delta: i32) {
        let max_top = self.lines.len().saturating_sub(1);
        if delta < 0 {
            self.scroll_top = self.scroll_top.saturating_sub(delta.unsigned_abs() as usize);
        } else {
            self.scroll_top = (self.scroll_top + delta as usize).min(max_top);
        }
    }

    fn ensure_cursor_visible(&mut self, visible_rows: usize) {
        let rows = visible_rows.max(1);
        if self.cursor_line < self.scroll_top {
            self.scroll_top = self.cursor_line;
        } else if self.cursor_line >= self.scroll_top + rows {
            self.scroll_top = self.cursor_line + 1 - rows;
        }
    }

    pub fn save(&mut self) -> Result<()> {
        if self.read_only {
            bail!("只读预览模式不可保存");
        }
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let sep = if self.use_crlf { "\r\n" } else { "\n" };
        let mut out = self.lines.join(sep);
        if self.trailing_newline {
            out.push_str(sep);
        }
        std::fs::write(&self.path, out)
            .with_context(|| format!("failed to write {}", self.path.display()))?;
        self.saved_revision = self.revision;
        self.dirty = false;
        self.status_message = Some(format!("已保存 {}", self.path.display()));
        Ok(())
    }

    fn apply_splice_edit(
        &mut self,
        start_line: usize,
        old_end_excl: usize,
        replacement: Vec<String>,
        after_cursor: EditorPos,
        after_anchor: Option<EditorPos>,
    ) {
        if self.read_only {
            self.status_message = Some("只读预览模式不可编辑".to_string());
            return;
        }
        let before_cursor = self.cursor_pos();
        let before_anchor = self.selection_anchor;
        let before_rev = self.revision;
        let removed_lines = self.lines[start_line..old_end_excl].to_vec();
        let inserted_line_count = replacement.len();

        self.lines.splice(start_line..old_end_excl, replacement);
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }

        self.next_revision += 1;
        let after_rev = self.next_revision;
        self.revision = after_rev;
        self.dirty = self.revision != self.saved_revision;
        self.cursor_line = after_cursor.line.min(self.lines.len().saturating_sub(1));
        self.cursor_col = after_cursor
            .col
            .min(self.lines[self.cursor_line].chars().count());
        self.selection_anchor = after_anchor;
        self.dragging_selection = false;
        self.status_message = None;

        self.undo_stack.push_back(EditRecord {
            start_line,
            removed_lines,
            inserted_line_count,
            before_cursor,
            before_anchor,
            after_cursor: self.cursor_pos(),
            after_anchor: self.selection_anchor,
            before_rev,
            after_rev,
        });
        while self.undo_stack.len() > MAX_UNDO_STEPS {
            self.undo_stack.pop_front();
        }
        self.redo_stack.clear();

        if !self.find_query.is_empty() {
            self.recompute_find_matches(false);
        }
        let rows = self.visible_rows();
        self.ensure_cursor_visible(rows);
    }

    pub fn undo(&mut self) -> bool {
        let Some(rec) = self.undo_stack.pop_back() else {
            return false;
        };
        let end = (rec.start_line + rec.inserted_line_count).min(self.lines.len());
        let current_slice = self.lines[rec.start_line..end].to_vec();
        let restored_count = rec.removed_lines.len();
        self.lines
            .splice(rec.start_line..end, rec.removed_lines.clone());
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_line = rec.before_cursor.line.min(self.lines.len().saturating_sub(1));
        self.cursor_col = rec
            .before_cursor
            .col
            .min(self.lines[self.cursor_line].chars().count());
        self.selection_anchor = rec.before_anchor;
        self.dragging_selection = false;
        self.revision = rec.before_rev;
        self.dirty = self.revision != self.saved_revision;
        self.status_message = Some("已撤销".to_string());

        self.redo_stack.push_back(EditRecord {
            start_line: rec.start_line,
            removed_lines: current_slice,
            inserted_line_count: restored_count,
            before_cursor: rec.before_cursor,
            before_anchor: rec.before_anchor,
            after_cursor: rec.after_cursor,
            after_anchor: rec.after_anchor,
            before_rev: rec.before_rev,
            after_rev: rec.after_rev,
        });
        if !self.find_query.is_empty() {
            self.recompute_find_matches(false);
        }
        let rows = self.visible_rows();
        self.ensure_cursor_visible(rows);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(rec) = self.redo_stack.pop_back() else {
            return false;
        };
        let end = (rec.start_line + rec.inserted_line_count).min(self.lines.len());
        let current_slice = self.lines[rec.start_line..end].to_vec();
        let reapplied_count = rec.removed_lines.len();
        self.lines
            .splice(rec.start_line..end, rec.removed_lines.clone());
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_line = rec.after_cursor.line.min(self.lines.len().saturating_sub(1));
        self.cursor_col = rec
            .after_cursor
            .col
            .min(self.lines[self.cursor_line].chars().count());
        self.selection_anchor = rec.after_anchor;
        self.dragging_selection = false;
        self.revision = rec.after_rev;
        self.dirty = self.revision != self.saved_revision;
        self.status_message = Some("已重做".to_string());

        self.undo_stack.push_back(EditRecord {
            start_line: rec.start_line,
            removed_lines: current_slice,
            inserted_line_count: reapplied_count,
            before_cursor: rec.before_cursor,
            before_anchor: rec.before_anchor,
            after_cursor: rec.after_cursor,
            after_anchor: rec.after_anchor,
            before_rev: rec.before_rev,
            after_rev: rec.after_rev,
        });
        if !self.find_query.is_empty() {
            self.recompute_find_matches(false);
        }
        let rows = self.visible_rows();
        self.ensure_cursor_visible(rows);
        true
    }

    fn replace_range(&mut self, start: EditorPos, end: EditorPos, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let prefix_line = &self.lines[start.line];
        let suffix_line = &self.lines[end.line];
        let prefix = &prefix_line[..char_to_byte_idx(prefix_line, start.col)];
        let suffix = &suffix_line[char_to_byte_idx(suffix_line, end.col)..];

        let parts: Vec<&str> = normalized.split('\n').collect();
        let (replacement, new_cursor) = if parts.len() == 1 {
            let combined = format!("{prefix}{}{suffix}", parts[0]);
            let new_col = start.col + parts[0].chars().count();
            (vec![combined], EditorPos::new(start.line, new_col))
        } else {
            let mut new_lines = Vec::with_capacity(parts.len());
            new_lines.push(format!("{prefix}{}", parts[0]));
            for mid in &parts[1..parts.len() - 1] {
                new_lines.push((*mid).to_string());
            }
            let last_part = parts[parts.len() - 1];
            let last_col = last_part.chars().count();
            new_lines.push(format!("{last_part}{suffix}"));
            let new_line = start.line + parts.len() - 1;
            (new_lines, EditorPos::new(new_line, last_col))
        };

        self.apply_splice_edit(start.line, end.line + 1, replacement, new_cursor, None);
    }

    fn replace_selection_or_insert(&mut self, text: &str) {
        let (start, end) = self
            .selection_range()
            .unwrap_or_else(|| (self.cursor_pos(), self.cursor_pos()));
        self.replace_range(start, end, text);
    }

    pub fn commit_text(&mut self, text: &str) {
        self.ime_preedit = None;
        if text.is_empty() {
            return;
        }
        match self.overlay_mode {
            EditorOverlayMode::Normal => {
                self.replace_selection_or_insert(text);
            }
            EditorOverlayMode::Find => {
                let clean = text.replace(['\r', '\n'], "");
                self.find_query.push_str(&clean);
                self.recompute_find_matches(true);
            }
            EditorOverlayMode::GoToLine => {
                for ch in text.chars() {
                    if ch.is_ascii_digit() {
                        self.goto_input.push(ch);
                    }
                }
            }
        }
    }

    fn insert_newline(&mut self) {
        self.replace_selection_or_insert("\n");
    }

    fn backspace(&mut self) {
        if let Some((start, end)) = self.selection_range() {
            self.replace_range(start, end, "");
            return;
        }
        if self.cursor_col > 0 {
            let start = EditorPos::new(self.cursor_line, self.cursor_col - 1);
            let end = self.cursor_pos();
            self.replace_range(start, end, "");
        } else if self.cursor_line > 0 {
            let prev_len = self.lines[self.cursor_line - 1].chars().count();
            let start = EditorPos::new(self.cursor_line - 1, prev_len);
            let end = self.cursor_pos();
            self.replace_range(start, end, "");
        }
    }

    fn delete_forward(&mut self) {
        if let Some((start, end)) = self.selection_range() {
            self.replace_range(start, end, "");
            return;
        }
        let line_char_len = self.lines[self.cursor_line].chars().count();
        if self.cursor_col < line_char_len {
            let start = self.cursor_pos();
            let end = EditorPos::new(self.cursor_line, self.cursor_col + 1);
            self.replace_range(start, end, "");
        } else if self.cursor_line + 1 < self.lines.len() {
            let start = self.cursor_pos();
            let end = EditorPos::new(self.cursor_line + 1, 0);
            self.replace_range(start, end, "");
        }
    }

    fn move_cursor_with_shift(&mut self, shift: bool, compute_next: impl FnOnce(&Self) -> EditorPos) {
        if shift {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.cursor_pos());
            }
        } else {
            self.selection_anchor = None;
        }
        self.dragging_selection = false;
        let next = compute_next(self);
        let clamped = self.clamp_pos(next.line, next.col);
        self.cursor_line = clamped.line;
        self.cursor_col = clamped.col;
        if self.selection_anchor == Some(self.cursor_pos()) {
            self.selection_anchor = None;
        }
        let rows = self.visible_rows();
        self.ensure_cursor_visible(rows);
    }

    fn recompute_find_matches(&mut self, jump_to_first: bool) {
        self.find_matches.clear();
        self.find_active_idx = None;
        if self.find_query.is_empty() {
            return;
        }
        let needle = self.find_query.to_lowercase();
        let needle_chars = needle.chars().count();
        for (line_idx, line) in self.lines.iter().enumerate() {
            let lower = line.to_lowercase();
            let mut search_start = 0usize;
            while let Some(rel) = lower[search_start..].find(&needle) {
                let byte_pos = search_start + rel;
                let start_col = lower[..byte_pos].chars().count();
                self.find_matches.push(FindMatch {
                    line: line_idx,
                    start_col,
                    end_col: start_col + needle_chars,
                });
                let step = lower[byte_pos..]
                    .chars()
                    .next()
                    .map(|c| c.len_utf8())
                    .unwrap_or(1);
                search_start = byte_pos + step;
            }
        }
        if jump_to_first && !self.find_matches.is_empty() {
            let idx = self
                .find_matches
                .iter()
                .position(|m| {
                    m.line > self.cursor_line
                        || (m.line == self.cursor_line && m.start_col >= self.cursor_col)
                })
                .unwrap_or(0);
            self.jump_to_match(idx);
        }
    }

    fn jump_to_match(&mut self, idx: usize) {
        if let Some(m) = self.find_matches.get(idx).copied() {
            self.find_active_idx = Some(idx);
            let clamped = self.clamp_pos(m.line, m.start_col);
            self.cursor_line = clamped.line;
            self.cursor_col = clamped.col;
            self.selection_anchor = None;
            let rows = self.visible_rows();
            self.ensure_cursor_visible(rows);
        }
    }

    fn step_find_match(&mut self, backwards: bool) {
        if self.find_matches.is_empty() {
            self.recompute_find_matches(true);
            return;
        }
        let len = self.find_matches.len();
        let next = match self.find_active_idx {
            Some(curr) if backwards => (curr + len - 1) % len,
            Some(curr) => (curr + 1) % len,
            None => 0,
        };
        self.jump_to_match(next);
    }

    pub fn goto_line_1based(&mut self, one_based: usize) {
        let target = one_based
            .saturating_sub(1)
            .min(self.lines.len().saturating_sub(1));
        self.cursor_line = target;
        self.cursor_col = 0;
        self.selection_anchor = None;
        let rows = self.visible_rows();
        self.ensure_cursor_visible(rows);
        self.status_message = Some(format!("已跳转到第 {} 行", target + 1));
    }

    pub fn handle_key(
        &mut self,
        key: &str,
        ctrl: bool,
        alt: bool,
        shift: bool,
    ) -> EditorKeyOutcome {
        let lower = key.to_ascii_lowercase();

        // Global editor shortcuts (work from any overlay mode)
        if ctrl && !alt {
            match lower.as_str() {
                "s" => {
                    match self.save() {
                        Ok(()) => return EditorKeyOutcome::Saved,
                        Err(err) => {
                            self.status_message = Some(format!("保存失败: {err}"));
                            return EditorKeyOutcome::Consumed;
                        }
                    }
                }
                "f" => {
                    self.overlay_mode = EditorOverlayMode::Find;
                    self.ime_preedit = None;
                    self.recompute_find_matches(false);
                    return EditorKeyOutcome::Consumed;
                }
                "g" => {
                    self.overlay_mode = EditorOverlayMode::GoToLine;
                    self.goto_input.clear();
                    self.ime_preedit = None;
                    return EditorKeyOutcome::Consumed;
                }
                "w" => {
                    return EditorKeyOutcome::Closed;
                }
                "a" if self.overlay_mode == EditorOverlayMode::Normal => {
                    self.select_all();
                    return EditorKeyOutcome::Consumed;
                }
                "z" if self.overlay_mode == EditorOverlayMode::Normal => {
                    if shift {
                        self.redo();
                    } else {
                        self.undo();
                    }
                    return EditorKeyOutcome::Consumed;
                }
                "y" if self.overlay_mode == EditorOverlayMode::Normal => {
                    self.redo();
                    return EditorKeyOutcome::Consumed;
                }
                _ => {}
            }
        }

        if lower == "f3" {
            self.step_find_match(shift);
            return EditorKeyOutcome::Consumed;
        }

        match self.overlay_mode {
            EditorOverlayMode::Find => match lower.as_str() {
                "escape" => {
                    self.overlay_mode = EditorOverlayMode::Normal;
                    self.ime_preedit = None;
                    EditorKeyOutcome::Consumed
                }
                "enter" => {
                    self.step_find_match(shift);
                    EditorKeyOutcome::Consumed
                }
                "backspace" => {
                    if ctrl {
                        self.find_query.clear();
                    } else {
                        self.find_query.pop();
                    }
                    self.recompute_find_matches(true);
                    EditorKeyOutcome::Consumed
                }
                "u" if ctrl && !alt => {
                    self.find_query.clear();
                    self.recompute_find_matches(false);
                    EditorKeyOutcome::Consumed
                }
                _ if !ctrl && !alt => EditorKeyOutcome::PassToIme,
                _ => EditorKeyOutcome::Consumed,
            },
            EditorOverlayMode::GoToLine => match lower.as_str() {
                "escape" => {
                    self.overlay_mode = EditorOverlayMode::Normal;
                    self.ime_preedit = None;
                    EditorKeyOutcome::Consumed
                }
                "enter" => {
                    if let Ok(line_num) = self.goto_input.trim().parse::<usize>() {
                        self.goto_line_1based(line_num.max(1));
                    }
                    self.overlay_mode = EditorOverlayMode::Normal;
                    self.ime_preedit = None;
                    EditorKeyOutcome::Consumed
                }
                "backspace" => {
                    self.goto_input.pop();
                    EditorKeyOutcome::Consumed
                }
                _ if !ctrl && !alt => EditorKeyOutcome::PassToIme,
                _ => EditorKeyOutcome::Consumed,
            },
            EditorOverlayMode::Normal => match lower.as_str() {
                "escape" => {
                    if self.selection_range().is_some() {
                        self.clear_selection();
                        EditorKeyOutcome::Consumed
                    } else {
                        EditorKeyOutcome::Closed
                    }
                }
                "enter" => {
                    self.insert_newline();
                    EditorKeyOutcome::Consumed
                }
                "backspace" => {
                    self.backspace();
                    EditorKeyOutcome::Consumed
                }
                "delete" => {
                    self.delete_forward();
                    EditorKeyOutcome::Consumed
                }
                "tab" => {
                    self.replace_selection_or_insert("    ");
                    EditorKeyOutcome::Consumed
                }
                "up" | "arrowup" => {
                    self.move_cursor_with_shift(shift, |ed| {
                        let next_line = ed.cursor_line.saturating_sub(1);
                        let max_col = ed.lines[next_line].chars().count();
                        EditorPos::new(next_line, ed.cursor_col.min(max_col))
                    });
                    EditorKeyOutcome::Consumed
                }
                "down" | "arrowdown" => {
                    self.move_cursor_with_shift(shift, |ed| {
                        let next_line = (ed.cursor_line + 1).min(ed.lines.len().saturating_sub(1));
                        let max_col = ed.lines[next_line].chars().count();
                        EditorPos::new(next_line, ed.cursor_col.min(max_col))
                    });
                    EditorKeyOutcome::Consumed
                }
                "left" | "arrowleft" => {
                    if !shift && let Some((start, _)) = self.selection_range() {
                        self.set_cursor(start.line, start.col);
                        return EditorKeyOutcome::Consumed;
                    }
                    self.move_cursor_with_shift(shift, |ed| {
                        if ed.cursor_col > 0 {
                            EditorPos::new(ed.cursor_line, ed.cursor_col - 1)
                        } else if ed.cursor_line > 0 {
                            let prev = ed.cursor_line - 1;
                            EditorPos::new(prev, ed.lines[prev].chars().count())
                        } else {
                            ed.cursor_pos()
                        }
                    });
                    EditorKeyOutcome::Consumed
                }
                "right" | "arrowright" => {
                    if !shift && let Some((_, end)) = self.selection_range() {
                        self.set_cursor(end.line, end.col);
                        return EditorKeyOutcome::Consumed;
                    }
                    self.move_cursor_with_shift(shift, |ed| {
                        let max_col = ed.lines[ed.cursor_line].chars().count();
                        if ed.cursor_col < max_col {
                            EditorPos::new(ed.cursor_line, ed.cursor_col + 1)
                        } else if ed.cursor_line + 1 < ed.lines.len() {
                            EditorPos::new(ed.cursor_line + 1, 0)
                        } else {
                            ed.cursor_pos()
                        }
                    });
                    EditorKeyOutcome::Consumed
                }
                "home" => {
                    self.move_cursor_with_shift(shift, |ed| {
                        if ctrl {
                            EditorPos::new(0, 0)
                        } else {
                            EditorPos::new(ed.cursor_line, 0)
                        }
                    });
                    EditorKeyOutcome::Consumed
                }
                "end" => {
                    self.move_cursor_with_shift(shift, |ed| {
                        if ctrl {
                            let last = ed.lines.len().saturating_sub(1);
                            EditorPos::new(last, ed.lines[last].chars().count())
                        } else {
                            EditorPos::new(ed.cursor_line, ed.lines[ed.cursor_line].chars().count())
                        }
                    });
                    EditorKeyOutcome::Consumed
                }
                "pageup" => {
                    let step = self.visible_rows().saturating_sub(2).max(10);
                    self.move_cursor_with_shift(shift, |ed| {
                        let next_line = ed.cursor_line.saturating_sub(step);
                        let max_col = ed.lines[next_line].chars().count();
                        EditorPos::new(next_line, ed.cursor_col.min(max_col))
                    });
                    EditorKeyOutcome::Consumed
                }
                "pagedown" => {
                    let step = self.visible_rows().saturating_sub(2).max(10);
                    self.move_cursor_with_shift(shift, |ed| {
                        let next_line =
                            (ed.cursor_line + step).min(ed.lines.len().saturating_sub(1));
                        let max_col = ed.lines[next_line].chars().count();
                        EditorPos::new(next_line, ed.cursor_col.min(max_col))
                    });
                    EditorKeyOutcome::Consumed
                }
                _ if !ctrl && !alt => EditorKeyOutcome::PassToIme,
                _ => EditorKeyOutcome::Consumed,
            },
        }
    }
}

fn word_bounds_at(line: &str, col: usize) -> (usize, usize) {
    #[derive(PartialEq, Eq)]
    enum CharClass {
        Word,
        Space,
        Punct,
    }
    let classify = |c: char| {
        if c.is_alphanumeric() || c == '_' {
            CharClass::Word
        } else if c.is_whitespace() {
            CharClass::Space
        } else {
            CharClass::Punct
        }
    };
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return (0, 0);
    }
    let idx = col.min(chars.len().saturating_sub(1));
    let target = classify(chars[idx]);
    let mut start = idx;
    while start > 0 && classify(chars[start - 1]) == target {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < chars.len() && classify(chars[end]) == target {
        end += 1;
    }
    (start, end)
}

fn char_display_width(ch: char) -> usize {
    if ch.is_ascii() {
        1
    } else if matches!(
        ch as u32,
        0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
    ) {
        2
    } else {
        1
    }
}

fn token_color(kind: TokenKind) -> Hsla {
    match kind {
        TokenKind::Plain => Theme::text_primary(),
        TokenKind::Keyword => rgb(0xbb9af7).into(),
        TokenKind::Type => rgb(0x2ac3de).into(),
        TokenKind::String => rgb(0x9ece6a).into(),
        TokenKind::Number => rgb(0xff9e64).into(),
        TokenKind::Comment => rgb(0x565f89).into(),
        TokenKind::Function => rgb(0x7aa2f7).into(),
        TokenKind::Operator => rgb(0x89ddff).into(),
    }
}

fn line_selection_byte_range(
    line_idx: usize,
    line_text: &str,
    sel: Option<(EditorPos, EditorPos)>,
) -> Option<(usize, usize, bool)> {
    let (start, end) = sel?;
    if line_idx < start.line || line_idx > end.line {
        return None;
    }
    let start_b = if line_idx == start.line {
        char_to_byte_idx(line_text, start.col)
    } else {
        0
    };
    let (end_b, includes_newline) = if line_idx == end.line {
        (char_to_byte_idx(line_text, end.col), false)
    } else {
        (line_text.len(), true)
    };
    Some((start_b, end_b, includes_newline))
}

fn render_highlighted_line_with_overlays(
    lang: CodeLanguage,
    line_text: &str,
    sel_bytes: Option<(usize, usize, bool)>,
    cursor_byte: Option<usize>,
    preedit: &str,
    cursor_visible: bool,
) -> gpui::Div {
    let spans = highlight_line(lang, line_text);
    let mut row_el = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_1()
        .min_w_0()
        .whitespace_nowrap();

    let sel_bg = rgba(0x3b82_f655);
    let mut cursor_emitted = false;

    let emit_cursor = |el: gpui::Div| -> gpui::Div {
        let mut next = el;
        if !preedit.is_empty() {
            next = next.child(
                div()
                    .bg(Theme::bg_card_active())
                    .text_color(Theme::text_primary())
                    .child(preedit.to_string()),
            );
        }
        if cursor_visible {
            next = next.child(div().w(px(2.0)).h(px(16.0)).bg(Theme::accent_blue()));
        }
        next
    };

    if spans.is_empty() {
        if cursor_byte == Some(0) {
            row_el = emit_cursor(row_el);
            cursor_emitted = true;
        }
        if let Some((_, _, true)) = sel_bytes {
            row_el = row_el.child(div().w(px(8.0)).h(px(18.0)).bg(sel_bg));
        } else if !cursor_emitted {
            row_el = row_el.child(" ");
        }
        return row_el;
    }

    for span in spans {
        let mut cuts = [0usize; 4];
        let mut n = 0usize;
        cuts[n] = span.range.start;
        n += 1;
        if let Some((sb, eb, _)) = sel_bytes {
            if sb > span.range.start && sb < span.range.end {
                cuts[n] = sb;
                n += 1;
            }
            if eb > span.range.start && eb < span.range.end {
                cuts[n] = eb;
                n += 1;
            }
        }
        if let Some(cb) = cursor_byte
            && cb > span.range.start
            && cb < span.range.end
        {
            cuts[n] = cb;
            n += 1;
        }
        let mut pts = Vec::with_capacity(n + 1);
        pts.extend_from_slice(&cuts[..n]);
        pts.push(span.range.end);
        pts.sort_unstable();
        pts.dedup();

        let color = token_color(span.kind);
        for seg_window in pts.windows(2) {
            let s = seg_window[0];
            let e = seg_window[1];
            if cursor_byte == Some(s) && !cursor_emitted {
                row_el = emit_cursor(row_el);
                cursor_emitted = true;
            }
            if s < e {
                let selected = sel_bytes.is_some_and(|(sb, eb, _)| s >= sb && e <= eb);
                let mut piece = div().text_color(color).child(line_text[s..e].to_string());
                if selected {
                    piece = piece.bg(sel_bg);
                }
                row_el = row_el.child(piece);
            }
        }
    }

    if let Some(cb) = cursor_byte
        && !cursor_emitted
        && cb >= line_text.len()
    {
        row_el = emit_cursor(row_el);
    }
    if let Some((_, _, true)) = sel_bytes {
        row_el = row_el.child(div().w(px(8.0)).h(px(18.0)).bg(sel_bg));
    }

    row_el
}

pub fn render_code_editor_modal(
    editor: &CodeEditorState,
    font_family: &SharedString,
    font_size: f32,
    cursor_visible: bool,
    cx: &mut Context<WmuxApp>,
) -> impl IntoElement {
    let clamped_font_size = font_size.clamp(11.0, 24.0);
    let line_height_px = (clamped_font_size * 1.5).round().max(18.0);
    let total_lines = editor.lines().len();
    let (cursor_line, cursor_col) = editor.cursor();
    let scroll_top = editor.scroll_top();
    let visible_count = editor.visible_rows();
    let visible_end = (scroll_top + visible_count).min(total_lines);
    let lang = editor.language();
    let path_label = editor.path().to_string_lossy().into_owned();
    let preedit = editor.ime_preedit().unwrap_or("").to_string();
    let mode = editor.overlay_mode();
    let sel_range = editor.selection_range();
    let viewport_ref = editor.viewport.clone();
    let font_for_probe = font_family.clone();

    let header = div()
        .w_full()
        .px(px(14.0))
        .py(px(9.0))
        .bg(Theme::bg_titlebar())
        .border_b_1()
        .border_color(Theme::border_subtle())
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(Theme::bg_card_active())
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(Theme::accent_blue())
                        .child(lang.display_name()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(Theme::text_primary())
                        .child(path_label),
                )
                .children(editor.is_dirty().then(|| {
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(Theme::status_waiting())
                        .child("● 未保存")
                })),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .id("ed-btn-undo")
                        .px(px(7.0))
                        .py(px(3.0))
                        .rounded(px(5.0))
                        .bg(Theme::bg_card())
                        .hover(|s| s.bg(Theme::bg_card_hover()))
                        .cursor_pointer()
                        .text_xs()
                        .text_color(if editor.can_undo() {
                            Theme::text_secondary()
                        } else {
                            Theme::text_muted()
                        })
                        .child("撤销")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.editor_undo(cx);
                        })),
                )
                .child(
                    div()
                        .id("ed-btn-redo")
                        .px(px(7.0))
                        .py(px(3.0))
                        .rounded(px(5.0))
                        .bg(Theme::bg_card())
                        .hover(|s| s.bg(Theme::bg_card_hover()))
                        .cursor_pointer()
                        .text_xs()
                        .text_color(if editor.can_redo() {
                            Theme::text_secondary()
                        } else {
                            Theme::text_muted()
                        })
                        .child("重做")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.editor_redo(cx);
                        })),
                )
                .child(
                    div()
                        .id("ed-btn-find")
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(5.0))
                        .bg(if mode == EditorOverlayMode::Find {
                            Theme::bg_card_active()
                        } else {
                            Theme::bg_card()
                        })
                        .hover(|s| s.bg(Theme::bg_card_hover()))
                        .cursor_pointer()
                        .text_xs()
                        .text_color(Theme::text_secondary())
                        .child("查找 Ctrl+F")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.editor_open_find(cx);
                        })),
                )
                .child(
                    div()
                        .id("ed-btn-goto")
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(5.0))
                        .bg(if mode == EditorOverlayMode::GoToLine {
                            Theme::bg_card_active()
                        } else {
                            Theme::bg_card()
                        })
                        .hover(|s| s.bg(Theme::bg_card_hover()))
                        .cursor_pointer()
                        .text_xs()
                        .text_color(Theme::text_secondary())
                        .child("跳行 Ctrl+G")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.editor_open_goto(cx);
                        })),
                )
                .children((!editor.is_read_only()).then(|| {
                    div()
                        .id("ed-btn-save")
                        .px(px(10.0))
                        .py(px(3.0))
                        .rounded(px(5.0))
                        .bg(Theme::accent_blue())
                        .cursor_pointer()
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(Theme::bg_canvas())
                        .child("保存 Ctrl+S")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.editor_save(cx);
                        }))
                }))
                .child(
                    div()
                        .id("ed-btn-close")
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(5.0))
                        .bg(Theme::bg_card())
                        .hover(|s| s.bg(Theme::status_error()).text_color(Theme::bg_canvas()))
                        .cursor_pointer()
                        .text_xs()
                        .text_color(Theme::text_secondary())
                        .child("关闭 Esc")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_editor(window, cx);
                        })),
                ),
        );

    let overlay_bar = match mode {
        EditorOverlayMode::Find => {
            let match_info = if editor.find_query().is_empty() {
                "输入关键字后按 Enter 下一处 / Shift+Enter 上一处".to_string()
            } else if editor.find_matches().is_empty() {
                "无匹配".to_string()
            } else {
                format!(
                    "{}/{}",
                    editor.find_active_idx().map(|i| i + 1).unwrap_or(0),
                    editor.find_matches().len()
                )
            };
            let q = format!("{}{}", editor.find_query(), preedit);
            Some(
                div()
                    .w_full()
                    .px(px(14.0))
                    .py(px(6.0))
                    .bg(Theme::bg_sidebar())
                    .border_b_1()
                    .border_color(Theme::border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .text_xs()
                    .child(div().text_color(Theme::accent_blue()).child("查找:"))
                    .child(
                        div()
                            .min_w(px(220.0))
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(Theme::bg_canvas())
                            .border_1()
                            .border_color(Theme::accent_blue())
                            .flex()
                            .flex_row()
                            .items_center()
                            .text_color(Theme::text_primary())
                            .child(q)
                            .child(div().w(px(1.5)).h(px(12.0)).ml(px(1.0)).bg(Theme::accent_blue())),
                    )
                    .child(div().text_color(Theme::text_muted()).child(match_info)),
            )
        }
        EditorOverlayMode::GoToLine => {
            let g = format!("{}{}", editor.goto_input(), preedit);
            Some(
                div()
                    .w_full()
                    .px(px(14.0))
                    .py(px(6.0))
                    .bg(Theme::bg_sidebar())
                    .border_b_1()
                    .border_color(Theme::border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .text_xs()
                    .child(
                        div()
                            .text_color(Theme::accent_blue())
                            .child(format!("跳转到行 (1..{total_lines}):")),
                    )
                    .child(
                        div()
                            .min_w(px(120.0))
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(Theme::bg_canvas())
                            .border_1()
                            .border_color(Theme::accent_blue())
                            .flex()
                            .flex_row()
                            .items_center()
                            .text_color(Theme::text_primary())
                            .child(g)
                            .child(div().w(px(1.5)).h(px(12.0)).ml(px(1.0)).bg(Theme::accent_blue())),
                    )
                    .child(
                        div()
                            .text_color(Theme::text_muted())
                            .child("输入行号后按 Enter 跳转，Esc 取消"),
                    ),
            )
        }
        EditorOverlayMode::Normal => None,
    };

    let mut rows = Vec::with_capacity(visible_end.saturating_sub(scroll_top));
    for line_idx in scroll_top..visible_end {
        let line_text = &editor.lines()[line_idx];
        let is_cursor_line = line_idx == cursor_line;
        let has_match = editor
            .find_matches()
            .binary_search_by_key(&line_idx, |m| m.line)
            .is_ok();
        let sel_bytes = line_selection_byte_range(line_idx, line_text, sel_range);
        let cursor_byte = if is_cursor_line && mode == EditorOverlayMode::Normal {
            Some(char_to_byte_idx(line_text, cursor_col))
        } else {
            None
        };

        let content_el = render_highlighted_line_with_overlays(
            lang,
            line_text,
            sel_bytes,
            cursor_byte,
            &preedit,
            cursor_visible,
        );

        let row_bg = if is_cursor_line {
            rgba(0x2834_5766)
        } else if has_match {
            rgba(0xe0af_6828)
        } else {
            rgba(0x0000_0000)
        };

        rows.push(
            div()
                .id(SharedString::from(format!("ed-line-{line_idx}")))
                .w_full()
                .h(px(line_height_px))
                .px(px(10.0))
                .bg(row_bg)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .cursor_text()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        let win_x: f32 = ev.position.x.into();
                        this.editor_mouse_down_line(
                            line_idx,
                            win_x,
                            ev.modifiers.shift,
                            ev.click_count,
                            cx,
                        );
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                    if ev.pressed_button == Some(MouseButton::Left) {
                        let win_x: f32 = ev.position.x.into();
                        let win_y: f32 = ev.position.y.into();
                        this.editor_mouse_drag_point(win_x, win_y, cx);
                    } else {
                        this.editor_mouse_up(cx);
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseUpEvent, _, cx| {
                        this.editor_mouse_up(cx);
                    }),
                )
                .child(
                    div()
                        .w(px(44.0))
                        .flex_shrink_0()
                        .text_right()
                        .text_xs()
                        .text_color(if is_cursor_line {
                            Theme::accent_blue()
                        } else {
                            Theme::text_muted()
                        })
                        .child(format!("{}", line_idx + 1)),
                )
                .child(content_el),
        );
    }

    // Visual proportional scrollbar indicator for large files
    let scrollbar_el = (total_lines > visible_count).then(|| {
        let ratio = (visible_count as f32 / total_lines.max(1) as f32).clamp(0.06, 1.0);
        let top_frac =
            (scroll_top as f32 / total_lines.saturating_sub(visible_count).max(1) as f32).clamp(0.0, 1.0);
        let top_pct = top_frac * (1.0 - ratio);
        div()
            .absolute()
            .right(px(3.0))
            .top(px(6.0))
            .bottom(px(6.0))
            .w(px(5.0))
            .rounded(px(3.0))
            .bg(rgba(0x1f24_3588))
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(gpui::relative(top_pct))
                    .h(gpui::relative(ratio))
                    .rounded(px(3.0))
                    .bg(Theme::border_focus()),
            )
    });

    let status_text = editor
        .status_message()
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            "Ctrl+S 保存 · Ctrl+Z/Y 撤销重做 · Ctrl+A/C/X/V 选区剪贴板 · Ctrl+F 查找 · Esc 关闭"
                .to_string()
        });

    let sel_info = editor
        .selected_char_count()
        .map(|n| format!("  |  已选 {n} 字"))
        .unwrap_or_default();

    let footer = div()
        .w_full()
        .px(px(14.0))
        .py(px(6.0))
        .bg(Theme::bg_titlebar())
        .border_t_1()
        .border_color(Theme::border_subtle())
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .text_xs()
        .text_color(Theme::text_muted())
        .child(status_text)
        .child(format!(
            "Ln {}, Col {}{}  |  {} 行  |  {}",
            cursor_line + 1,
            cursor_col + 1,
            sel_info,
            total_lines,
            if editor.use_crlf { "CRLF" } else { "LF" }
        ));

    // Zero-cost layout & font-advance observer to keep exact viewport bounds, visible_rows, and glyph width
    let bounds_probe = canvas(
        move |bounds: Bounds<Pixels>, window, _| {
            let left_x: f32 = bounds.origin.x.into();
            let top_y: f32 = bounds.origin.y.into();
            let height_px: f32 = bounds.size.height.into();
            let rows = ((height_px - 12.0).max(line_height_px) / line_height_px).floor() as usize;
            let font_id = window
                .text_system()
                .resolve_font(&gpui::font(font_for_probe.clone()));
            let measured = window
                .text_system()
                .advance(font_id, px(clamped_font_size), 'M')
                .ok()
                .map(|s| f32::from(s.width))
                .filter(|&w| w > 2.0)
                .unwrap_or(clamped_font_size * 0.6);
            let mut m = viewport_ref.borrow_mut();
            m.body_left_x = left_x;
            m.body_top_y = top_y;
            m.body_bottom_y = top_y + height_px;
            m.visible_rows = rows.clamp(6, 200);
            m.line_height_px = line_height_px;
            m.char_advance_px = measured;
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0();

    div()
        .id("code-editor-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(Theme::overlay_backdrop())
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_scroll_wheel(|_: &ScrollWheelEvent, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
            if ev.pressed_button == Some(MouseButton::Left) {
                let win_x: f32 = ev.position.x.into();
                let win_y: f32 = ev.position.y.into();
                this.editor_mouse_drag_point(win_x, win_y, cx);
            } else {
                this.editor_mouse_up(cx);
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, _: &MouseUpEvent, _, cx| {
                this.editor_mouse_up(cx);
            }),
        )
        .child(
            div()
                .id("code-editor-panel")
                .w(gpui::relative(0.9))
                .h(gpui::relative(0.88))
                .rounded(px(10.0))
                .bg(Theme::bg_canvas())
                .border_1()
                .border_color(Theme::border_focus())
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(header)
                .children(overlay_bar)
                .child(
                    div()
                        .id("code-editor-body")
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .py(px(6.0))
                        .overflow_hidden()
                        .font_family(font_family.clone())
                        .text_size(px(clamped_font_size))
                        .cursor_text()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                                let win_x: f32 = ev.position.x.into();
                                let win_y: f32 = ev.position.y.into();
                                this.editor_mouse_down_point(
                                    win_x,
                                    win_y,
                                    ev.modifiers.shift,
                                    ev.click_count,
                                    cx,
                                );
                                cx.stop_propagation();
                            }),
                        )
                        .on_scroll_wheel(cx.listener(move |this, ev: &ScrollWheelEvent, _, cx| {
                            let lines = match ev.delta {
                                ScrollDelta::Lines(pt) => (-pt.y * 3.0).round() as i32,
                                ScrollDelta::Pixels(pt) => {
                                    (-f32::from(pt.y) / line_height_px).round() as i32
                                }
                            };
                            if lines != 0 {
                                this.editor_scroll(lines, cx);
                            }
                            cx.stop_propagation();
                        }))
                        .child(bounds_probe)
                        .children(rows)
                        .children(scrollbar_el),
                )
                .child(footer),
        )
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(s.len())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeLanguage {
    Rust,
    JavaScript,
    Python,
    Go,
    CStyle,
    Json,
    Toml,
    Yaml,
    Shell,
    Sql,
    Markdown,
    Markup,
    PlainText,
}

impl CodeLanguage {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::JavaScript => "JS/TS",
            Self::Python => "Python",
            Self::Go => "Go",
            Self::CStyle => "C/C++/Java",
            Self::Json => "JSON",
            Self::Toml => "TOML",
            Self::Yaml => "YAML",
            Self::Shell => "Shell/PS1",
            Self::Sql => "SQL",
            Self::Markdown => "Markdown",
            Self::Markup => "HTML/CSS",
            Self::PlainText => "Text",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Plain,
    Keyword,
    Type,
    String,
    Number,
    Comment,
    Function,
    Operator,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightSpan {
    pub range: Range<usize>,
    pub kind: TokenKind,
}

pub fn detect_language(path: &Path) -> CodeLanguage {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("rs") => CodeLanguage::Rust,
        Some("js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs") => CodeLanguage::JavaScript,
        Some("py" | "pyi") => CodeLanguage::Python,
        Some("go") => CodeLanguage::Go,
        Some("c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "java" | "kt" | "cs") => {
            CodeLanguage::CStyle
        }
        Some("json" | "jsonc") => CodeLanguage::Json,
        Some("toml") => CodeLanguage::Toml,
        Some("yml" | "yaml") => CodeLanguage::Yaml,
        Some("sh" | "bash" | "zsh" | "ps1" | "psm1" | "psd1" | "cmd" | "bat") => {
            CodeLanguage::Shell
        }
        Some("sql") => CodeLanguage::Sql,
        Some("md" | "markdown") => CodeLanguage::Markdown,
        Some("html" | "htm" | "xml" | "svg" | "css" | "scss" | "less") => CodeLanguage::Markup,
        _ => {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase());
            match name.as_deref() {
                Some("dockerfile" | "makefile" | ".bashrc" | ".zshrc" | ".profile") => {
                    CodeLanguage::Shell
                }
                _ => CodeLanguage::PlainText,
            }
        }
    }
}

pub fn highlight_line(lang: CodeLanguage, line: &str) -> Vec<HighlightSpan> {
    if line.is_empty() {
        return Vec::new();
    }
    if lang == CodeLanguage::PlainText || line.len() > MAX_HIGHLIGHT_LINE_BYTES {
        return vec![HighlightSpan {
            range: 0..line.len(),
            kind: TokenKind::Plain,
        }];
    }
    if lang == CodeLanguage::Markdown {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            return vec![HighlightSpan {
                range: 0..line.len(),
                kind: TokenKind::Keyword,
            }];
        }
        if trimmed.starts_with("```") {
            return vec![HighlightSpan {
                range: 0..line.len(),
                kind: TokenKind::Comment,
            }];
        }
    }

    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut spans: Vec<HighlightSpan> = Vec::new();

    while i < len {
        // HTML comments `<!-- ... -->`
        if lang == CodeLanguage::Markup
            && i + 3 < len
            && &bytes[i..i + 4] == b"<!--"
        {
            let start = i;
            i += 4;
            while i + 2 < len && &bytes[i..i + 3] != b"-->" {
                i += 1;
            }
            if i + 2 < len {
                i += 3;
            } else {
                i = len;
            }
            push_span(&mut spans, start..i, TokenKind::Comment);
            continue;
        }

        // PowerShell block comments `<# ... #>`
        if lang == CodeLanguage::Shell && i + 1 < len && bytes[i] == b'<' && bytes[i + 1] == b'#' {
            let start = i;
            i += 2;
            while i + 1 < len && !(bytes[i] == b'#' && bytes[i + 1] == b'>') {
                i += 1;
            }
            if i + 1 < len {
                i += 2;
            } else {
                i = len;
            }
            push_span(&mut spans, start..i, TokenKind::Comment);
            continue;
        }

        // Line comments
        if has_slash_comment(lang) && i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            push_span(&mut spans, i..len, TokenKind::Comment);
            break;
        }
        if has_hash_comment(lang) && bytes[i] == b'#' {
            push_span(&mut spans, i..len, TokenKind::Comment);
            break;
        }
        if lang == CodeLanguage::Sql && i + 1 < len && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            push_span(&mut spans, i..len, TokenKind::Comment);
            break;
        }

        // Block comment on single line `/* ... */`
        if (has_slash_comment(lang) || matches!(lang, CodeLanguage::Sql | CodeLanguage::Markup))
            && i + 1 < len
            && bytes[i] == b'/'
            && bytes[i + 1] == b'*'
        {
            let start = i;
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 < len {
                i += 2;
            } else {
                i = len;
            }
            push_span(&mut spans, start..i, TokenKind::Comment);
            continue;
        }

        // HTML/XML tag names `<tag` or `</tag`
        if lang == CodeLanguage::Markup && bytes[i] == b'<' {
            let start = i;
            i += 1;
            if i < len && bytes[i] == b'/' {
                i += 1;
            }
            let tag_start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_') {
                i += 1;
            }
            if i > tag_start {
                push_span(&mut spans, start..tag_start, TokenKind::Operator);
                push_span(&mut spans, tag_start..i, TokenKind::Keyword);
                continue;
            }
            push_span(&mut spans, start..i, TokenKind::Operator);
            continue;
        }

        // CSS at-rules (`@media`, `@import`, `@keyframes`)
        if lang == CodeLanguage::Markup && bytes[i] == b'@' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
                i += 1;
            }
            push_span(&mut spans, start..i, TokenKind::Keyword);
            continue;
        }

        // CSS hex colors (`#fff`, `#7aa2f7`)
        if lang == CodeLanguage::Markup && bytes[i] == b'#' {
            let start = i;
            i += 1;
            while i < len && bytes[i].is_ascii_hexdigit() {
                i += 1;
            }
            if i > start + 1 {
                push_span(&mut spans, start..i, TokenKind::Number);
                continue;
            }
            push_span(&mut spans, start..i, TokenKind::Operator);
            continue;
        }

        // Shell / PowerShell variables (`$HOME`, `$env:PATH`, `${var}`)
        if lang == CodeLanguage::Shell && bytes[i] == b'$' {
            let start = i;
            i += 1;
            if i < len && bytes[i] == b'{' {
                i += 1;
                while i < len && bytes[i] != b'}' {
                    i += 1;
                }
                if i < len {
                    i += 1;
                }
            } else {
                while i < len
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b':')
                {
                    i += 1;
                }
            }
            push_span(&mut spans, start..i, TokenKind::Type);
            continue;
        }

        // String literals (`"`, `'`, `` ` ``)
        let quote = bytes[i];
        if quote == b'"'
            || (quote == b'\'' && lang != CodeLanguage::Rust && lang != CodeLanguage::Json)
            || (quote == b'`'
                && matches!(
                    lang,
                    CodeLanguage::JavaScript | CodeLanguage::Go | CodeLanguage::Markdown
                ))
        {
            let start = i;
            i += 1;
            let backslash_escapes = !(lang == CodeLanguage::Shell && quote == b'\'');
            while i < len {
                if backslash_escapes && bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            push_span(&mut spans, start..i, TokenKind::String);
            continue;
        }

        // Numbers
        if bytes[i].is_ascii_digit() {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_')
            {
                i += 1;
            }
            push_span(&mut spans, start..i, TokenKind::Number);
            continue;
        }

        // Identifiers / keywords / types / function calls / YAML keys / PowerShell cmdlets
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            let allow_hyphen = matches!(
                lang,
                CodeLanguage::Yaml | CodeLanguage::Shell | CodeLanguage::Markup
            );
            while i < len
                && (bytes[i].is_ascii_alphanumeric()
                    || bytes[i] == b'_'
                    || (allow_hyphen && bytes[i] == b'-'))
            {
                i += 1;
            }
            let word = &line[start..i];
            let next_non_ws = line[i..].bytes().find(|b| !b.is_ascii_whitespace());
            let kind = if is_keyword(lang, word) {
                TokenKind::Keyword
            } else if (matches!(lang, CodeLanguage::Yaml | CodeLanguage::Markup)
                && next_non_ws == Some(b':'))
                || (lang == CodeLanguage::Shell && is_powershell_cmdlet(word))
            {
                TokenKind::Function
            } else if is_type(lang, word) {
                TokenKind::Type
            } else if next_non_ws == Some(b'(') {
                TokenKind::Function
            } else {
                TokenKind::Plain
            };
            push_span(&mut spans, start..i, kind);
            continue;
        }

        // Operators / punctuation
        if matches!(
            bytes[i],
            b'=' | b'+' | b'-' | b'*' | b'/' | b'%' | b'!' | b'<' | b'>' | b'&' | b'|' | b'^'
                | b':' | b';'
        ) {
            push_span(&mut spans, i..i + 1, TokenKind::Operator);
            i += 1;
            continue;
        }

        // Advance one UTF-8 char
        let ch_len = line[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        push_span(&mut spans, i..i + ch_len, TokenKind::Plain);
        i += ch_len;
    }

    spans
}

fn is_powershell_cmdlet(word: &str) -> bool {
    let Some((verb, noun)) = word.split_once('-') else {
        return false;
    };
    !noun.is_empty()
        && matches!(
            verb.to_ascii_lowercase().as_str(),
            "get"
                | "set"
                | "new"
                | "remove"
                | "add"
                | "clear"
                | "write"
                | "read"
                | "invoke"
                | "test"
                | "join"
                | "split"
                | "copy"
                | "move"
                | "select"
                | "where"
                | "foreach"
                | "start"
                | "stop"
                | "expand"
                | "compress"
                | "import"
                | "export"
                | "convertfrom"
                | "convertto"
        )
}

fn push_span(spans: &mut Vec<HighlightSpan>, range: Range<usize>, kind: TokenKind) {
    if range.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.kind == kind
        && last.range.end == range.start
    {
        last.range.end = range.end;
    } else {
        spans.push(HighlightSpan { range, kind });
    }
}

fn has_slash_comment(lang: CodeLanguage) -> bool {
    matches!(
        lang,
        CodeLanguage::Rust
            | CodeLanguage::JavaScript
            | CodeLanguage::Go
            | CodeLanguage::CStyle
            | CodeLanguage::Json
    )
}

fn has_hash_comment(lang: CodeLanguage) -> bool {
    matches!(
        lang,
        CodeLanguage::Python | CodeLanguage::Toml | CodeLanguage::Yaml | CodeLanguage::Shell
    )
}

fn is_keyword(lang: CodeLanguage, word: &str) -> bool {
    match lang {
        CodeLanguage::Rust => matches!(
            word,
            "fn" | "let"
                | "mut"
                | "pub"
                | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "for"
                | "in"
                | "while"
                | "loop"
                | "if"
                | "else"
                | "match"
                | "return"
                | "use"
                | "mod"
                | "crate"
                | "self"
                | "Self"
                | "super"
                | "async"
                | "await"
                | "const"
                | "static"
                | "type"
                | "where"
                | "ref"
                | "move"
                | "unsafe"
                | "true"
                | "false"
                | "as"
                | "break"
                | "continue"
        ),
        CodeLanguage::JavaScript => matches!(
            word,
            "function"
                | "const"
                | "let"
                | "var"
                | "return"
                | "if"
                | "else"
                | "for"
                | "while"
                | "switch"
                | "case"
                | "break"
                | "continue"
                | "import"
                | "export"
                | "from"
                | "default"
                | "class"
                | "extends"
                | "new"
                | "async"
                | "await"
                | "try"
                | "catch"
                | "finally"
                | "throw"
                | "interface"
                | "type"
                | "true"
                | "false"
                | "null"
                | "undefined"
        ),
        CodeLanguage::Python => matches!(
            word,
            "def"
                | "class"
                | "return"
                | "if"
                | "elif"
                | "else"
                | "for"
                | "in"
                | "while"
                | "import"
                | "from"
                | "as"
                | "with"
                | "try"
                | "except"
                | "finally"
                | "raise"
                | "pass"
                | "break"
                | "continue"
                | "async"
                | "await"
                | "lambda"
                | "yield"
                | "and"
                | "or"
                | "not"
                | "is"
                | "True"
                | "False"
                | "None"
        ),
        CodeLanguage::Go => matches!(
            word,
            "func"
                | "package"
                | "import"
                | "var"
                | "const"
                | "type"
                | "struct"
                | "interface"
                | "if"
                | "else"
                | "for"
                | "range"
                | "return"
                | "switch"
                | "case"
                | "default"
                | "defer"
                | "go"
                | "chan"
                | "select"
                | "true"
                | "false"
                | "nil"
        ),
        CodeLanguage::CStyle => matches!(
            word,
            "if" | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "return"
                | "class"
                | "struct"
                | "enum"
                | "public"
                | "private"
                | "protected"
                | "static"
                | "const"
                | "void"
                | "new"
                | "try"
                | "catch"
                | "import"
                | "package"
                | "include"
                | "true"
                | "false"
                | "null"
                | "nullptr"
        ),
        CodeLanguage::Json | CodeLanguage::Toml => {
            matches!(word, "true" | "false" | "null")
        }
        CodeLanguage::Yaml => matches!(
            word.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "yes" | "no" | "on" | "off"
        ),
        CodeLanguage::Shell => matches!(
            word.to_ascii_lowercase().as_str(),
            "if" | "then"
                | "else"
                | "elseif"
                | "elif"
                | "fi"
                | "for"
                | "foreach"
                | "in"
                | "do"
                | "done"
                | "while"
                | "until"
                | "switch"
                | "case"
                | "esac"
                | "function"
                | "filter"
                | "param"
                | "begin"
                | "process"
                | "end"
                | "try"
                | "catch"
                | "finally"
                | "throw"
                | "trap"
                | "using"
                | "class"
                | "export"
                | "local"
                | "readonly"
                | "declare"
                | "source"
                | "unset"
                | "shift"
                | "set"
                | "return"
                | "break"
                | "continue"
                | "exit"
                | "echo"
        ),
        CodeLanguage::Sql => matches!(
            word.to_ascii_uppercase().as_str(),
            "SELECT"
                | "DISTINCT"
                | "FROM"
                | "WHERE"
                | "INSERT"
                | "INTO"
                | "VALUES"
                | "UPDATE"
                | "SET"
                | "DELETE"
                | "CREATE"
                | "ALTER"
                | "DROP"
                | "TABLE"
                | "INDEX"
                | "VIEW"
                | "PRIMARY"
                | "FOREIGN"
                | "KEY"
                | "REFERENCES"
                | "DEFAULT"
                | "JOIN"
                | "LEFT"
                | "RIGHT"
                | "INNER"
                | "OUTER"
                | "FULL"
                | "CROSS"
                | "ON"
                | "ORDER"
                | "BY"
                | "GROUP"
                | "HAVING"
                | "LIMIT"
                | "OFFSET"
                | "ASC"
                | "DESC"
                | "UNION"
                | "ALL"
                | "WITH"
                | "RETURNING"
                | "CASE"
                | "WHEN"
                | "THEN"
                | "ELSE"
                | "END"
                | "IN"
                | "IS"
                | "LIKE"
                | "BETWEEN"
                | "EXISTS"
                | "AND"
                | "OR"
                | "NOT"
                | "NULL"
                | "TRUE"
                | "FALSE"
                | "AS"
        ),
        CodeLanguage::Markup => matches!(
            word.to_ascii_lowercase().as_str(),
            "important" | "inherit" | "initial" | "unset" | "none" | "auto" | "flex" | "grid"
                | "block" | "inline" | "inline-block" | "inline-flex" | "relative" | "absolute"
                | "fixed" | "sticky" | "solid" | "dashed" | "dotted" | "hidden" | "scroll"
        ),
        CodeLanguage::Markdown | CodeLanguage::PlainText => false,
    }
}

fn is_type(lang: CodeLanguage, word: &str) -> bool {
    match lang {
        CodeLanguage::Rust => matches!(
            word,
            "bool"
                | "char"
                | "str"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "usize"
                | "i8"
                | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "isize"
                | "f32"
                | "f64"
                | "String"
                | "Vec"
                | "Option"
                | "Result"
                | "HashMap"
                | "Arc"
                | "Box"
        ) || word.chars().next().is_some_and(|c| c.is_ascii_uppercase()),
        CodeLanguage::JavaScript | CodeLanguage::Python | CodeLanguage::Go | CodeLanguage::CStyle => {
            matches!(
                word,
                "int"
                    | "float"
                    | "double"
                    | "bool"
                    | "boolean"
                    | "string"
                    | "number"
                    | "byte"
                    | "error"
                    | "any"
                    | "dict"
                    | "list"
                    | "set"
                    | "tuple"
            ) || word.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        }
        _ => false,
    }
}
