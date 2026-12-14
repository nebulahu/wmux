use crate::ui::ai_session::char_to_byte;
use crate::ui::app_view::WmuxApp;
use crate::ui::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};
use wmux_protocol::model::{PaneId, TerminalSearchMatch};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisibleSearchHighlight {
    pub row: u16,
    pub start_col: u16,
    pub end_col: u16,
    pub is_current: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchKeyOutcome {
    Consumed,
    PassToIme,
    Close,
    TriggerSearch,
    StepMatch(isize),
}

#[derive(Debug, Clone, Default)]
pub struct PaneSearchState {
    pub open: bool,
    pub input_focused: bool,
    pub pane_id: Option<PaneId>,
    pub query: String,
    pub cursor: usize,
    pub selected_all: bool,
    pub ime_preedit: Option<String>,
    pub case_sensitive: bool,
    pub use_regex: bool,
    pub matches: Vec<TerminalSearchMatch>,
    pub active_idx: Option<usize>,
    pub truncated: bool,
    pub error: Option<String>,
}

impl PaneSearchState {
    pub fn open_for_pane(&mut self, pane_id: PaneId, initial_query: Option<String>) {
        let pane_changed = self.pane_id != Some(pane_id);
        self.open = true;
        self.input_focused = true;
        self.pane_id = Some(pane_id);
        self.ime_preedit = None;
        if let Some(q) = initial_query.filter(|s| !s.trim().is_empty()) {
            let clean = q.lines().next().unwrap_or("").trim().to_string();
            self.query = clean;
            self.cursor = self.query.chars().count();
            self.selected_all = !self.query.is_empty();
        } else {
            self.cursor = self.query.chars().count();
            self.selected_all = !self.query.is_empty();
        }
        if pane_changed {
            self.matches.clear();
            self.active_idx = None;
            self.error = None;
            self.truncated = false;
        }
    }

    pub fn close(&mut self) {
        self.open = false;
        self.input_focused = false;
        self.ime_preedit = None;
        self.selected_all = false;
    }

    pub fn apply_results(
        &mut self,
        pane_id: PaneId,
        matches: Vec<TerminalSearchMatch>,
        truncated: bool,
        error: Option<String>,
    ) {
        if self.pane_id != Some(pane_id) {
            return;
        }
        self.truncated = truncated;
        self.error = error;
        if matches.is_empty() {
            self.matches.clear();
            self.active_idx = None;
        } else {
            // Default to the bottom-most (most recent) match in terminal history!
            let idx = self
                .active_idx
                .filter(|&i| i < matches.len())
                .unwrap_or(matches.len() - 1);
            self.matches = matches;
            self.active_idx = Some(idx);
        }
    }

    pub fn step_match(&mut self, delta: isize) -> Option<TerminalSearchMatch> {
        let len = self.matches.len();
        if len == 0 {
            self.active_idx = None;
            return None;
        }
        let cur = self.active_idx.unwrap_or(len - 1) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.active_idx = Some(next);
        self.matches.get(next).copied()
    }

    /// Computes desired `display_offset` to bring the currently active match comfortably into view.
    /// Returns `None` if no match is active or if the match is already comfortably visible.
    pub fn desired_scroll_offset(
        &self,
        current_offset: usize,
        screen_rows: u16,
        history_size: usize,
    ) -> Option<usize> {
        let idx = self.active_idx?;
        let m = self.matches.get(idx)?;
        let rows_i32 = screen_rows.max(1) as i32;
        let vis_row = m.grid_line + current_offset as i32;
        if vis_row >= 1 && vis_row < rows_i32 - 1 {
            return None;
        }
        let half = rows_i32 / 2;
        let desired = (half - m.grid_line).clamp(0, history_size as i32) as usize;
        if desired == current_offset {
            None
        } else {
            Some(desired)
        }
    }

    /// Projects matches in grid coordinates onto currently visible viewport rows `0..screen_rows`.
    pub fn visible_highlights(
        &self,
        pane_id: PaneId,
        display_offset: usize,
        screen_rows: u16,
    ) -> Vec<VisibleSearchHighlight> {
        if !self.open || self.pane_id != Some(pane_id) || self.matches.is_empty() {
            return Vec::new();
        }
        let rows_i32 = screen_rows as i32;
        let offset_i32 = display_offset as i32;
        let mut out = Vec::new();
        for (idx, m) in self.matches.iter().enumerate() {
            let vis = m.grid_line + offset_i32;
            if vis >= 0 && vis < rows_i32 {
                out.push(VisibleSearchHighlight {
                    row: vis as u16,
                    start_col: m.start_col,
                    end_col: m.end_col,
                    is_current: self.active_idx == Some(idx),
                });
            }
        }
        out
    }

    pub fn commit_text(&mut self, raw: &str) -> bool {
        self.ime_preedit = None;
        let clean = raw.replace(['\r', '\n'], "");
        if clean.is_empty() {
            return false;
        }
        if self.selected_all {
            self.query.clear();
            self.cursor = 0;
            self.selected_all = false;
        }
        let cur = self.cursor.min(self.query.chars().count());
        let b_idx = char_to_byte(&self.query, cur);
        self.query.insert_str(b_idx, &clean);
        self.cursor = cur + clean.chars().count();
        true
    }

    pub fn handle_key(&mut self, key: &str, ctrl: bool, alt: bool, shift: bool) -> SearchKeyOutcome {
        if alt {
            return SearchKeyOutcome::Consumed;
        }
        if ctrl {
            if key.eq_ignore_ascii_case("a") {
                let len = self.query.chars().count();
                self.cursor = len;
                self.selected_all = len > 0;
                return SearchKeyOutcome::Consumed;
            }
            if key.eq_ignore_ascii_case("f") && shift {
                self.selected_all = !self.query.is_empty();
                self.cursor = self.query.chars().count();
                return SearchKeyOutcome::Consumed;
            }
            return SearchKeyOutcome::Consumed;
        }

        match key.to_ascii_lowercase().as_str() {
            "escape" => SearchKeyOutcome::Close,
            "enter" => {
                if shift {
                    SearchKeyOutcome::StepMatch(-1)
                } else {
                    SearchKeyOutcome::StepMatch(1)
                }
            }
            "f3" => {
                if shift {
                    SearchKeyOutcome::StepMatch(-1)
                } else {
                    SearchKeyOutcome::StepMatch(1)
                }
            }
            "backspace" => {
                if self.selected_all {
                    self.query.clear();
                    self.cursor = 0;
                    self.selected_all = false;
                    return SearchKeyOutcome::TriggerSearch;
                } else if self.cursor > 0 {
                    let start = char_to_byte(&self.query, self.cursor - 1);
                    let end = char_to_byte(&self.query, self.cursor);
                    self.query.replace_range(start..end, "");
                    self.cursor -= 1;
                    return SearchKeyOutcome::TriggerSearch;
                }
                SearchKeyOutcome::Consumed
            }
            "delete" => {
                let len = self.query.chars().count();
                if self.selected_all {
                    self.query.clear();
                    self.cursor = 0;
                    self.selected_all = false;
                    return SearchKeyOutcome::TriggerSearch;
                } else if self.cursor < len {
                    let start = char_to_byte(&self.query, self.cursor);
                    let end = char_to_byte(&self.query, self.cursor + 1);
                    self.query.replace_range(start..end, "");
                    return SearchKeyOutcome::TriggerSearch;
                }
                SearchKeyOutcome::Consumed
            }
            "left" | "arrowleft" => {
                self.selected_all = false;
                self.cursor = self.cursor.saturating_sub(1);
                SearchKeyOutcome::Consumed
            }
            "right" | "arrowright" => {
                let len = self.query.chars().count();
                self.selected_all = false;
                self.cursor = (self.cursor + 1).min(len);
                SearchKeyOutcome::Consumed
            }
            "home" => {
                self.selected_all = false;
                self.cursor = 0;
                SearchKeyOutcome::Consumed
            }
            "end" => {
                self.selected_all = false;
                self.cursor = self.query.chars().count();
                SearchKeyOutcome::Consumed
            }
            _ => SearchKeyOutcome::PassToIme,
        }
    }
}

pub fn render_pane_search_bar(
    search: &PaneSearchState,
    cursor_visible: bool,
    cx: &mut Context<WmuxApp>,
) -> impl IntoElement {
    let cur = search.cursor.min(search.query.chars().count());
    let b_idx = char_to_byte(&search.query, cur);
    let before = search.query[..b_idx].to_string();
    let after = search.query[b_idx..].to_string();

    let count_text = if let Some(err) = &search.error {
        format!("正则错误: {}", err.chars().take(18).collect::<String>())
    } else if search.query.is_empty() {
        "输入检索词".to_string()
    } else if search.matches.is_empty() {
        "0/0".to_string()
    } else {
        let cur_one = search.active_idx.unwrap_or(0) + 1;
        let plus = if search.truncated { "+" } else { "" };
        format!("{cur_one}/{}{plus}", search.matches.len())
    };

    let has_err = search.error.is_some();

    div()
        .id("pane-search-bar")
        .absolute()
        .top(px(8.0))
        .right(px(14.0))
        .px(px(8.0))
        .py(px(5.0))
        .rounded(px(7.0))
        .bg(Theme::bg_modal())
        .border_1()
        .border_color(if has_err {
            Theme::status_error()
        } else if search.input_focused {
            Theme::border_focus()
        } else {
            Theme::border_kbd()
        })
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_up(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            div()
                .id("pane-search-input")
                .w(px(180.0))
                .px(px(6.0))
                .py(px(3.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .bg(if search.input_focused && search.selected_all {
                    Theme::selection_bg()
                } else {
                    Theme::bg_canvas()
                })
                .flex()
                .flex_row()
                .items_center()
                .overflow_hidden()
                .font_family(Theme::UI_FONT_FAMILY)
                .text_xs()
                .text_color(if search.query.is_empty() {
                    Theme::text_muted()
                } else {
                    Theme::text_primary()
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.search.input_focused = true;
                    this.ai.unfocus_input();
                    cx.notify();
                }))
                .when(search.query.is_empty() && search.ime_preedit.is_none(), |el| {
                    el.when(search.input_focused && cursor_visible, |d| {
                        d.child(div().w(px(2.0)).h(px(13.0)).bg(Theme::accent_blue()))
                    })
                    .child("搜索终端历史…")
                })
                .when(!search.query.is_empty() || search.ime_preedit.is_some(), |el| {
                    el.child(before)
                        .when_some(search.ime_preedit.clone(), |d, pre| {
                            d.child(
                                div()
                                    .px(px(2.0))
                                    .bg(Theme::bg_card_active())
                                    .text_color(Theme::accent_blue())
                                    .child(pre),
                            )
                        })
                        .when(search.input_focused && cursor_visible, |d| {
                            d.child(div().w(px(2.0)).h(px(13.0)).bg(Theme::accent_blue()))
                        })
                        .child(after)
                }),
        )
        .child(
            div()
                .font_family(Theme::UI_FONT_FAMILY)
                .text_xs()
                .text_color(if has_err {
                    Theme::status_error()
                } else {
                    Theme::text_muted()
                })
                .px(px(3.0))
                .child(count_text),
        )
        .child(
            div()
                .id("btn-search-case")
                .px(px(5.0))
                .py(px(2.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .bg(if search.case_sensitive {
                    Theme::bg_card_active()
                } else {
                    Theme::bg_card()
                })
                .border_1()
                .border_color(if search.case_sensitive {
                    Theme::accent_blue()
                } else {
                    Theme::border_subtle()
                })
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if search.case_sensitive {
                    Theme::accent_blue()
                } else {
                    Theme::text_secondary()
                })
                .child("Aa")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_search_case_sensitive(cx);
                })),
        )
        .child(
            div()
                .id("btn-search-regex")
                .px(px(5.0))
                .py(px(2.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .bg(if search.use_regex {
                    Theme::bg_card_active()
                } else {
                    Theme::bg_card()
                })
                .border_1()
                .border_color(if search.use_regex {
                    Theme::accent_blue()
                } else {
                    Theme::border_subtle()
                })
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if search.use_regex {
                    Theme::accent_blue()
                } else {
                    Theme::text_secondary()
                })
                .child(".*")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_search_regex(cx);
                })),
        )
        .child(
            div()
                .id("btn-search-prev")
                .px(px(5.0))
                .py(px(2.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .hover(|s| s.bg(Theme::bg_card_active()))
                .text_xs()
                .text_color(Theme::text_secondary())
                .child("↑")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.step_pane_search(-1, cx);
                })),
        )
        .child(
            div()
                .id("btn-search-next")
                .px(px(5.0))
                .py(px(2.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .hover(|s| s.bg(Theme::bg_card_active()))
                .text_xs()
                .text_color(Theme::text_secondary())
                .child("↓")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.step_pane_search(1, cx);
                })),
        )
        .child(
            div()
                .id("btn-search-close")
                .px(px(5.0))
                .py(px(2.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .hover(|s| s.bg(Theme::bg_card_active()))
                .text_xs()
                .text_color(Theme::text_muted())
                .child("×")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.close_pane_search(window, cx);
                })),
        )
}
