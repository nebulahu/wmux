use crate::ai::{
    AI_PROVIDER_PRESETS, ChatMessage, DetectedTerminalError, MarkdownSegment, RiskLevel, ToolCall,
    split_markdown_segments,
};
use crate::config::AiConfig;
use crate::ui::app_view::WmuxApp;
use crate::ui::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, CursorStyle, FontWeight, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::oneshot;
use wmux_protocol::model::{PaneId, PaneInfo, WorkspaceId};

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
    pub auto_approve_safe: bool,
    pub sidebar_width: u16,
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
            auto_approve_safe: cfg.auto_approve_safe,
            sidebar_width: cfg.sidebar_width,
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
            auto_approve_safe: self.auto_approve_safe,
            sidebar_width: self.sidebar_width.clamp(280, 640),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandWaitMode {
    Completion,
    Startup,
}

impl CommandWaitMode {
    pub fn from_arg(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("startup") => Self::Startup,
            _ => Self::Completion,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Completion => "等待完成",
            Self::Startup => "常驻启动观察",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandInterruptKind {
    SkipWait,
    SendCtrlC,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStepStatus {
    Running,
    AwaitingApproval,
    Completed,
    Rejected,
    Error,
}

#[derive(Debug, Clone)]
pub enum AgentDisplayItem {
    UserBubble {
        prompt: String,
        attached_screen: bool,
    },
    AssistantBubble {
        id: u64,
        reasoning: String,
        reasoning_expanded: bool,
        content: String,
        streaming: bool,
    },
    ToolStep {
        call_id: String,
        name: String,
        summary: String,
        status: ToolStepStatus,
        output_preview: Option<String>,
        expanded: bool,
    },
    SystemNotice {
        text: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone)]
pub struct ToolExecutionQueue {
    pub run_id: u64,
    pub auto_steps_used: usize,
    pub tools_downgraded: bool,
    pub pending_calls: VecDeque<ToolCall>,
    pub approved_current: bool,
}

#[derive(Debug, Clone)]
pub enum ApprovalTarget {
    RunCommand {
        pane_id: PaneId,
        pane_label: String,
        command: String,
        wait_mode: CommandWaitMode,
        risk: RiskLevel,
    },
    ReadPath {
        resolved_path: PathBuf,
        reason: String,
        risk: RiskLevel,
    },
}

#[derive(Debug, Clone)]
pub enum PendingAgentAction {
    Approval {
        call_id: String,
        target: ApprovalTarget,
        queue: ToolExecutionQueue,
    },
    StepLimitPause {
        steps_executed: usize,
        tools_downgraded: bool,
    },
}

pub enum ActiveRunPhase {
    StreamingLlm,
    WaitingCommand {
        pane_id: PaneId,
        command: String,
        wait_mode: CommandWaitMode,
        interrupt_tx: Option<oneshot::Sender<CommandInterruptKind>>,
    },
}

pub struct ActiveAgentRun {
    pub run_id: u64,
    pub cancel_flag: Arc<AtomicBool>,
    pub phase: ActiveRunPhase,
}

#[derive(Default)]
pub struct WorkspaceAgentSession {
    pub messages: Vec<ChatMessage>,
    pub display_items: Vec<AgentDisplayItem>,
    pub pending_action: Option<PendingAgentAction>,
    pub active_run: Option<ActiveAgentRun>,
    pub attach_screen: bool,
    pub next_item_id: u64,
}

impl WorkspaceAgentSession {
    pub fn alloc_item_id(&mut self) -> u64 {
        self.next_item_id = self.next_item_id.wrapping_add(1);
        self.next_item_id
    }

    pub fn is_running(&self) -> bool {
        self.active_run.is_some()
    }

    pub fn cancel_active_run(&mut self) -> bool {
        if let Some(mut run) = self.active_run.take() {
            run.cancel_flag.store(true, Ordering::Relaxed);
            if let ActiveRunPhase::WaitingCommand { interrupt_tx, .. } = &mut run.phase
                && let Some(tx) = interrupt_tx.take()
            {
                let _ = tx.send(CommandInterruptKind::SkipWait);
            }
            for item in self.display_items.iter_mut().rev() {
                match item {
                    AgentDisplayItem::AssistantBubble { streaming, .. } if *streaming => {
                        *streaming = false;
                    }
                    AgentDisplayItem::ToolStep { status, .. }
                        if *status == ToolStepStatus::Running =>
                    {
                        *status = ToolStepStatus::Rejected;
                    }
                    _ => {}
                }
            }
            return true;
        }
        false
    }

    pub fn reset_conversation(&mut self) {
        let _ = self.cancel_active_run();
        self.messages.clear();
        self.display_items.clear();
        self.pending_action = None;
    }

    pub fn update_tool_step(
        &mut self,
        call_id: &str,
        status: ToolStepStatus,
        output_preview: Option<String>,
    ) {
        for item in self.display_items.iter_mut().rev() {
            if let AgentDisplayItem::ToolStep {
                call_id: cid,
                status: st,
                output_preview: out,
                ..
            } = item
                && cid == call_id
            {
                *st = status;
                if output_preview.is_some() {
                    *out = output_preview;
                }
                return;
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiSidebarKeyOutcome {
    Consumed,
    PassToIme,
    UnfocusToTerminal,
    SubmitPrompt(String),
    ApprovePending,
    FillCommandToTerminal,
    RejectPending,
    ContinueStepLimit,
    StopActiveRun,
}

pub struct AiAssistantController {
    pub sidebar_open: bool,
    pub input_focused: bool,
    pub sidebar_width: f32,
    /// `(start_mouse_x, start_sidebar_width)` when dragging the left resize border.
    pub resizing_sidebar: Option<(f32, f32)>,
    pub input: String,
    pub cursor: usize,
    pub selected_all: bool,
    pub ime_preedit: Option<String>,
    pub run_seq: u64,
    pub sessions: HashMap<WorkspaceId, WorkspaceAgentSession>,
    pub busy_panes: HashSet<PaneId>,
    pub dismissed_errors: HashMap<PaneId, String>,
    pub settings_modal: Option<AiSettingsModal>,
    pub scroll_handle: ScrollHandle,
}

impl Default for AiAssistantController {
    fn default() -> Self {
        Self::new(380)
    }
}

impl AiAssistantController {
    pub fn new(initial_width: u16) -> Self {
        Self {
            sidebar_open: false,
            input_focused: false,
            sidebar_width: (initial_width.clamp(280, 640)) as f32,
            resizing_sidebar: None,
            input: String::new(),
            cursor: 0,
            selected_all: false,
            ime_preedit: None,
            run_seq: 0,
            sessions: HashMap::new(),
            busy_panes: HashSet::new(),
            dismissed_errors: HashMap::new(),
            settings_modal: None,
            scroll_handle: ScrollHandle::new(),
        }
    }

    pub fn next_run_id(&mut self) -> u64 {
        self.run_seq = self.run_seq.wrapping_add(1);
        self.run_seq
    }

    pub fn session(&self, ws_id: WorkspaceId) -> Option<&WorkspaceAgentSession> {
        self.sessions.get(&ws_id)
    }

    pub fn session_mut(&mut self, ws_id: WorkspaceId) -> &mut WorkspaceAgentSession {
        self.sessions.entry(ws_id).or_default()
    }

    pub fn toggle_sidebar(&mut self) {
        if !self.sidebar_open {
            self.sidebar_open = true;
            self.input_focused = true;
        } else if !self.input_focused {
            self.input_focused = true;
        } else {
            self.sidebar_open = false;
            self.input_focused = false;
        }
        self.ime_preedit = None;
    }

    pub fn open_and_focus(&mut self) {
        self.sidebar_open = true;
        self.input_focused = true;
        self.ime_preedit = None;
    }

    pub fn unfocus_input(&mut self) {
        self.input_focused = false;
        self.ime_preedit = None;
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

    pub fn handle_sidebar_key(
        &mut self,
        active_ws: Option<WorkspaceId>,
        key: &str,
        ctrl: bool,
        alt: bool,
        _shift: bool,
    ) -> AiSidebarKeyOutcome {
        if alt {
            return AiSidebarKeyOutcome::Consumed;
        }

        let is_running = active_ws
            .and_then(|ws| self.sessions.get(&ws))
            .is_some_and(|s| s.is_running());
        let pending_kind = active_ws
            .and_then(|ws| self.sessions.get(&ws))
            .and_then(|s| s.pending_action.as_ref())
            .map(|p| match p {
                PendingAgentAction::Approval {
                    target: ApprovalTarget::RunCommand { .. },
                    ..
                } => (true, true),
                PendingAgentAction::Approval {
                    target: ApprovalTarget::ReadPath { .. },
                    ..
                } => (true, false),
                PendingAgentAction::StepLimitPause { .. } => (false, false),
            });

        // When the input box is empty and a confirmation card is waiting, bind Enter / Tab / Esc!
        if self.input.trim().is_empty()
            && let Some((is_approval, is_cmd)) = pending_kind
        {
            match key.to_ascii_lowercase().as_str() {
                "enter" => {
                    return if is_approval {
                        AiSidebarKeyOutcome::ApprovePending
                    } else {
                        AiSidebarKeyOutcome::ContinueStepLimit
                    };
                }
                "tab" if is_approval && is_cmd => {
                    return AiSidebarKeyOutcome::FillCommandToTerminal;
                }
                "escape" => {
                    return AiSidebarKeyOutcome::RejectPending;
                }
                _ => {}
            }
        }

        if ctrl {
            if key.eq_ignore_ascii_case("a") {
                let len = self.input.chars().count();
                self.cursor = len;
                self.selected_all = len > 0;
                return AiSidebarKeyOutcome::Consumed;
            }
            if key.eq_ignore_ascii_case("u") {
                self.input.clear();
                self.cursor = 0;
                self.selected_all = false;
                return AiSidebarKeyOutcome::Consumed;
            }
            if key.eq_ignore_ascii_case("c") && is_running && self.input.is_empty() {
                return AiSidebarKeyOutcome::StopActiveRun;
            }
            return AiSidebarKeyOutcome::Consumed;
        }

        match key.to_ascii_lowercase().as_str() {
            "escape" => {
                if is_running {
                    AiSidebarKeyOutcome::StopActiveRun
                } else if !self.input.is_empty() {
                    self.input.clear();
                    self.cursor = 0;
                    self.selected_all = false;
                    AiSidebarKeyOutcome::Consumed
                } else {
                    self.input_focused = false;
                    AiSidebarKeyOutcome::UnfocusToTerminal
                }
            }
            "enter" => {
                let submitted = self.input.trim().to_string();
                self.input.clear();
                self.cursor = 0;
                self.selected_all = false;
                if submitted.is_empty() || is_running {
                    AiSidebarKeyOutcome::Consumed
                } else {
                    AiSidebarKeyOutcome::SubmitPrompt(submitted)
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
                AiSidebarKeyOutcome::Consumed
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
                AiSidebarKeyOutcome::Consumed
            }
            "left" | "arrowleft" => {
                self.selected_all = false;
                self.cursor = self.cursor.saturating_sub(1);
                AiSidebarKeyOutcome::Consumed
            }
            "right" | "arrowright" => {
                let len = self.input.chars().count();
                self.selected_all = false;
                self.cursor = (self.cursor + 1).min(len);
                AiSidebarKeyOutcome::Consumed
            }
            "home" => {
                self.selected_all = false;
                self.cursor = 0;
                AiSidebarKeyOutcome::Consumed
            }
            "end" => {
                self.selected_all = false;
                self.cursor = self.input.chars().count();
                AiSidebarKeyOutcome::Consumed
            }
            _ => AiSidebarKeyOutcome::PassToIme,
        }
    }
}

/// Extracts only the newly printed terminal lines produced after `before` snapshot.
pub fn extract_incremental_pane_output(before: &str, after: &str) -> String {
    fn trim_trailing_empty(s: &str) -> Vec<&str> {
        let mut v: Vec<&str> = s.lines().map(str::trim_end).collect();
        while v.last().is_some_and(|l| l.is_empty()) {
            v.pop();
        }
        v
    }

    let b_lines = trim_trailing_empty(before);
    let a_lines = trim_trailing_empty(after);
    if a_lines.is_empty() {
        return "(无终端文本输出)".to_string();
    }
    if b_lines.is_empty() {
        return a_lines.join("\n");
    }

    // Ignore the final line of `before` because it was the idle prompt into which the command was typed!
    let anchor_source = if b_lines.len() > 1 {
        &b_lines[..b_lines.len() - 1]
    } else {
        &b_lines[..]
    };
    let anchor_len = anchor_source.len().min(6);
    if anchor_len > 0 {
        let anchor = &anchor_source[anchor_source.len() - anchor_len..];
        // Search from bottom of `a_lines` for the anchor slice.
        if a_lines.len() >= anchor_len {
            for pos in (0..=a_lines.len() - anchor_len).rev() {
                if &a_lines[pos..pos + anchor_len] == anchor {
                    let delta = &a_lines[pos + anchor_len..];
                    if !delta.is_empty() {
                        return delta.join("\n");
                    }
                    break;
                }
            }
        }
    }

    // Fallback: return tail lines of `after`.
    let start = a_lines.len().saturating_sub(40);
    a_lines[start..].join("\n")
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len())
}

/// Renders the lightweight `💡 检测到命令异常` banner at the bottom of a terminal pane when an error
/// is detected. Pure Shell input remains completely untouched.
pub fn render_pane_error_banner(
    pane_id: PaneId,
    ai: &AiAssistantController,
    detected_error: Option<&DetectedTerminalError>,
    cx: &mut Context<WmuxApp>,
) -> Option<gpui::AnyElement> {
    let det = detected_error.filter(|det| {
        ai.dismissed_errors.get(&pane_id).map(String::as_str) != Some(det.summary_line.as_str())
    })?;

    let err_summary = det.summary_line.clone();
    let err_summary_dismiss = det.summary_line.clone();
    let snippet = det.context_snippet.clone();

    Some(
        div()
            .w_full()
            .px(px(10.0))
            .py(px(5.0))
            .bg(Theme::bg_card())
            .border_t_1()
            .border_color(Theme::border_subtle())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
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
            )
            .into_any_element(),
    )
}

/// Renders the unified, resizable right-hand AI Workspace Agent sidebar.
#[allow(clippy::too_many_arguments)]
pub fn render_ai_sidebar(
    ws_id: Option<WorkspaceId>,
    ws_name: Option<&str>,
    active_pane: Option<&PaneInfo>,
    ai: &AiAssistantController,
    ai_cfg: &AiConfig,
    mono_font: &str,
    cursor_visible: bool,
    cx: &mut Context<WmuxApp>,
) -> impl IntoElement {
    let width = ai.sidebar_width.clamp(280.0, 640.0);
    let session = ws_id.and_then(|id| ai.session(id));
    let is_running = session.is_some_and(|s| s.is_running());
    let attach_screen = session.is_some_and(|s| s.attach_screen);
    let auto_safe = ai_cfg.auto_approve_safe;
    let active_pane_id = active_pane.map(|p| p.id);
    let target_badge = match active_pane {
        Some(p) => format!("#{} · {}", p.id.short(), p.shell.name),
        None => "无活动分屏".to_string(),
    };

    let cur = ai.cursor.min(ai.input.chars().count());
    let byte_idx = char_to_byte(&ai.input, cur);
    let before = ai.input[..byte_idx].to_string();
    let after = ai.input[byte_idx..].to_string();
    let preedit = ai.ime_preedit.clone().unwrap_or_default();

    let mono_shared = SharedString::from(mono_font.to_string());

    div()
        .id("ai-right-sidebar")
        .h_full()
        .w(px(width))
        .flex_shrink_0()
        .bg(Theme::bg_sidebar())
        .border_l_1()
        .border_color(Theme::border_subtle())
        .relative()
        .flex()
        .flex_row()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        // 1. Left-edge drag resize handle (`280px ..= 640px`)
        .child(
            div()
                .id("ai-sidebar-resize-handle")
                .w(px(5.0))
                .h_full()
                .cursor(CursorStyle::ResizeLeftRight)
                .hover(|s| s.bg(Theme::accent_blue()))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                        this.ai.resizing_sidebar =
                            Some((f32::from(ev.position.x), this.ai.sidebar_width));
                        cx.stop_propagation();
                    }),
                ),
        )
        // 2. Main vertical content column
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .font_family("Microsoft YaHei UI")
                // Header toolbar
                .child(
                    div()
                        .h(px(34.0))
                        .px(px(10.0))
                        .border_b_1()
                        .border_color(Theme::border_subtle())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(Theme::accent_blue())
                                        .whitespace_nowrap()
                                        .child("✦ AI 智能体"),
                                )
                                .when_some(ws_name.map(ToString::to_string), |el, name| {
                                    el.child(
                                        div()
                                            .px(px(5.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(Theme::bg_card())
                                            .text_xs()
                                            .text_color(Theme::text_muted())
                                            .whitespace_nowrap()
                                            .child(name),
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
                                .child(
                                    div()
                                        .id("btn-ai-toggle-auto-safe")
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .cursor_pointer()
                                        .bg(if auto_safe {
                                            Theme::bg_card_active()
                                        } else {
                                            Theme::bg_card()
                                        })
                                        .border_1()
                                        .border_color(if auto_safe {
                                            Theme::status_completed()
                                        } else {
                                            Theme::border_subtle()
                                        })
                                        .text_xs()
                                        .text_color(if auto_safe {
                                            Theme::status_completed()
                                        } else {
                                            Theme::text_muted()
                                        })
                                        .child(if auto_safe { "自动只读" } else { "全手动" })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_ai_auto_approve_safe(cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .id("btn-ai-new-chat")
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .cursor_pointer()
                                        .bg(Theme::bg_card())
                                        .hover(|s| {
                                            s.bg(Theme::bg_card_hover())
                                                .text_color(Theme::text_primary())
                                        })
                                        .text_xs()
                                        .text_color(Theme::text_secondary())
                                        .child("+ 新对话")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.clear_active_ai_conversation(cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .id("btn-ai-open-settings")
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .cursor_pointer()
                                        .bg(Theme::bg_card())
                                        .hover(|s| {
                                            s.bg(Theme::bg_card_hover())
                                                .text_color(Theme::accent_blue())
                                        })
                                        .text_xs()
                                        .text_color(if ai_cfg.is_ready() {
                                            Theme::text_secondary()
                                        } else {
                                            Theme::status_waiting()
                                        })
                                        .child("⚙")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.open_ai_settings(cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .id("btn-ai-close-sidebar")
                                        .px(px(5.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(Theme::text_muted())
                                        .hover(|s| s.text_color(Theme::status_error()))
                                        .child("×")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.ai.sidebar_open = false;
                                            this.ai.input_focused = false;
                                            window.focus(&this.focus_handle);
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                // Model unconfigured notice banner
                .when(!ai_cfg.is_ready(), |el| {
                    el.child(
                        div()
                            .px(px(10.0))
                            .py(px(6.0))
                            .bg(Theme::bg_card())
                            .border_b_1()
                            .border_color(Theme::status_waiting())
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .child(
                                div()
                                    .text_color(Theme::status_waiting())
                                    .child("尚未配置 API Key 或本地模型"),
                            )
                            .child(
                                div()
                                    .id("btn-cfg-ai-banner")
                                    .px(px(7.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .bg(Theme::accent_blue())
                                    .text_color(Theme::bg_canvas())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("立即配置")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_ai_settings(cx);
                                    })),
                            ),
                    )
                })
                // Scrollable timeline body
                .child(
                    div()
                        .id("ai-chat-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&ai.scroll_handle)
                        .p(px(10.0))
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .when(
                            session.is_none_or(|s| s.display_items.is_empty()),
                            |el| el.child(render_empty_welcome_card(ai_cfg, cx)),
                        )
                        .when_some(session, |el, sess| {
                            let items: Vec<(usize, AgentDisplayItem)> =
                                sess.display_items.iter().cloned().enumerate().collect();
                            el.children(items.into_iter().map(|(idx, item)| {
                                render_timeline_item(
                                    ws_id,
                                    idx,
                                    item,
                                    active_pane_id,
                                    &mono_shared,
                                    cx,
                                )
                            }))
                        }),
                )
                // Pending Approval / Step-Limit Pause Card
                .when_some(
                    session.and_then(|s| s.pending_action.clone()),
                    |el, pending| {
                        el.child(render_pending_action_card(
                            pending,
                            &mono_shared,
                            cx,
                        ))
                    },
                )
                // Active Run Progress / Command Wait Control Bar
                .when_some(session.and_then(|s| s.active_run.as_ref()), |el, run| {
                    el.child(render_active_run_bar(run, &ai_cfg.model, cx))
                })
                // Bottom Input Dock
                .child(
                    div()
                        .p(px(8.0))
                        .border_t_1()
                        .border_color(Theme::border_subtle())
                        .bg(Theme::bg_titlebar())
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        // Context & target pane bar
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(6.0))
                                .text_xs()
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_color(Theme::text_muted())
                                        .whitespace_nowrap()
                                        .child(format!("焦点: {target_badge}")),
                                )
                                .child(
                                    div()
                                        .id("btn-ai-attach-screen")
                                        .flex_shrink_0()
                                        .px(px(7.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .cursor_pointer()
                                        .bg(if attach_screen {
                                            Theme::bg_card_active()
                                        } else {
                                            Theme::bg_card()
                                        })
                                        .border_1()
                                        .border_color(if attach_screen {
                                            Theme::accent_blue()
                                        } else {
                                            Theme::border_subtle()
                                        })
                                        .text_color(if attach_screen {
                                            Theme::accent_blue()
                                        } else {
                                            Theme::text_secondary()
                                        })
                                        .child(if attach_screen {
                                            "✓ 已附带当前屏幕"
                                        } else {
                                            "+ 附带当前屏幕"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_ai_attach_screen(cx);
                                        })),
                                ),
                        )
                        // Text input + Submit / Stop button
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id("ai-sidebar-input-box")
                                        .flex_1()
                                        .min_w_0()
                                        .px(px(8.0))
                                        .py(px(6.0))
                                        .rounded(px(6.0))
                                        .cursor(CursorStyle::IBeam)
                                        .bg(if ai.input_focused && ai.selected_all {
                                            Theme::selection_bg()
                                        } else {
                                            Theme::bg_canvas()
                                        })
                                        .border_1()
                                        .border_color(if ai.input_focused {
                                            Theme::border_focus()
                                        } else {
                                            Theme::border_subtle()
                                        })
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .text_xs()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.ai.input_focused = true;
                                            this.reset_cursor_blink_pub();
                                            window.focus(&this.focus_handle);
                                            cx.notify();
                                        }))
                                        .when(ai.input.is_empty() && preedit.is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .when(ai.input_focused && cursor_visible, |c| {
                                                        c.child(
                                                            div()
                                                                .w(px(2.0))
                                                                .h(px(14.0))
                                                                .mr(px(2.0))
                                                                .bg(Theme::accent_blue()),
                                                        )
                                                    })
                                                    .child(
                                                        div()
                                                            .text_color(Theme::text_muted())
                                                            .whitespace_nowrap()
                                                            .child("描述任务、排查报错或查询命令 (Enter 发送)..."),
                                                    ),
                                            )
                                        })
                                        .when(!ai.input.is_empty() || !preedit.is_empty(), |el| {
                                            el.child(
                                                div().text_color(Theme::text_primary()).child(before),
                                            )
                                            .when(!preedit.is_empty(), |p_el| {
                                                p_el.child(
                                                    div()
                                                        .px(px(2.0))
                                                        .bg(Theme::bg_card_active())
                                                        .text_color(Theme::accent_blue())
                                                        .child(preedit),
                                                )
                                            })
                                            .when(ai.input_focused && cursor_visible, |c| {
                                                c.child(
                                                    div()
                                                        .w(px(2.0))
                                                        .h(px(14.0))
                                                        .bg(Theme::accent_blue()),
                                                )
                                            })
                                            .child(div().text_color(Theme::text_primary()).child(after))
                                        }),
                                )
                                .child(if is_running {
                                    div()
                                        .id("btn-ai-stop")
                                        .flex_shrink_0()
                                        .px(px(10.0))
                                        .py(px(6.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(Theme::status_error())
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(Theme::bg_canvas())
                                        .child("■ 停止")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.stop_active_ai_run(cx);
                                        }))
                                        .into_any_element()
                                } else {
                                    div()
                                        .id("btn-ai-send")
                                        .flex_shrink_0()
                                        .px(px(10.0))
                                        .py(px(6.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(Theme::accent_blue())
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(Theme::bg_canvas())
                                        .child("发送")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let text = this.ai.input.trim().to_string();
                                            if !text.is_empty() {
                                                this.ai.input.clear();
                                                this.ai.cursor = 0;
                                                this.ai.selected_all = false;
                                                this.submit_ai_prompt(text, None, cx);
                                            }
                                        }))
                                        .into_any_element()
                                }),
                        ),
                ),
        )
}

fn render_empty_welcome_card(ai_cfg: &AiConfig, cx: &mut Context<WmuxApp>) -> impl IntoElement {
    let quick_prompts: [(&str, &str); 3] = [
        (
            "排查当前分屏报错",
            "请查看当前终端分屏最近的输出与报错信息，定位原因并给出修复方案。",
        ),
        (
            "检查项目结构与 Git 改动",
            "请浏览当前工作区目录结构与 Git 状态，简要概括当前项目与未提交改动。",
        ),
        (
            "分屏检查构建与测试",
            "请新建一个空闲分屏运行项目检查或测试命令，并汇总结果。",
        ),
    ];

    div()
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(Theme::bg_card())
        .border_1()
        .border_color(Theme::border_subtle())
        .flex()
        .flex_col()
        .gap(px(8.0))
        .text_xs()
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(Theme::text_primary())
                .child(format!("✦ 多分屏工作台智能体（{}）", ai_cfg.model)),
        )
        .child(
            div()
                .text_color(Theme::text_secondary())
                .child("支持多轮流式问答、只读探查项目代码/Git、自动读取终端输出以及跨分屏编排联调。只读探测默认自动执行，写操作与高危命令需您确认。"),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .children(quick_prompts.into_iter().enumerate().map(|(idx, (label, prompt))| {
                    let p_text = prompt.to_string();
                    div()
                        .id(SharedString::from(format!("ai-quick-prompt-{idx}")))
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(5.0))
                        .cursor_pointer()
                        .bg(Theme::bg_canvas())
                        .border_1()
                        .border_color(Theme::border_subtle())
                        .hover(|s| {
                            s.bg(Theme::bg_card_active())
                                .border_color(Theme::accent_blue())
                        })
                        .text_color(Theme::accent_blue())
                        .child(format!("→ {label}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.submit_ai_prompt(p_text.clone(), None, cx);
                        }))
                })),
        )
}

fn render_timeline_item(
    ws_id: Option<WorkspaceId>,
    item_idx: usize,
    item: AgentDisplayItem,
    active_pane_id: Option<PaneId>,
    mono_font: &SharedString,
    cx: &mut Context<WmuxApp>,
) -> gpui::AnyElement {
    match item {
        AgentDisplayItem::UserBubble {
            prompt,
            attached_screen,
        } => div()
            .w_full()
            .flex()
            .flex_col()
            .items_end()
            .child(
                div()
                    .max_w(px(520.0))
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .bg(Theme::bg_card_active())
                    .border_1()
                    .border_color(Theme::border_kbd())
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .text_xs()
                    .when(attached_screen, |el| {
                        el.child(
                            div()
                                .text_color(Theme::accent_blue())
                                .child("📎 已附带终端屏幕快照"),
                        )
                    })
                    .child(div().text_color(Theme::text_primary()).child(prompt)),
            )
            .into_any_element(),

        AgentDisplayItem::AssistantBubble {
            id,
            reasoning,
            reasoning_expanded,
            content,
            streaming,
        } => {
            let segments = split_markdown_segments(&content);
            let mono = mono_font.clone();
            div()
                .w_full()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(Theme::bg_card())
                .border_1()
                .border_color(Theme::border_subtle())
                .flex()
                .flex_col()
                .gap(px(6.0))
                .text_xs()
                .when(!reasoning.trim().is_empty(), |el| {
                    let reason_text = reasoning.trim().to_string();
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!("ai-reason-toggle-{id}-{item_idx}")))
                                    .cursor_pointer()
                                    .text_color(Theme::text_muted())
                                    .hover(|s| s.text_color(Theme::text_secondary()))
                                    .child(if reasoning_expanded {
                                        "▾ 思考过程（点击收起）"
                                    } else {
                                        "▸ 思考过程（点击展开）"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(wid) = ws_id
                                            && let Some(sess) = this.ai.sessions.get_mut(&wid)
                                            && let Some(AgentDisplayItem::AssistantBubble {
                                                reasoning_expanded: exp,
                                                ..
                                            }) = sess.display_items.get_mut(item_idx)
                                        {
                                            *exp = !*exp;
                                            cx.notify();
                                        }
                                    })),
                            )
                            .when(reasoning_expanded, |r_el| {
                                r_el.child(
                                    div()
                                        .p(px(7.0))
                                        .rounded(px(5.0))
                                        .bg(Theme::bg_canvas())
                                        .text_color(Theme::text_muted())
                                        .child(reason_text),
                                )
                            }),
                    )
                })
                .children(segments.into_iter().enumerate().map(|(seg_idx, seg)| match seg {
                    MarkdownSegment::Prose(prose) => div()
                        .text_color(Theme::text_primary())
                        .child(prose)
                        .into_any_element(),
                    MarkdownSegment::CodeBlock { language, code } => {
                        let code_run = code.clone();
                        let code_fill = code.clone();
                        let code_copy = code.clone();
                        let lang_label = if language.is_empty() {
                            "shell".to_string()
                        } else {
                            language
                        };
                        div()
                            .rounded(px(6.0))
                            .bg(Theme::bg_canvas())
                            .border_1()
                            .border_color(Theme::border_subtle())
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(
                                div()
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .bg(Theme::bg_titlebar())
                                    .border_b_1()
                                    .border_color(Theme::border_subtle())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_color(Theme::text_muted())
                                            .child(lang_label),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.0))
                                            .when_some(active_pane_id, |b_el, pid| {
                                                b_el.child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "code-run-{id}-{seg_idx}"
                                                        )))
                                                        .px(px(6.0))
                                                        .py(px(1.5))
                                                        .rounded(px(3.0))
                                                        .cursor_pointer()
                                                        .bg(Theme::bg_card_active())
                                                        .hover(|s| {
                                                            s.bg(Theme::accent_blue())
                                                                .text_color(Theme::bg_canvas())
                                                        })
                                                        .text_color(Theme::accent_blue())
                                                        .child("▶ 运行")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.send_command_to_pane(
                                                                    pid,
                                                                    &code_run,
                                                                    true,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "code-fill-{id}-{seg_idx}"
                                                        )))
                                                        .px(px(6.0))
                                                        .py(px(1.5))
                                                        .rounded(px(3.0))
                                                        .cursor_pointer()
                                                        .bg(Theme::bg_card_active())
                                                        .hover(|s| s.bg(Theme::bg_card_hover()))
                                                        .text_color(Theme::text_primary())
                                                        .child("⇥ 填入")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.ai.unfocus_input();
                                                                this.send_command_to_pane(
                                                                    pid,
                                                                    &code_fill,
                                                                    false,
                                                                    cx,
                                                                );
                                                                window.focus(&this.focus_handle);
                                                            },
                                                        )),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "code-copy-{id}-{seg_idx}"
                                                    )))
                                                    .px(px(6.0))
                                                    .py(px(1.5))
                                                    .rounded(px(3.0))
                                                    .cursor_pointer()
                                                    .bg(Theme::bg_card_active())
                                                    .hover(|s| s.bg(Theme::bg_card_hover()))
                                                    .text_color(Theme::text_secondary())
                                                    .child("复制")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.copy_text_with_toast(
                                                            code_copy.clone(),
                                                            cx,
                                                        );
                                                    })),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .p(px(8.0))
                                    .font_family(mono.clone())
                                    .text_color(Theme::status_waiting())
                                    .child(code),
                            )
                            .into_any_element()
                    }
                }))
                .when(streaming && content.is_empty() && reasoning.is_empty(), |el| {
                    el.child(
                        div()
                            .text_color(Theme::text_muted())
                            .child("正在连接模型生成回复..."),
                    )
                })
                .into_any_element()
        }

        AgentDisplayItem::ToolStep {
            call_id,
            name,
            summary,
            status,
            output_preview,
            expanded,
        } => {
            let (badge, color) = match status {
                ToolStepStatus::Running => ("执行中", Theme::status_running()),
                ToolStepStatus::AwaitingApproval => ("待确认", Theme::status_waiting()),
                ToolStepStatus::Completed => ("完成", Theme::status_completed()),
                ToolStepStatus::Rejected => ("已跳过", Theme::text_muted()),
                ToolStepStatus::Error => ("失败", Theme::status_error()),
            };
            let has_out = output_preview.as_ref().is_some_and(|s| !s.trim().is_empty());
            let mono = mono_font.clone();

            div()
                .w_full()
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(Theme::bg_canvas())
                .border_1()
                .border_color(Theme::border_subtle())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .text_xs()
                .child(
                    div()
                        .id(SharedString::from(format!("tool-step-{call_id}-{item_idx}")))
                        .when(has_out, |el| el.cursor_pointer())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !has_out {
                                return;
                            }
                            if let Some(wid) = ws_id
                                && let Some(sess) = this.ai.sessions.get_mut(&wid)
                                && let Some(AgentDisplayItem::ToolStep { expanded: exp, .. }) =
                                    sess.display_items.get_mut(item_idx)
                            {
                                *exp = !*exp;
                                cx.notify();
                            }
                        }))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(Theme::accent_blue())
                                        .whitespace_nowrap()
                                        .child(format!("⚙ {name}")),
                                )
                                .child(
                                    div()
                                        .text_color(Theme::text_secondary())
                                        .whitespace_nowrap()
                                        .child(summary),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(color)
                                .child(if has_out {
                                    if expanded {
                                        format!("{badge} ▾")
                                    } else {
                                        format!("{badge} ▸")
                                    }
                                } else {
                                    badge.to_string()
                                }),
                        ),
                )
                .when_some(output_preview.filter(|_| expanded), |el, preview| {
                    let clipped: String = preview.lines().take(24).collect::<Vec<_>>().join("\n");
                    el.child(
                        div()
                            .p(px(6.0))
                            .rounded(px(4.0))
                            .bg(Theme::bg_sidebar())
                            .font_family(mono)
                            .text_color(Theme::text_secondary())
                            .child(clipped),
                    )
                })
                .into_any_element()
        }

        AgentDisplayItem::SystemNotice { text, is_error } => div()
            .w_full()
            .px(px(8.0))
            .py(px(5.0))
            .rounded(px(6.0))
            .bg(Theme::bg_card())
            .border_1()
            .border_color(if is_error {
                Theme::status_error()
            } else {
                Theme::border_subtle()
            })
            .text_xs()
            .text_color(if is_error {
                Theme::status_error()
            } else {
                Theme::status_waiting()
            })
            .child(text)
            .into_any_element(),
    }
}

fn render_pending_action_card(
    pending: PendingAgentAction,
    mono_font: &SharedString,
    cx: &mut Context<WmuxApp>,
) -> gpui::AnyElement {
    match pending {
        PendingAgentAction::Approval { target, .. } => {
            let (header, detail, risk, is_cmd) = match &target {
                ApprovalTarget::RunCommand {
                    pane_label,
                    command,
                    wait_mode,
                    risk,
                    ..
                } => (
                    format!("请求执行命令 · {pane_label}（{}）", wait_mode.label()),
                    command.clone(),
                    *risk,
                    true,
                ),
                ApprovalTarget::ReadPath {
                    resolved_path,
                    reason,
                    risk,
                } => (
                    reason.clone(),
                    resolved_path.display().to_string(),
                    *risk,
                    false,
                ),
            };

            let (risk_badge, risk_color) = match risk {
                RiskLevel::Safe => ("只读确认", Theme::status_completed()),
                RiskLevel::Caution => ("⚠ 请核对后允许", Theme::status_waiting()),
                RiskLevel::Destructive => ("⚠ 高危操作：请确认影响", Theme::status_error()),
            };

            div()
                .mx(px(8.0))
                .mb(px(6.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(Theme::bg_card())
                .border_1()
                .border_color(risk_color)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .text_xs()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Theme::text_primary())
                                .child(header),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(risk_color)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(risk_badge),
                        ),
                )
                .child(
                    div()
                        .p(px(7.0))
                        .rounded(px(5.0))
                        .bg(Theme::bg_canvas())
                        .font_family(mono_font.clone())
                        .text_color(Theme::status_waiting())
                        .child(detail),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id("btn-ai-approve")
                                .px(px(9.0))
                                .py(px(3.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::accent_blue())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Theme::bg_canvas())
                                .child("▶ 允许执行 (Enter)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.approve_pending_ai_action(cx);
                                })),
                        )
                        .when(is_cmd, |el| {
                            el.child(
                                div()
                                    .id("btn-ai-fill-pending")
                                    .px(px(8.0))
                                    .py(px(3.5))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .bg(Theme::bg_card_active())
                                    .hover(|s| s.bg(Theme::bg_card_hover()))
                                    .text_color(Theme::text_primary())
                                    .child("⇥ 填入终端 (Tab)")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.fill_pending_command_to_terminal(window, cx);
                                    })),
                            )
                        })
                        .child(
                            div()
                                .id("btn-ai-reject")
                                .px(px(8.0))
                                .py(px(3.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .hover(|s| s.text_color(Theme::status_error()))
                                .text_color(Theme::text_secondary())
                                .child("✕ 拒绝 (Esc)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reject_pending_ai_action(cx);
                                })),
                        ),
                )
                .into_any_element()
        }

        PendingAgentAction::StepLimitPause { steps_executed, .. } => div()
            .mx(px(8.0))
            .mb(px(6.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(Theme::bg_card())
            .border_1()
            .border_color(Theme::status_waiting())
            .flex()
            .flex_col()
            .gap(px(6.0))
            .text_xs()
            .child(
                div()
                    .text_color(Theme::status_waiting())
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!(
                        "⏸ 已自动连续执行 {steps_executed} 步，为防死循环已暂停等待确认"
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id("btn-ai-continue-steps")
                            .px(px(9.0))
                            .py(px(3.5))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .bg(Theme::accent_blue())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::bg_canvas())
                            .child("▶ 继续执行 10 步 (Enter)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.continue_step_limit_ai_action(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-ai-stop-steps")
                            .px(px(8.0))
                            .py(px(3.5))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .bg(Theme::bg_card_active())
                            .text_color(Theme::text_secondary())
                            .child("结束本轮 (Esc)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reject_pending_ai_action(cx);
                            })),
                    ),
            )
            .into_any_element(),
    }
}

fn render_active_run_bar(
    run: &ActiveAgentRun,
    model_name: &str,
    cx: &mut Context<WmuxApp>,
) -> gpui::AnyElement {
    match &run.phase {
        ActiveRunPhase::StreamingLlm => div()
            .px(px(10.0))
            .py(px(5.0))
            .bg(Theme::bg_card())
            .border_t_1()
            .border_color(Theme::border_subtle())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .text_xs()
            .child(
                div()
                    .text_color(Theme::accent_blue())
                    .child(format!("✦ {model_name} 正在流式生成...")),
            )
            .child(
                div()
                    .id("btn-cancel-stream-bar")
                    .cursor_pointer()
                    .text_color(Theme::text_muted())
                    .hover(|s| s.text_color(Theme::status_error()))
                    .child("停止 (Esc)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.stop_active_ai_run(cx);
                    })),
            )
            .into_any_element(),

        ActiveRunPhase::WaitingCommand {
            pane_id,
            command,
            wait_mode,
            ..
        } => {
            let short_cmd: String = command.chars().take(28).collect();
            let pid = *pane_id;
            div()
                .px(px(10.0))
                .py(px(6.0))
                .bg(Theme::bg_card())
                .border_t_1()
                .border_color(Theme::border_subtle())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .text_xs()
                .child(
                    div()
                        .text_color(Theme::status_waiting())
                        .child(format!(
                            "⏳ 分屏 #{} 正在{}：`{short_cmd}`",
                            pid.short(),
                            wait_mode.label()
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id("btn-ai-skip-wait")
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .hover(|s| s.text_color(Theme::accent_blue()))
                                .text_color(Theme::text_primary())
                                .child("⏭ 跳过等待并继续")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.interrupt_waiting_ai_command(
                                        CommandInterruptKind::SkipWait,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            div()
                                .id("btn-ai-send-ctrl-c")
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card_active())
                                .hover(|s| s.text_color(Theme::status_error()))
                                .text_color(Theme::status_error())
                                .child("■ 发送 Ctrl+C")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.interrupt_waiting_ai_command(
                                        CommandInterruptKind::SendCtrlC,
                                        cx,
                                    );
                                })),
                        ),
                )
                .into_any_element()
        }
    }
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
                                .child("✦ AI 工作台智能体配置（兼容 OpenAI 协议）"),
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
                    "API Key（留空则自动读取环境变量 WMUX_AI_API_KEY / DASHSCOPE_API_KEY / DEEPSEEK_API_KEY / OPENAI_API_KEY）",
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
