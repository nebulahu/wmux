use crate::ui::app_view::WmuxApp;
use crate::ui::theme::Theme;
use anyhow::{Context as AnyhowContext, Result};
use gpui::{
    Context, Hsla, InteractiveElement, IntoElement, MouseButton, ParentElement, ScrollDelta,
    ScrollWheelEvent, SharedString, StatefulInteractiveElement, Styled, div, px, rgb, rgba,
};
use std::ops::Range;
use std::path::{Path, PathBuf};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindMatch {
    pub line: usize,
    pub start_col: usize,
    pub end_col: usize,
}

#[derive(Debug, Clone)]
pub struct CodeEditorState {
    path: PathBuf,
    language: CodeLanguage,
    lines: Vec<String>,
    use_crlf: bool,
    trailing_newline: bool,
    cursor_line: usize,
    cursor_col: usize,
    scroll_top: usize,
    dirty: bool,
    status_message: Option<String>,
    ime_preedit: Option<String>,
    overlay_mode: EditorOverlayMode,
    find_query: String,
    find_matches: Vec<FindMatch>,
    find_active_idx: Option<usize>,
    goto_input: String,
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
            cursor_line,
            cursor_col: 0,
            scroll_top,
            dirty: false,
            status_message: status,
            ime_preedit: None,
            overlay_mode: EditorOverlayMode::Normal,
            find_query: String::new(),
            find_matches: Vec::new(),
            find_active_idx: None,
            goto_input: String::new(),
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
            cursor_line: 0,
            cursor_col: 0,
            scroll_top: 0,
            dirty: false,
            status_message: Some(format!(
                "AI 变更完整对比：{summary}（只读预览，按 Esc 返回）"
            )),
            ime_preedit: None,
            overlay_mode: EditorOverlayMode::Normal,
            find_query: String::new(),
            find_matches: Vec::new(),
            find_active_idx: None,
            goto_input: String::new(),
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

    pub fn scroll_top(&self) -> usize {
        self.scroll_top
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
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

    pub fn set_cursor(&mut self, line: usize, col: usize) {
        self.cursor_line = line.min(self.lines.len().saturating_sub(1));
        let max_col = self.lines[self.cursor_line].chars().count();
        self.cursor_col = col.min(max_col);
        self.ensure_cursor_visible(28);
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
        self.dirty = false;
        self.status_message = Some(format!("已保存 {}", self.path.display()));
        Ok(())
    }

    pub fn commit_text(&mut self, text: &str) {
        self.ime_preedit = None;
        if text.is_empty() {
            return;
        }
        match self.overlay_mode {
            EditorOverlayMode::Normal => {
                let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                let mut parts = normalized.split('\n');
                if let Some(first) = parts.next() {
                    self.insert_str_inline(first);
                }
                for part in parts {
                    self.insert_newline();
                    self.insert_str_inline(part);
                }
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

    fn insert_str_inline(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        let line = &mut self.lines[self.cursor_line];
        let byte_idx = char_to_byte_idx(line, self.cursor_col);
        line.insert_str(byte_idx, s);
        self.cursor_col += s.chars().count();
        self.dirty = true;
        self.status_message = None;
    }

    fn insert_newline(&mut self) {
        let line = &mut self.lines[self.cursor_line];
        let byte_idx = char_to_byte_idx(line, self.cursor_col);
        let tail = line.split_off(byte_idx);
        self.cursor_line += 1;
        self.cursor_col = 0;
        self.lines.insert(self.cursor_line, tail);
        self.dirty = true;
        self.status_message = None;
        self.ensure_cursor_visible(28);
    }

    fn backspace(&mut self) {
        if self.cursor_col > 0 {
            let line = &mut self.lines[self.cursor_line];
            let end_b = char_to_byte_idx(line, self.cursor_col);
            let start_b = char_to_byte_idx(line, self.cursor_col - 1);
            line.replace_range(start_b..end_b, "");
            self.cursor_col -= 1;
            self.dirty = true;
            self.status_message = None;
        } else if self.cursor_line > 0 {
            let removed = self.lines.remove(self.cursor_line);
            self.cursor_line -= 1;
            let prev_len = self.lines[self.cursor_line].chars().count();
            self.lines[self.cursor_line].push_str(&removed);
            self.cursor_col = prev_len;
            self.dirty = true;
            self.status_message = None;
            self.ensure_cursor_visible(28);
        }
    }

    fn delete_forward(&mut self) {
        let line_char_len = self.lines[self.cursor_line].chars().count();
        if self.cursor_col < line_char_len {
            let line = &mut self.lines[self.cursor_line];
            let start_b = char_to_byte_idx(line, self.cursor_col);
            let end_b = char_to_byte_idx(line, self.cursor_col + 1);
            line.replace_range(start_b..end_b, "");
            self.dirty = true;
            self.status_message = None;
        } else if self.cursor_line + 1 < self.lines.len() {
            let next = self.lines.remove(self.cursor_line + 1);
            self.lines[self.cursor_line].push_str(&next);
            self.dirty = true;
            self.status_message = None;
        }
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
            self.cursor_line = m.line;
            self.cursor_col = m.start_col;
            self.ensure_cursor_visible(28);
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
        self.ensure_cursor_visible(28);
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
                "escape" => EditorKeyOutcome::Closed,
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
                    self.insert_str_inline("    ");
                    EditorKeyOutcome::Consumed
                }
                "up" | "arrowup" => {
                    if self.cursor_line > 0 {
                        self.cursor_line -= 1;
                        let max_col = self.lines[self.cursor_line].chars().count();
                        self.cursor_col = self.cursor_col.min(max_col);
                        self.ensure_cursor_visible(28);
                    }
                    EditorKeyOutcome::Consumed
                }
                "down" | "arrowdown" => {
                    if self.cursor_line + 1 < self.lines.len() {
                        self.cursor_line += 1;
                        let max_col = self.lines[self.cursor_line].chars().count();
                        self.cursor_col = self.cursor_col.min(max_col);
                        self.ensure_cursor_visible(28);
                    }
                    EditorKeyOutcome::Consumed
                }
                "left" | "arrowleft" => {
                    if self.cursor_col > 0 {
                        self.cursor_col -= 1;
                    } else if self.cursor_line > 0 {
                        self.cursor_line -= 1;
                        self.cursor_col = self.lines[self.cursor_line].chars().count();
                        self.ensure_cursor_visible(28);
                    }
                    EditorKeyOutcome::Consumed
                }
                "right" | "arrowright" => {
                    let max_col = self.lines[self.cursor_line].chars().count();
                    if self.cursor_col < max_col {
                        self.cursor_col += 1;
                    } else if self.cursor_line + 1 < self.lines.len() {
                        self.cursor_line += 1;
                        self.cursor_col = 0;
                        self.ensure_cursor_visible(28);
                    }
                    EditorKeyOutcome::Consumed
                }
                "home" => {
                    self.cursor_col = 0;
                    EditorKeyOutcome::Consumed
                }
                "end" => {
                    self.cursor_col = self.lines[self.cursor_line].chars().count();
                    EditorKeyOutcome::Consumed
                }
                "pageup" => {
                    self.cursor_line = self.cursor_line.saturating_sub(20);
                    let max_col = self.lines[self.cursor_line].chars().count();
                    self.cursor_col = self.cursor_col.min(max_col);
                    self.ensure_cursor_visible(28);
                    EditorKeyOutcome::Consumed
                }
                "pagedown" => {
                    self.cursor_line = (self.cursor_line + 20).min(self.lines.len().saturating_sub(1));
                    let max_col = self.lines[self.cursor_line].chars().count();
                    self.cursor_col = self.cursor_col.min(max_col);
                    self.ensure_cursor_visible(28);
                    EditorKeyOutcome::Consumed
                }
                _ if !ctrl && !alt => EditorKeyOutcome::PassToIme,
                _ => EditorKeyOutcome::Consumed,
            },
        }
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

pub fn render_code_editor_modal(
    editor: &CodeEditorState,
    font_family: &SharedString,
    cursor_visible: bool,
    cx: &mut Context<WmuxApp>,
) -> impl IntoElement {
    let total_lines = editor.lines().len();
    let (cursor_line, cursor_col) = editor.cursor();
    let scroll_top = editor.scroll_top();
    let visible_count = 30usize;
    let visible_end = (scroll_top + visible_count).min(total_lines);
    let lang = editor.language();
    let path_label = editor.path().to_string_lossy().into_owned();
    let preedit = editor.ime_preedit().unwrap_or("").to_string();
    let mode = editor.overlay_mode();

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
                .child(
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
                        })),
                )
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
        let has_match = editor.find_matches().iter().any(|m| m.line == line_idx);

        let content_el = if is_cursor_line && mode == EditorOverlayMode::Normal {
            let split_byte = char_to_byte_idx(line_text, cursor_col);
            let before = &line_text[..split_byte];
            let after = &line_text[split_byte..];
            let mut row_el = div().flex().flex_row().items_center().flex_1().min_w_0();
            for span in highlight_line(lang, before) {
                let seg = before[span.range].to_string();
                row_el = row_el.child(div().text_color(token_color(span.kind)).child(seg));
            }
            if !preedit.is_empty() {
                row_el = row_el.child(
                    div()
                        .bg(Theme::bg_card_active())
                        .text_color(Theme::text_primary())
                        .child(preedit.clone()),
                );
            }
            if cursor_visible {
                row_el = row_el.child(div().w(px(2.0)).h(px(16.0)).bg(Theme::accent_blue()));
            }
            for span in highlight_line(lang, after) {
                let seg = after[span.range].to_string();
                row_el = row_el.child(div().text_color(token_color(span.kind)).child(seg));
            }
            row_el
        } else {
            let mut row_el = div().flex().flex_row().items_center().flex_1().min_w_0();
            let spans = highlight_line(lang, line_text);
            if spans.is_empty() {
                row_el = row_el.child(" ");
            } else {
                for span in spans {
                    let seg = line_text[span.range].to_string();
                    row_el = row_el.child(div().text_color(token_color(span.kind)).child(seg));
                }
            }
            row_el
        };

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
                .h(px(21.0))
                .px(px(10.0))
                .bg(row_bg)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .cursor_text()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.editor_click_line(line_idx, cx);
                        cx.stop_propagation();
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

    let status_text = editor
        .status_message()
        .map(ToString::to_string)
        .unwrap_or_else(|| "Ctrl+S 保存 · Ctrl+F 查找 · Ctrl+G 跳行 · Esc 关闭".to_string());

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
            "Ln {}, Col {}  |  {} 行  |  {}",
            cursor_line + 1,
            cursor_col + 1,
            total_lines,
            if editor.use_crlf { "CRLF" } else { "LF" }
        ));

    div()
        .id("code-editor-backdrop")
        .absolute()
        .inset_0()
        .bg(rgba(0x0608_0dcc))
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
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
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .py(px(6.0))
                        .overflow_hidden()
                        .font_family(font_family.clone())
                        .text_sm()
                        .on_scroll_wheel(cx.listener(|this, ev: &ScrollWheelEvent, _, cx| {
                            let lines = match ev.delta {
                                ScrollDelta::Lines(pt) => (-pt.y * 3.0).round() as i32,
                                ScrollDelta::Pixels(pt) => (-f32::from(pt.y) / 18.0).round() as i32,
                            };
                            if lines != 0 {
                                this.editor_scroll(lines, cx);
                            }
                        }))
                        .children(rows),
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
            Self::Shell => "Shell",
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
        Some("sh" | "bash" | "zsh" | "ps1" | "psm1" | "cmd" | "bat") => CodeLanguage::Shell,
        Some("sql") => CodeLanguage::Sql,
        Some("md" | "markdown") => CodeLanguage::Markdown,
        Some("html" | "htm" | "xml" | "svg" | "css" | "scss") => CodeLanguage::Markup,
        _ => {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase());
            match name.as_deref() {
                Some("dockerfile" | "makefile") => CodeLanguage::Shell,
                _ => CodeLanguage::PlainText,
            }
        }
    }
}

pub fn highlight_line(lang: CodeLanguage, line: &str) -> Vec<HighlightSpan> {
    if line.is_empty() {
        return Vec::new();
    }
    if lang == CodeLanguage::PlainText {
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
        if has_slash_comment(lang) && i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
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

        // String literals (`"`, `'`, `` ` ``)
        let quote = bytes[i];
        if quote == b'"'
            || (quote == b'\'' && lang != CodeLanguage::Rust && lang != CodeLanguage::Json)
            || (quote == b'`' && matches!(lang, CodeLanguage::JavaScript | CodeLanguage::Go | CodeLanguage::Markdown))
        {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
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

        // Identifiers / keywords / types / function calls
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            let next_non_ws = line[i..].bytes().find(|b| !b.is_ascii_whitespace());
            let kind = if is_keyword(lang, word) {
                TokenKind::Keyword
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
            | CodeLanguage::Markup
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
        CodeLanguage::Json | CodeLanguage::Toml | CodeLanguage::Yaml => {
            matches!(word, "true" | "false" | "null")
        }
        CodeLanguage::Shell => matches!(
            word,
            "if" | "then"
                | "else"
                | "elif"
                | "fi"
                | "for"
                | "in"
                | "do"
                | "done"
                | "while"
                | "case"
                | "esac"
                | "function"
                | "export"
                | "local"
                | "return"
                | "echo"
                | "param"
        ),
        CodeLanguage::Sql => matches!(
            word.to_ascii_uppercase().as_str(),
            "SELECT"
                | "FROM"
                | "WHERE"
                | "INSERT"
                | "INTO"
                | "VALUES"
                | "UPDATE"
                | "SET"
                | "DELETE"
                | "CREATE"
                | "TABLE"
                | "JOIN"
                | "LEFT"
                | "INNER"
                | "ON"
                | "ORDER"
                | "BY"
                | "GROUP"
                | "LIMIT"
                | "AND"
                | "OR"
                | "NOT"
                | "NULL"
                | "AS"
        ),
        CodeLanguage::Markup | CodeLanguage::Markdown | CodeLanguage::PlainText => false,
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
