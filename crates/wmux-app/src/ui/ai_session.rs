use crate::ai::{ChatMessage, RiskLevel, ToolCall};
use crate::ui::ai_settings_modal::AiSettingsModal;
use gpui::ScrollHandle;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::oneshot;
use wmux_protocol::model::{PaneId, WorkspaceId};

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

pub(crate) fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len())
}
