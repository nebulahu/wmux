use crate::config::AppAction;
use crate::ui::ai_session::char_to_byte;
use crate::ui::app_view::WmuxApp;
use crate::ui::theme::{Theme, ThemeId};
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use wmux_protocol::layout::SplitAxis;
use wmux_protocol::model::{PaneId, TabId, WorkspaceId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteCommand {
    JumpWorkspace {
        top_tab_id: Option<TabId>,
        workspace_id: WorkspaceId,
    },
    PerformAction(AppAction),
    SplitWithShell {
        axis: SplitAxis,
        shell_id: String,
    },
    NewTabWithShell {
        shell_id: String,
    },
    TogglePaneBroadcast(PaneId),
    ClearBroadcast,
    SelectTheme(ThemeId),
    OpenAiSettings,
    SwitchAiProfile(Option<String>),
    RunProjectOrchestration,
    OpenNewWorktreeWorkspace,
    ToggleUserPath,
    CheckForUpdates,
}

#[derive(Debug, Clone)]
pub struct PaletteEntry {
    pub badge: &'static str,
    pub title: String,
    pub subtitle: String,
    pub shortcut: Option<String>,
    pub command: PaletteCommand,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteKeyOutcome {
    Consumed,
    PassToIme,
    Close,
    Execute(PaletteCommand),
}

/// Computes a fuzzy match score (`Some(score)`) when every non-whitespace character of `query`
/// matches `candidate` in order, rewarding prefix, substring, word-boundary, and consecutive hits.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let q = query.trim();
    if q.is_empty() {
        return Some(0);
    }
    let q_lower: Vec<char> = q
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    if q_lower.is_empty() {
        return Some(0);
    }

    let c_chars: Vec<char> = candidate.chars().collect();
    let c_lower: Vec<char> = candidate
        .chars()
        .flat_map(char::to_lowercase)
        .collect();

    let mut score = 0i32;
    let q_str: String = q_lower.iter().collect();
    let c_str: String = c_lower.iter().collect();
    if let Some(byte_pos) = c_str.find(&q_str) {
        score += 120;
        if byte_pos == 0 {
            score += 80;
        }
    }

    let mut qi = 0usize;
    let mut prev_match_idx: Option<usize> = None;

    for (ci, &ch) in c_lower.iter().enumerate() {
        if qi < q_lower.len() && ch == q_lower[qi] {
            score += 15;
            if ci == 0 {
                score += 40;
            } else if let Some(prev_orig) = c_chars.get(ci.wrapping_sub(1))
                && matches!(prev_orig, ' ' | '/' | '\\' | '-' | '_' | ':' | '(' | '·')
            {
                score += 30;
            }
            if let Some(prev) = prev_match_idx {
                if ci == prev + 1 {
                    score += 24;
                } else {
                    score -= ((ci - prev - 1) as i32).min(12);
                }
            }
            prev_match_idx = Some(ci);
            qi += 1;
        }
    }

    if qi == q_lower.len() {
        Some(score)
    } else {
        None
    }
}

#[derive(Debug, Clone, Default)]
pub struct CommandPaletteState {
    pub open: bool,
    pub query: String,
    pub cursor: usize,
    pub selected_all: bool,
    pub ime_preedit: Option<String>,
    pub entries: Vec<PaletteEntry>,
    pub filtered_indices: Vec<usize>,
    pub selected_pos: usize,
}

impl CommandPaletteState {
    pub fn open_with_entries(&mut self, entries: Vec<PaletteEntry>) {
        self.open = true;
        self.query.clear();
        self.cursor = 0;
        self.selected_all = false;
        self.ime_preedit = None;
        self.entries = entries;
        self.recompute_filter();
    }

    pub fn close(&mut self) {
        self.open = false;
        self.ime_preedit = None;
        self.selected_all = false;
    }

    pub fn recompute_filter(&mut self) {
        if self.query.trim().is_empty() {
            self.filtered_indices = (0..self.entries.len()).collect();
            self.selected_pos = 0;
            return;
        }
        let mut scored: Vec<(i32, usize)> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| {
                let haystack = format!("{} {} {}", entry.badge, entry.title, entry.subtitle);
                fuzzy_score(&self.query, &haystack).map(|sc| (sc, idx))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        self.filtered_indices = scored.into_iter().map(|(_, idx)| idx).collect();
        self.selected_pos = 0;
    }

    pub fn commit_text(&mut self, raw: &str) {
        self.ime_preedit = None;
        let clean = raw.replace(['\r', '\n'], "");
        if clean.is_empty() {
            return;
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
        self.recompute_filter();
    }

    pub fn handle_key(&mut self, key: &str, ctrl: bool, alt: bool) -> PaletteKeyOutcome {
        if alt {
            return PaletteKeyOutcome::Consumed;
        }
        if ctrl {
            match key.to_ascii_lowercase().as_str() {
                "a" => {
                    let len = self.query.chars().count();
                    self.cursor = len;
                    self.selected_all = len > 0;
                }
                "n" | "j" => {
                    self.move_selection(1);
                }
                "p" | "k" => {
                    self.move_selection(-1);
                }
                _ => {}
            }
            return PaletteKeyOutcome::Consumed;
        }

        match key.to_ascii_lowercase().as_str() {
            "escape" => PaletteKeyOutcome::Close,
            "up" | "arrowup" => {
                self.move_selection(-1);
                PaletteKeyOutcome::Consumed
            }
            "down" | "arrowdown" => {
                self.move_selection(1);
                PaletteKeyOutcome::Consumed
            }
            "enter" => {
                if let Some(&entry_idx) = self.filtered_indices.get(self.selected_pos)
                    && let Some(entry) = self.entries.get(entry_idx)
                {
                    PaletteKeyOutcome::Execute(entry.command.clone())
                } else {
                    PaletteKeyOutcome::Close
                }
            }
            "backspace" => {
                if self.selected_all {
                    self.query.clear();
                    self.cursor = 0;
                    self.selected_all = false;
                    self.recompute_filter();
                } else if self.cursor > 0 {
                    let start = char_to_byte(&self.query, self.cursor - 1);
                    let end = char_to_byte(&self.query, self.cursor);
                    self.query.replace_range(start..end, "");
                    self.cursor -= 1;
                    self.recompute_filter();
                }
                PaletteKeyOutcome::Consumed
            }
            "delete" => {
                let len = self.query.chars().count();
                if self.selected_all {
                    self.query.clear();
                    self.cursor = 0;
                    self.selected_all = false;
                    self.recompute_filter();
                } else if self.cursor < len {
                    let start = char_to_byte(&self.query, self.cursor);
                    let end = char_to_byte(&self.query, self.cursor + 1);
                    self.query.replace_range(start..end, "");
                    self.recompute_filter();
                }
                PaletteKeyOutcome::Consumed
            }
            "left" | "arrowleft" => {
                self.selected_all = false;
                self.cursor = self.cursor.saturating_sub(1);
                PaletteKeyOutcome::Consumed
            }
            "right" | "arrowright" => {
                let len = self.query.chars().count();
                self.selected_all = false;
                self.cursor = (self.cursor + 1).min(len);
                PaletteKeyOutcome::Consumed
            }
            "home" => {
                self.selected_all = false;
                self.cursor = 0;
                PaletteKeyOutcome::Consumed
            }
            "end" => {
                self.selected_all = false;
                self.cursor = self.query.chars().count();
                PaletteKeyOutcome::Consumed
            }
            _ => PaletteKeyOutcome::PassToIme,
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        let len = self.filtered_indices.len();
        if len == 0 {
            self.selected_pos = 0;
            return;
        }
        let next = (self.selected_pos as isize + delta).rem_euclid(len as isize) as usize;
        self.selected_pos = next;
    }
}

pub fn render_command_palette_modal(
    palette: &CommandPaletteState,
    cursor_visible: bool,
    cx: &mut Context<WmuxApp>,
) -> impl IntoElement {
    let cur = palette.cursor.min(palette.query.chars().count());
    let b_idx = char_to_byte(&palette.query, cur);
    let before = palette.query[..b_idx].to_string();
    let after = palette.query[b_idx..].to_string();

    const MAX_VISIBLE_ROWS: usize = 11;
    let total_filtered = palette.filtered_indices.len();
    let window_start = if palette.selected_pos >= MAX_VISIBLE_ROWS {
        palette.selected_pos + 1 - MAX_VISIBLE_ROWS
    } else {
        0
    };
    let visible_slice = &palette.filtered_indices
        [window_start..total_filtered.min(window_start + MAX_VISIBLE_ROWS)];

    div()
        .id("command-palette-backdrop")
        .absolute()
        .inset_0()
        .bg(Theme::overlay_backdrop())
        .flex()
        .flex_col()
        .items_center()
        .pt(px(54.0))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_command_palette(window, cx);
            }),
        )
        .child(
            div()
                .id("command-palette-card")
                .w(px(580.0))
                .rounded(px(10.0))
                .bg(Theme::bg_modal())
                .border_1()
                .border_color(Theme::border_focus())
                .overflow_hidden()
                .flex()
                .flex_col()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .w_full()
                        .px(px(14.0))
                        .py(px(10.0))
                        .border_b_1()
                        .border_color(Theme::border_subtle())
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .text_color(Theme::accent_blue())
                                .child(">"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .px(px(4.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(if palette.selected_all {
                                    Theme::selection_bg()
                                } else {
                                    Theme::bg_modal()
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .font_family("Microsoft YaHei UI")
                                .text_sm()
                                .text_color(if palette.query.is_empty() {
                                    Theme::text_muted()
                                } else {
                                    Theme::text_primary()
                                })
                                .when(palette.query.is_empty() && palette.ime_preedit.is_none(), |el| {
                                    el.when(cursor_visible, |d| {
                                        d.child(div().w(px(2.0)).h(px(16.0)).bg(Theme::accent_blue()))
                                    })
                                    .child("搜索工作区、动作、Shell 分屏、广播输入或主题…")
                                })
                                .when(!palette.query.is_empty() || palette.ime_preedit.is_some(), |el| {
                                    el.child(before)
                                        .when_some(palette.ime_preedit.clone(), |d, pre| {
                                            d.child(
                                                div()
                                                    .px(px(2.0))
                                                    .bg(Theme::bg_card_active())
                                                    .text_color(Theme::accent_blue())
                                                    .child(pre),
                                            )
                                        })
                                        .when(cursor_visible, |d| {
                                            d.child(div().w(px(2.0)).h(px(16.0)).bg(Theme::accent_blue()))
                                        })
                                        .child(after)
                                }),
                        )
                        .child(
                            div()
                                .font_family("Microsoft YaHei UI")
                                .text_xs()
                                .text_color(Theme::text_muted())
                                .child("↑↓ 选择 · Enter 执行 · Esc 关闭"),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .p(px(6.0))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .when(visible_slice.is_empty(), |el| {
                            el.child(
                                div()
                                    .w_full()
                                    .py(px(18.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .font_family("Microsoft YaHei UI")
                                    .text_xs()
                                    .text_color(Theme::text_muted())
                                    .child("无匹配命令或工作区"),
                            )
                        })
                        .children(visible_slice.iter().enumerate().filter_map(
                            |(vis_offset, &entry_idx)| {
                                let entry = palette.entries.get(entry_idx)?;
                                let abs_pos = window_start + vis_offset;
                                let is_sel = abs_pos == palette.selected_pos;
                                let cmd = entry.command.clone();

                                Some(
                                    div()
                                        .id(SharedString::from(format!("palette-row-{entry_idx}")))
                                        .w_full()
                                        .px(px(10.0))
                                        .py(px(6.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(if is_sel {
                                            Theme::bg_card_active()
                                        } else {
                                            Theme::bg_modal()
                                        })
                                        .hover(|s| s.bg(Theme::bg_card_hover()))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.0))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.execute_palette_command(cmd.clone(), window, cx);
                                        }))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(8.0))
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px(px(6.0))
                                                        .py(px(1.0))
                                                        .rounded(px(4.0))
                                                        .bg(Theme::bg_kbd())
                                                        .border_1()
                                                        .border_color(Theme::border_kbd())
                                                        .text_xs()
                                                        .text_color(Theme::accent_blue())
                                                        .child(entry.badge),
                                                )
                                                .child(
                                                    div()
                                                        .font_family("Microsoft YaHei UI")
                                                        .text_xs()
                                                        .font_weight(if is_sel {
                                                            FontWeight::SEMIBOLD
                                                        } else {
                                                            FontWeight::NORMAL
                                                        })
                                                        .text_color(Theme::text_primary())
                                                        .whitespace_nowrap()
                                                        .child(entry.title.clone()),
                                                )
                                                .when(!entry.subtitle.is_empty(), |el| {
                                                    el.child(
                                                        div()
                                                            .font_family("Microsoft YaHei UI")
                                                            .text_xs()
                                                            .text_color(Theme::text_muted())
                                                            .whitespace_nowrap()
                                                            .child(entry.subtitle.clone()),
                                                    )
                                                }),
                                        )
                                        .when_some(entry.shortcut.clone(), |el, sc| {
                                            el.child(
                                                div()
                                                    .flex_shrink_0()
                                                    .px(px(6.0))
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(Theme::bg_kbd())
                                                    .text_xs()
                                                    .text_color(Theme::text_secondary())
                                                    .child(sc),
                                            )
                                        }),
                                )
                            },
                        )),
                ),
        )
}
