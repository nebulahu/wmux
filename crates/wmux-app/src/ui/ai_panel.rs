use crate::ai::{AI_PROVIDER_PRESETS, AiSuggestion, DetectedTerminalError, RiskLevel};
use crate::config::AiConfig;
use crate::ui::app_view::WmuxApp;
use crate::ui::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use std::collections::{HashMap, HashSet};
use wmux_protocol::model::PaneId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiSettingsField {
    BaseUrl,
    Model,
    ApiKey,
}

#[derive(Debug, Clone)]
pub struct AiSettingsModal {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub active_field: AiSettingsField,
    pub cursor: usize,
    pub selected_all: bool,
    pub reveal_key: bool,
    pub ime_preedit: Option<String>,
}

impl AiSettingsModal {
    pub fn from_config(cfg: &AiConfig) -> Self {
        let cursor = cfg.api_key.chars().count();
        let active_field = if cfg.api_key.trim().is_empty() && !cfg.is_local_endpoint() {
            AiSettingsField::ApiKey
        } else {
            AiSettingsField::BaseUrl
        };
        let init_cursor = match active_field {
            AiSettingsField::BaseUrl => cfg.base_url.chars().count(),
            AiSettingsField::Model => cfg.model.chars().count(),
            AiSettingsField::ApiKey => cursor,
        };
        Self {
            base_url: cfg.base_url.clone(),
            model: cfg.model.clone(),
            api_key: cfg.api_key.clone(),
            active_field,
            cursor: init_cursor,
            selected_all: false,
            reveal_key: false,
            ime_preedit: None,
        }
    }

    pub fn to_config(&self, enabled: bool) -> AiConfig {
        AiConfig {
            enabled,
            base_url: self.base_url.trim().to_string(),
            model: self.model.trim().to_string(),
            api_key: self.api_key.trim().to_string(),
        }
    }

    pub fn apply_preset(&mut self, base_url: &str, model: &str) {
        self.base_url = base_url.to_string();
        self.model = model.to_string();
        self.active_field = AiSettingsField::ApiKey;
        self.cursor = self.api_key.chars().count();
        self.selected_all = false;
        self.ime_preedit = None;
    }

    pub fn set_field(&mut self, field: AiSettingsField) {
        self.active_field = field;
        self.cursor = self.active_text().chars().count();
        self.selected_all = false;
        self.ime_preedit = None;
    }

    pub fn active_text(&self) -> &str {
        match self.active_field {
            AiSettingsField::BaseUrl => &self.base_url,
            AiSettingsField::Model => &self.model,
            AiSettingsField::ApiKey => &self.api_key,
        }
    }

    fn active_text_mut(&mut self) -> &mut String {
        match self.active_field {
            AiSettingsField::BaseUrl => &mut self.base_url,
            AiSettingsField::Model => &mut self.model,
            AiSettingsField::ApiKey => &mut self.api_key,
        }
    }

    pub fn commit_text(&mut self, raw: &str) {
        self.ime_preedit = None;
        let clean = raw.replace(['\r', '\n'], "");
        if clean.is_empty() {
            return;
        }
        if self.selected_all {
            self.active_text_mut().clear();
            self.cursor = 0;
            self.selected_all = false;
        }
        let cursor = self.cursor.min(self.active_text().chars().count());
        let buf = self.active_text_mut();
        let byte_idx = char_to_byte(buf, cursor);
        buf.insert_str(byte_idx, &clean);
        self.cursor = cursor + clean.chars().count();
    }

    pub fn handle_key(&mut self, key: &str, ctrl: bool, alt: bool) -> AiDialogKeyOutcome {
        if alt {
            return AiDialogKeyOutcome::Consumed;
        }
        if ctrl {
            if key.eq_ignore_ascii_case("a") {
                let len = self.active_text().chars().count();
                self.cursor = len;
                self.selected_all = len > 0;
                return AiDialogKeyOutcome::Consumed;
            }
            return AiDialogKeyOutcome::Consumed;
        }
        match key.to_ascii_lowercase().as_str() {
            "escape" => AiDialogKeyOutcome::Cancel,
            "enter" => AiDialogKeyOutcome::Save,
            "tab" => {
                let next = match self.active_field {
                    AiSettingsField::BaseUrl => AiSettingsField::Model,
                    AiSettingsField::Model => AiSettingsField::ApiKey,
                    AiSettingsField::ApiKey => AiSettingsField::BaseUrl,
                };
                self.set_field(next);
                AiDialogKeyOutcome::Consumed
            }
            "backspace" => {
                if self.selected_all {
                    self.active_text_mut().clear();
                    self.cursor = 0;
                    self.selected_all = false;
                } else if self.cursor > 0 {
                    let cur = self.cursor;
                    let buf = self.active_text_mut();
                    let start = char_to_byte(buf, cur - 1);
                    let end = char_to_byte(buf, cur);
                    buf.replace_range(start..end, "");
                    self.cursor = cur - 1;
                }
                AiDialogKeyOutcome::Consumed
            }
            "delete" => {
                let len = self.active_text().chars().count();
                if self.selected_all {
                    self.active_text_mut().clear();
                    self.cursor = 0;
                    self.selected_all = false;
                } else if self.cursor < len {
                    let cur = self.cursor;
                    let buf = self.active_text_mut();
                    let start = char_to_byte(buf, cur);
                    let end = char_to_byte(buf, cur + 1);
                    buf.replace_range(start..end, "");
                }
                AiDialogKeyOutcome::Consumed
            }
            "left" | "arrowleft" => {
                self.selected_all = false;
                self.cursor = self.cursor.saturating_sub(1);
                AiDialogKeyOutcome::Consumed
            }
            "right" | "arrowright" => {
                let len = self.active_text().chars().count();
                self.selected_all = false;
                self.cursor = (self.cursor + 1).min(len);
                AiDialogKeyOutcome::Consumed
            }
            "home" => {
                self.selected_all = false;
                self.cursor = 0;
                AiDialogKeyOutcome::Consumed
            }
            "end" => {
                self.selected_all = false;
                self.cursor = self.active_text().chars().count();
                AiDialogKeyOutcome::Consumed
            }
            _ => AiDialogKeyOutcome::PassToIme,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiDialogKeyOutcome {
    Consumed,
    PassToIme,
    Cancel,
    Save,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiInputKeyOutcome {
    Consumed,
    PassToIme,
    CloseBar,
    Submit { text: String, force_ai: bool },
    ConfirmExecute(String),
    InsertIntoShell(String),
}

#[derive(Default)]
pub struct AiAssistantController {
    agent_mode_panes: HashSet<PaneId>,
    pub assistant_drawer_pane: Option<PaneId>,
    pub show_mode_help: bool,
    pub input: String,
    pub cursor: usize,
    pub selected_all: bool,
    pub ime_preedit: Option<String>,
    pub loading_pane: Option<PaneId>,
    pub request_seq: u64,
    pub suggestion: Option<(PaneId, AiSuggestion)>,
    pub error_banner: Option<(PaneId, String)>,
    pub dismissed_errors: HashMap<PaneId, String>,
    pub settings_modal: Option<AiSettingsModal>,
}

impl AiAssistantController {
    pub fn is_agent_mode(&self, pane_id: PaneId) -> bool {
        self.agent_mode_panes.contains(&pane_id)
    }

    pub fn is_input_active_for(&self, pane_id: PaneId) -> bool {
        self.agent_mode_panes.contains(&pane_id) || self.assistant_drawer_pane == Some(pane_id)
    }

    pub fn toggle_agent_mode(&mut self, pane_id: PaneId) {
        if !self.agent_mode_panes.remove(&pane_id) {
            self.agent_mode_panes.insert(pane_id);
        }
        self.ime_preedit = None;
    }

    pub fn set_agent_mode(&mut self, pane_id: PaneId, enabled: bool) {
        if enabled {
            self.agent_mode_panes.insert(pane_id);
        } else {
            self.agent_mode_panes.remove(&pane_id);
            if self.assistant_drawer_pane == Some(pane_id) {
                self.assistant_drawer_pane = None;
            }
        }
        self.ime_preedit = None;
    }

    pub fn toggle_assistant_drawer(&mut self, pane_id: PaneId) {
        if self.assistant_drawer_pane == Some(pane_id) {
            self.assistant_drawer_pane = None;
        } else {
            self.assistant_drawer_pane = Some(pane_id);
        }
        self.ime_preedit = None;
    }

    pub fn clear_overlay_for_pane(&mut self, pane_id: PaneId) {
        if self.suggestion.as_ref().is_some_and(|(p, _)| *p == pane_id) {
            self.suggestion = None;
        }
        if self.error_banner.as_ref().is_some_and(|(p, _)| *p == pane_id) {
            self.error_banner = None;
        }
        if self.loading_pane == Some(pane_id) {
            self.loading_pane = None;
            self.request_seq = self.request_seq.wrapping_add(1);
        }
    }

    pub fn commit_input_text(&mut self, text: &str) {
        self.ime_preedit = None;
        let clean = text.replace(['\r', '\n'], " ");
        if clean.is_empty() {
            return;
        }
        if self.selected_all {
            self.input.clear();
            self.cursor = 0;
            self.selected_all = false;
        }
        let cur = self.cursor.min(self.input.chars().count());
        let byte_idx = char_to_byte(&self.input, cur);
        self.input.insert_str(byte_idx, &clean);
        self.cursor = cur + clean.chars().count();
    }

    pub fn handle_bar_key(
        &mut self,
        pane_id: PaneId,
        key: &str,
        ctrl: bool,
        alt: bool,
        shift: bool,
    ) -> AiInputKeyOutcome {
        if alt {
            return AiInputKeyOutcome::Consumed;
        }

        // If an AI suggestion card is currently awaiting confirmation and the input box is empty:
        if self.input.trim().is_empty()
            && let Some((sug_pane, sug)) = &self.suggestion
            && *sug_pane == pane_id
        {
            match key.to_ascii_lowercase().as_str() {
                "enter" => {
                    if let Some(cmd) = sug.command.clone() {
                        self.suggestion = None;
                        return AiInputKeyOutcome::ConfirmExecute(cmd);
                    }
                }
                "tab" => {
                    if let Some(cmd) = sug.command.clone() {
                        self.suggestion = None;
                        return AiInputKeyOutcome::InsertIntoShell(cmd);
                    }
                }
                "escape" => {
                    self.suggestion = None;
                    return AiInputKeyOutcome::Consumed;
                }
                _ => {}
            }
        }

        if ctrl {
            if key.eq_ignore_ascii_case("a") {
                let len = self.input.chars().count();
                self.cursor = len;
                self.selected_all = len > 0;
                return AiInputKeyOutcome::Consumed;
            }
            if key.eq_ignore_ascii_case("u") {
                self.input.clear();
                self.cursor = 0;
                self.selected_all = false;
                return AiInputKeyOutcome::Consumed;
            }
            return AiInputKeyOutcome::Consumed;
        }

        match key.to_ascii_lowercase().as_str() {
            "escape" => {
                if self.loading_pane == Some(pane_id) || self.suggestion.is_some() || self.error_banner.is_some() {
                    self.clear_overlay_for_pane(pane_id);
                    AiInputKeyOutcome::Consumed
                } else if !self.input.is_empty() {
                    self.input.clear();
                    self.cursor = 0;
                    self.selected_all = false;
                    AiInputKeyOutcome::Consumed
                } else {
                    self.assistant_drawer_pane = None;
                    self.agent_mode_panes.remove(&pane_id);
                    AiInputKeyOutcome::CloseBar
                }
            }
            "enter" => {
                let submitted = self.input.trim().to_string();
                self.input.clear();
                self.cursor = 0;
                self.selected_all = false;
                if submitted.is_empty() {
                    AiInputKeyOutcome::Consumed
                } else {
                    let force_ai = shift || self.assistant_drawer_pane == Some(pane_id);
                    AiInputKeyOutcome::Submit {
                        text: submitted,
                        force_ai,
                    }
                }
            }
            "backspace" => {
                if self.selected_all {
                    self.input.clear();
                    self.cursor = 0;
                    self.selected_all = false;
                } else if self.cursor > 0 {
                    let start = char_to_byte(&self.input, self.cursor - 1);
                    let end = char_to_byte(&self.input, self.cursor);
                    self.input.replace_range(start..end, "");
                    self.cursor -= 1;
                }
                AiInputKeyOutcome::Consumed
            }
            "delete" => {
                let len = self.input.chars().count();
                if self.selected_all {
                    self.input.clear();
                    self.cursor = 0;
                    self.selected_all = false;
                } else if self.cursor < len {
                    let start = char_to_byte(&self.input, self.cursor);
                    let end = char_to_byte(&self.input, self.cursor + 1);
                    self.input.replace_range(start..end, "");
                }
                AiInputKeyOutcome::Consumed
            }
            "left" | "arrowleft" => {
                self.selected_all = false;
                self.cursor = self.cursor.saturating_sub(1);
                AiInputKeyOutcome::Consumed
            }
            "right" | "arrowright" => {
                let len = self.input.chars().count();
                self.selected_all = false;
                self.cursor = (self.cursor + 1).min(len);
                AiInputKeyOutcome::Consumed
            }
            "home" => {
                self.selected_all = false;
                self.cursor = 0;
                AiInputKeyOutcome::Consumed
            }
            "end" => {
                self.selected_all = false;
                self.cursor = self.input.chars().count();
                AiInputKeyOutcome::Consumed
            }
            _ => AiInputKeyOutcome::PassToIme,
        }
    }
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len())
}

/// Renders the Alibaba Cloud ECS Workbench-style "AI Agent 模式说明" popover card.
pub fn render_ai_mode_help_popover(cx: &mut Context<WmuxApp>) -> impl IntoElement {
    div()
        .id("ai-mode-help-popover")
        .absolute()
        .top(px(28.0))
        .right(px(12.0))
        .w(px(372.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(Theme::bg_modal())
        .border_1()
        .border_color(Theme::border_kbd())
        .flex()
        .flex_col()
        .gap(px(8.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .font_family("Microsoft YaHei UI")
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Theme::text_primary())
                        .child("AI Agent 模式说明"),
                )
                .child(
                    div()
                        .id("btn-close-ai-help")
                        .cursor_pointer()
                        .px(px(4.0))
                        .text_xs()
                        .text_color(Theme::text_muted())
                        .hover(|s| s.text_color(Theme::text_primary()))
                        .child("×")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.ai.show_mode_help = false;
                            cx.notify();
                        })),
                ),
        )
        .child(
            div()
                .font_family("Microsoft YaHei UI")
                .text_xs()
                .text_color(Theme::text_secondary())
                .child("在此模式下，您可以使用自然语言描述需求，AI 将结合当前目录与终端上下文生成相应命令供您确认执行。"),
        )
        .child(
            div()
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(Theme::bg_card())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .font_family("Microsoft YaHei UI")
                .text_xs()
                .text_color(Theme::text_secondary())
                .child("• 输入「查看当前目录下的所有文件」，按回车")
                .child("• AI 生成命令（如 Get-ChildItem -Force / ls -la）")
                .child("• 按 Enter 确认执行，或按 Tab 填入终端编辑"),
        )
        .child(
            div()
                .font_family("Microsoft YaHei UI")
                .text_xs()
                .text_color(Theme::text_secondary())
                .child("您也可以直接输入常规 Shell 命令并回车，系统会自动识别并直接执行。"),
        )
        .child(
            div()
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(Theme::bg_card_active())
                .border_1()
                .border_color(Theme::border_subtle())
                .font_family("Microsoft YaHei UI")
                .text_xs()
                .text_color(Theme::status_waiting())
                .child("可按 Shift + Enter 强制触发 AI Agent 交互，输入内容会被强制识别为自然语言。"),
        )
}

/// Renders the bottom AI interaction bar, suggestion confirmation card, and `💡` error diagnosis hint
/// inside the active terminal pane.
pub fn render_pane_ai_footer(
    pane_id: PaneId,
    ai: &AiAssistantController,
    ai_cfg: &AiConfig,
    detected_error: Option<&DetectedTerminalError>,
    mono_font: &str,
    cursor_visible: bool,
    cx: &mut Context<WmuxApp>,
) -> impl IntoElement {
    let is_agent = ai.is_agent_mode(pane_id);
    let is_drawer = ai.assistant_drawer_pane == Some(pane_id);
    let is_input_open = is_agent || is_drawer;
    let is_loading = ai.loading_pane == Some(pane_id);
    let suggestion = ai
        .suggestion
        .as_ref()
        .filter(|(p, _)| *p == pane_id)
        .map(|(_, s)| s.clone());
    let err_banner = ai
        .error_banner
        .as_ref()
        .filter(|(p, _)| *p == pane_id)
        .map(|(_, msg)| msg.clone());

    let show_error_bulb = detected_error.filter(|det| {
        ai.dismissed_errors
            .get(&pane_id)
            .map(String::as_str)
            != Some(det.summary_line.as_str())
    });

    div()
        .w_full()
        .flex()
        .flex_col()
        .bg(Theme::bg_sidebar())
        .border_t_1()
        .border_color(Theme::border_subtle())
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        // 1. `💡` Terminal Error Detection Banner
        .when_some(show_error_bulb.cloned(), |el, det| {
            let err_summary = det.summary_line.clone();
            let err_summary_dismiss = det.summary_line.clone();
            let snippet = det.context_snippet.clone();
            el.child(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(5.0))
                    .bg(Theme::bg_card())
                    .border_b_1()
                    .border_color(Theme::border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .font_family("Microsoft YaHei UI")
                            .text_xs()
                            .child(div().text_color(Theme::status_waiting()).child("💡"))
                            .child(
                                div()
                                    .text_color(Theme::text_secondary())
                                    .whitespace_nowrap()
                                    .child(format!("检测到命令异常: {err_summary}")),
                            ),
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
                                    .id(SharedString::from(format!("btn-ai-diag-{pane_id}")))
                                    .px(px(8.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .bg(Theme::bg_card_active())
                                    .border_1()
                                    .border_color(Theme::accent_blue())
                                    .hover(|s| s.bg(Theme::accent_blue()).text_color(Theme::bg_canvas()))
                                    .font_family("Microsoft YaHei UI")
                                    .text_xs()
                                    .text_color(Theme::accent_blue())
                                    .child("✦ AI 诊断修复")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.diagnose_pane_error(
                                            pane_id,
                                            err_summary.clone(),
                                            snippet.clone(),
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("btn-ai-diag-close-{pane_id}")))
                                    .px(px(4.0))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(Theme::text_muted())
                                    .hover(|s| s.text_color(Theme::text_primary()))
                                    .child("×")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.ai
                                            .dismissed_errors
                                            .insert(pane_id, err_summary_dismiss.clone());
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
        })
        // 2. Error banner from AI API call
        .when_some(err_banner, |el, msg| {
            el.child(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(6.0))
                    .bg(Theme::bg_card())
                    .border_b_1()
                    .border_color(Theme::status_error())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .font_family("Microsoft YaHei UI")
                    .text_xs()
                    .child(div().text_color(Theme::status_error()).child(msg))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id("btn-open-ai-cfg-from-err")
                                    .px(px(8.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .bg(Theme::bg_card_active())
                                    .text_color(Theme::accent_blue())
                                    .child("⚙ AI 设置")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_ai_settings(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-dismiss-ai-err")
                                    .px(px(4.0))
                                    .cursor_pointer()
                                    .text_color(Theme::text_muted())
                                    .child("×")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.ai.error_banner = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
        })
        // 3. Loading indicator
        .when(is_loading, |el| {
            el.child(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(6.0))
                    .bg(Theme::bg_card())
                    .border_b_1()
                    .border_color(Theme::border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .font_family("Microsoft YaHei UI")
                    .text_xs()
                    .child(
                        div()
                            .text_color(Theme::accent_blue())
                            .child(format!("✦ AI ({}) 正在分析意图与生成建议命令...", ai_cfg.model)),
                    )
                    .child(
                        div()
                            .id("btn-cancel-ai-req")
                            .cursor_pointer()
                            .text_color(Theme::text_muted())
                            .hover(|s| s.text_color(Theme::status_error()))
                            .child("取消 (Esc)")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.ai.clear_overlay_for_pane(pane_id);
                                cx.notify();
                            })),
                    ),
            )
        })
        // 4. AI Suggestion & Command Confirmation Card
        .when_some(suggestion, |el, sug| {
            let (risk_label, risk_color) = match sug.risk {
                RiskLevel::Safe => (None, Theme::status_completed()),
                RiskLevel::Caution => (Some("⚠ 请核对参数后执行"), Theme::status_waiting()),
                RiskLevel::Destructive => (Some("⚠ 高危命令：请确认影响范围"), Theme::status_error()),
            };
            let cmd_for_exec = sug.command.clone();
            let cmd_for_fill = sug.command.clone();
            let cmd_for_copy = sug.command.clone();
            let mono = SharedString::from(mono_font.to_string());

            el.child(
                div()
                    .w_full()
                    .p(px(10.0))
                    .bg(Theme::bg_card())
                    .border_b_1()
                    .border_color(Theme::border_focus())
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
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
                                    .font_family("Microsoft YaHei UI")
                                    .text_xs()
                                    .child(
                                        div()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(Theme::accent_blue())
                                            .child(format!("✦ {}", sug.intent)),
                                    )
                                    .when_some(risk_label, |r_el, label| {
                                        r_el.child(
                                            div()
                                                .px(px(6.0))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(Theme::bg_sidebar())
                                                .text_color(risk_color)
                                                .child(label),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .id("btn-close-ai-sug")
                                    .cursor_pointer()
                                    .px(px(4.0))
                                    .text_xs()
                                    .text_color(Theme::text_muted())
                                    .hover(|s| s.text_color(Theme::text_primary()))
                                    .child("×")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.ai.suggestion = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .font_family("Microsoft YaHei UI")
                            .text_xs()
                            .text_color(Theme::text_secondary())
                            .child(sug.explanation),
                    )
                    .when_some(sug.command, |c_el, cmd_text| {
                        c_el.child(
                            div()
                                .p(px(8.0))
                                .rounded(px(6.0))
                                .bg(Theme::bg_canvas())
                                .border_1()
                                .border_color(Theme::border_subtle())
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .font_family(mono)
                                        .text_xs()
                                        .text_color(Theme::status_waiting())
                                        .child(cmd_text),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .when_some(cmd_for_exec, |b_el, exec_cmd| {
                                            b_el.child(
                                                div()
                                                    .id("btn-ai-exec")
                                                    .px(px(8.0))
                                                    .py(px(3.0))
                                                    .rounded(px(4.0))
                                                    .cursor_pointer()
                                                    .bg(Theme::accent_blue())
                                                    .font_family("Microsoft YaHei UI")
                                                    .text_xs()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(Theme::bg_canvas())
                                                    .child("▶ 确认执行 (Enter)")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.ai.suggestion = None;
                                                        this.send_command_to_pane(
                                                            pane_id,
                                                            &exec_cmd,
                                                            true,
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        })
                                        .when_some(cmd_for_fill, |b_el, fill_cmd| {
                                            b_el.child(
                                                div()
                                                    .id("btn-ai-fill")
                                                    .px(px(8.0))
                                                    .py(px(3.0))
                                                    .rounded(px(4.0))
                                                    .cursor_pointer()
                                                    .bg(Theme::bg_card_active())
                                                    .hover(|s| s.bg(Theme::bg_card_hover()))
                                                    .font_family("Microsoft YaHei UI")
                                                    .text_xs()
                                                    .text_color(Theme::text_primary())
                                                    .child("⇥ 填入终端 (Tab)")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.ai.suggestion = None;
                                                        this.ai.set_agent_mode(pane_id, false);
                                                        this.send_command_to_pane(
                                                            pane_id,
                                                            &fill_cmd,
                                                            false,
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        })
                                        .when_some(cmd_for_copy, |b_el, copy_cmd| {
                                            b_el.child(
                                                div()
                                                    .id("btn-ai-copy")
                                                    .px(px(7.0))
                                                    .py(px(3.0))
                                                    .rounded(px(4.0))
                                                    .cursor_pointer()
                                                    .bg(Theme::bg_card_active())
                                                    .hover(|s| s.bg(Theme::bg_card_hover()))
                                                    .font_family("Microsoft YaHei UI")
                                                    .text_xs()
                                                    .text_color(Theme::text_secondary())
                                                    .child("复制")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.copy_text_with_toast(
                                                            copy_cmd.clone(),
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        }),
                                ),
                        )
                    }),
            )
        })
        // 5. Active AI Agent / Command Assistant Input Bar OR Compact Shortcut Hint Footer
        .child(if is_input_open {
            let cur = ai.cursor.min(ai.input.chars().count());
            let byte_idx = char_to_byte(&ai.input, cur);
            let before = ai.input[..byte_idx].to_string();
            let after = ai.input[byte_idx..].to_string();
            let preedit = ai.ime_preedit.clone().unwrap_or_default();
            let placeholder = if is_drawer {
                "输入问题或意图（如：查看占用 8080 端口的进程），Enter 发送，Esc 关闭..."
            } else {
                "输入自然语言需求生成命令，或直接输入常规命令执行（Shift+Enter 强制 AI）..."
            };
            let badge_text = if is_drawer { "💡 命令助手" } else { "✦ Agent" };

            div()
                .w_full()
                .px(px(10.0))
                .py(px(6.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(Theme::bg_card_active())
                        .border_1()
                        .border_color(Theme::accent_blue())
                        .font_family("Microsoft YaHei UI")
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Theme::accent_blue())
                        .child(badge_text),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(5.0))
                        .bg(if ai.selected_all {
                            Theme::selection_bg()
                        } else {
                            Theme::bg_canvas()
                        })
                        .border_1()
                        .border_color(Theme::border_focus())
                        .flex()
                        .flex_row()
                        .items_center()
                        .font_family("Microsoft YaHei UI")
                        .text_xs()
                        .when(ai.input.is_empty() && preedit.is_empty(), |el| {
                            el.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .when(cursor_visible, |c| {
                                        c.child(
                                            div()
                                                .w(px(2.0))
                                                .h(px(14.0))
                                                .mr(px(2.0))
                                                .bg(Theme::accent_blue()),
                                        )
                                    })
                                    .child(div().text_color(Theme::text_muted()).child(placeholder)),
                            )
                        })
                        .when(!ai.input.is_empty() || !preedit.is_empty(), |el| {
                            el.child(div().text_color(Theme::text_primary()).child(before))
                                .when(!preedit.is_empty(), |p_el| {
                                    p_el.child(
                                        div()
                                            .px(px(2.0))
                                            .bg(Theme::bg_card_active())
                                            .text_color(Theme::accent_blue())
                                            .child(preedit),
                                    )
                                })
                                .when(cursor_visible, |c| {
                                    c.child(div().w(px(2.0)).h(px(14.0)).bg(Theme::accent_blue()))
                                })
                                .child(div().text_color(Theme::text_primary()).child(after))
                        }),
                )
                .child(
                    div()
                        .id("btn-ai-submit")
                        .flex_shrink_0()
                        .px(px(9.0))
                        .py(px(4.0))
                        .rounded(px(5.0))
                        .cursor_pointer()
                        .bg(Theme::accent_blue())
                        .font_family("Microsoft YaHei UI")
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Theme::bg_canvas())
                        .child("发送")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let text = this.ai.input.trim().to_string();
                            if !text.is_empty() {
                                this.ai.input.clear();
                                this.ai.cursor = 0;
                                this.ai.selected_all = false;
                                this.submit_ai_bar_input(pane_id, text, true, cx);
                            }
                        })),
                )
                .into_any_element()
        } else {
            // Subtle Alibaba Cloud ECS-style bottom shortcut bar
            div()
                .w_full()
                .px(px(10.0))
                .py(px(3.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .font_family("Microsoft YaHei UI")
                .text_xs()
                .text_color(Theme::text_muted())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child(
                            div()
                                .id(SharedString::from(format!("hint-ai-mode-{pane_id}")))
                                .cursor_pointer()
                                .hover(|s| s.text_color(Theme::accent_blue()))
                                .child("Ctrl+Shift+I 切换 AI 终端模式")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.ai.toggle_agent_mode(pane_id);
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("hint-ai-assist-{pane_id}")))
                                .cursor_pointer()
                                .hover(|s| s.text_color(Theme::accent_blue()))
                                .child("Ctrl+Shift+Y 唤出命令助手")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.ai.toggle_assistant_drawer(pane_id);
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("hint-ai-cfg-{pane_id}")))
                        .cursor_pointer()
                        .hover(|s| s.text_color(Theme::text_primary()))
                        .child(if ai_cfg.is_ready() {
                            format!("AI: {}", ai_cfg.model)
                        } else {
                            "⚙ 配置 AI 模型".to_string()
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_ai_settings(cx);
                        })),
                )
                .into_any_element()
        })
}

/// Renders the modal dialog for configuring OpenAI-compatible AI endpoints (Bailian Qwen, DeepSeek, OpenAI, Ollama).
pub fn render_ai_settings_modal(
    modal: &AiSettingsModal,
    current_cfg: &AiConfig,
    cursor_visible: bool,
    cx: &mut Context<WmuxApp>,
) -> impl IntoElement {
    let render_field = |id: &'static str,
                        label: &'static str,
                        value: &str,
                        field: AiSettingsField,
                        masked: bool,
                        cx: &mut Context<WmuxApp>| {
        let is_active = modal.active_field == field;
        let shown: String = if masked && !value.is_empty() {
            "•".repeat(value.chars().count().min(36))
        } else {
            value.to_string()
        };
        let cur = if is_active {
            modal.cursor.min(shown.chars().count())
        } else {
            shown.chars().count()
        };
        let b_idx = char_to_byte(&shown, cur);
        let before = shown[..b_idx].to_string();
        let after = shown[b_idx..].to_string();

        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .font_family("Microsoft YaHei UI")
                    .text_xs()
                    .text_color(Theme::text_secondary())
                    .child(label),
            )
            .child(
                div()
                    .id(id)
                    .w_full()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .bg(if is_active && modal.selected_all {
                        Theme::selection_bg()
                    } else {
                        Theme::bg_canvas()
                    })
                    .border_1()
                    .border_color(if is_active {
                        Theme::border_focus()
                    } else {
                        Theme::border_subtle()
                    })
                    .flex()
                    .flex_row()
                    .items_center()
                    .text_xs()
                    .text_color(Theme::text_primary())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(m) = &mut this.ai.settings_modal {
                            m.set_field(field);
                            cx.notify();
                        }
                    }))
                    .child(before)
                    .when(is_active && cursor_visible, |el| {
                        el.child(div().w(px(2.0)).h(px(14.0)).bg(Theme::accent_blue()))
                    })
                    .child(after),
            )
    };

    div()
        .id("ai-settings-backdrop")
        .absolute()
        .inset_0()
        .bg(Theme::overlay_backdrop())
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_ai_settings(window, cx);
            }),
        )
        .child(
            div()
                .id("ai-settings-card")
                .w(px(500.0))
                .p(px(18.0))
                .rounded(px(10.0))
                .bg(Theme::bg_modal())
                .border_1()
                .border_color(Theme::border_kbd())
                .flex()
                .flex_col()
                .gap(px(12.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .font_family("Microsoft YaHei UI")
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Theme::text_primary())
                                .child("✦ AI 终端意图助手配置（兼容 OpenAI 协议）"),
                        )
                        .child(
                            div()
                                .id("btn-close-ai-settings")
                                .cursor_pointer()
                                .px(px(6.0))
                                .text_color(Theme::text_muted())
                                .hover(|s| s.text_color(Theme::text_primary()))
                                .child("×")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_ai_settings(window, cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.0))
                        .children(AI_PROVIDER_PRESETS.iter().enumerate().map(
                            |(idx, (name, url, model_name))| {
                                let u = (*url).to_string();
                                let m = (*model_name).to_string();
                                div()
                                    .id(SharedString::from(format!("ai-preset-{idx}")))
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .cursor_pointer()
                                    .bg(Theme::bg_card())
                                    .border_1()
                                    .border_color(Theme::border_subtle())
                                    .hover(|s| {
                                        s.bg(Theme::bg_card_active())
                                            .border_color(Theme::accent_blue())
                                    })
                                    .font_family("Microsoft YaHei UI")
                                    .text_xs()
                                    .text_color(Theme::accent_blue())
                                    .child(*name)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(modal) = &mut this.ai.settings_modal {
                                            modal.apply_preset(&u, &m);
                                            cx.notify();
                                        }
                                    }))
                            },
                        )),
                )
                .child(render_field(
                    "ai-field-url",
                    "接口地址 (Base URL)",
                    &modal.base_url,
                    AiSettingsField::BaseUrl,
                    false,
                    cx,
                ))
                .child(render_field(
                    "ai-field-model",
                    "模型名称 (Model)",
                    &modal.model,
                    AiSettingsField::Model,
                    false,
                    cx,
                ))
                .child(render_field(
                    "ai-field-key",
                    "API Key（留空则自动读取环境变量 WMUX_AI_API_KEY / DASHSCOPE_API_KEY / OPENAI_API_KEY）",
                    &modal.api_key,
                    AiSettingsField::ApiKey,
                    !modal.reveal_key,
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .font_family("Microsoft YaHei UI")
                        .text_xs()
                        .text_color(Theme::text_muted())
                        .child(format!("当前生效密钥状态: {}", current_cfg.masked_api_key()))
                        .child(
                            div()
                                .id("btn-toggle-reveal-key")
                                .cursor_pointer()
                                .text_color(Theme::accent_blue())
                                .child(if modal.reveal_key {
                                    "隐藏密钥"
                                } else {
                                    "显示明文"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(m) = &mut this.ai.settings_modal {
                                        m.reveal_key = !m.reveal_key;
                                        cx.notify();
                                    }
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            div()
                                .id("btn-cancel-ai-cfg")
                                .px(px(12.0))
                                .py(px(5.0))
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card())
                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                .font_family("Microsoft YaHei UI")
                                .text_xs()
                                .text_color(Theme::text_secondary())
                                .child("取消 (Esc)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_ai_settings(window, cx);
                                })),
                        )
                        .child(
                            div()
                                .id("btn-save-ai-cfg")
                                .px(px(14.0))
                                .py(px(5.0))
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .bg(Theme::accent_blue())
                                .font_family("Microsoft YaHei UI")
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Theme::bg_canvas())
                                .child("保存配置 (Enter)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_ai_settings_modal(window, cx);
                                })),
                        ),
                ),
        )
}
