//! GPUI-side UI state for the AI sidebar & inline turn overlays.
//!
//! All headless session types (`WorkspaceAgentSession`, `AgentDisplayItem`,
//! `PendingAgentAction`, `TurnToolLoopGuard`, persistence, etc.) live in
//! `crate::ai_runtime::session` and are re-exported here for caller compatibility.

pub use crate::ai_runtime::session::*;

use crate::ai_runtime::SessionSnapshot;
use crate::ai_tools::FileUndoEntry;
use crate::ui::ai_settings_modal::AiSettingsModal;
use gpui::ScrollHandle;
use std::collections::HashMap;
use std::path::PathBuf;
use wmux_protocol::model::{PaneId, WorkspaceId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiSidebarKeyOutcome {
    Consumed,
    PassToIme,
    UnfocusToTerminal,
    SubmitPrompt(String),
    ApprovePending,
    FillCommandToTerminal,
    RejectPending,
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
    /// UI read-projection of workspace sessions synced from `AgentRuntime::session_snapshot`.
    pub sessions: HashMap<WorkspaceId, WorkspaceAgentSession>,
    /// UI read-projection of per-pane inline sessions synced from `AgentRuntime::session_snapshot`.
    pub pane_sessions: HashMap<PaneId, WorkspaceAgentSession>,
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
            sessions: HashMap::new(),
            pane_sessions: HashMap::new(),
            dismissed_errors: HashMap::new(),
            settings_modal: None,
            scroll_handle: ScrollHandle::new(),
        }
    }

    /// Synchronizes an immutable `SessionSnapshot` published by `AgentRuntime` into the GPUI
    /// read-projection while preserving UI-local fold states (`reasoning_expanded` / `expanded`).
    pub fn apply_snapshot(&mut self, snap: &SessionSnapshot) {
        let sess = self.session_for_target_mut(snap.target);

        let mut prev_reasoning_expanded: HashMap<u64, bool> = HashMap::new();
        let mut prev_tool_expanded: HashMap<String, bool> = HashMap::new();
        for item in &sess.display_items {
            match item {
                AgentDisplayItem::AssistantBubble {
                    id,
                    reasoning_expanded,
                    ..
                } => {
                    prev_reasoning_expanded.insert(*id, *reasoning_expanded);
                }
                AgentDisplayItem::ToolStep {
                    call_id, expanded, ..
                } => {
                    prev_tool_expanded.insert(call_id.clone(), *expanded);
                }
                _ => {}
            }
        }

        let mut items: Vec<AgentDisplayItem> = snap.display_items.iter().cloned().collect();
        for item in &mut items {
            match item {
                AgentDisplayItem::AssistantBubble {
                    id,
                    reasoning_expanded,
                    ..
                } => {
                    if let Some(&prev) = prev_reasoning_expanded.get(id) {
                        *reasoning_expanded = prev;
                    }
                }
                AgentDisplayItem::ToolStep {
                    call_id, expanded, ..
                } => {
                    if let Some(&prev) = prev_tool_expanded.get(call_id) {
                        *expanded = prev;
                    }
                }
                _ => {}
            }
        }

        sess.display_items = items;
        sess.inline_turns = snap.inline_turns.iter().cloned().collect();
        sess.pending_action = snap.pending_action.clone();
        sess.active_run = snap
            .active_phase
            .as_ref()
            .map(ActivePhaseSnapshot::to_ui_active_run);
        sess.attach_screen = snap.attach_screen;
        sess.agent_mode = Some(snap.agent_mode);

        // Project `undo_top` (label + total depth) so existing undo-button badge rendering works.
        sess.undo_stack.clear();
        if let Some((label, depth)) = &snap.undo_top {
            for idx in 0..*depth {
                sess.undo_stack.push(FileUndoEntry {
                    path: PathBuf::new(),
                    original_bytes: None,
                    applied_bytes: Vec::new(),
                    label: if idx + 1 == *depth {
                        label.clone()
                    } else {
                        String::new()
                    },
                });
            }
        }
    }

    pub fn session(&self, ws_id: WorkspaceId) -> Option<&WorkspaceAgentSession> {
        self.sessions.get(&ws_id)
    }

    pub fn session_mut(&mut self, ws_id: WorkspaceId) -> &mut WorkspaceAgentSession {
        self.sessions.entry(ws_id).or_default()
    }

    pub fn pane_session(&self, pane_id: PaneId) -> Option<&WorkspaceAgentSession> {
        self.pane_sessions.get(&pane_id)
    }

    pub fn pane_session_mut(&mut self, pane_id: PaneId) -> &mut WorkspaceAgentSession {
        self.pane_sessions.entry(pane_id).or_default()
    }

    pub fn session_for_target(&self, target: AgentSessionTarget) -> Option<&WorkspaceAgentSession> {
        match target {
            AgentSessionTarget::Workspace(ws_id) => self.sessions.get(&ws_id),
            AgentSessionTarget::Pane { pane_id, .. } => self.pane_sessions.get(&pane_id),
        }
    }

    pub fn session_for_target_mut(
        &mut self,
        target: AgentSessionTarget,
    ) -> &mut WorkspaceAgentSession {
        match target {
            AgentSessionTarget::Workspace(ws_id) => self.sessions.entry(ws_id).or_default(),
            AgentSessionTarget::Pane { pane_id, .. } => self.pane_sessions.entry(pane_id).or_default(),
        }
    }

    pub fn session_for_target_mut_existing(
        &mut self,
        target: AgentSessionTarget,
    ) -> Option<&mut WorkspaceAgentSession> {
        match target {
            AgentSessionTarget::Workspace(ws_id) => self.sessions.get_mut(&ws_id),
            AgentSessionTarget::Pane { pane_id, .. } => self.pane_sessions.get_mut(&pane_id),
        }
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
                } => true,
                PendingAgentAction::Approval {
                    target:
                        ApprovalTarget::ProcessControl { .. }
                        | ApprovalTarget::ReadPath { .. }
                        | ApprovalTarget::WritePatch { .. }
                        | ApprovalTarget::McpTool { .. },
                    ..
                }
                | PendingAgentAction::PlanApproval { .. } => false,
            });

        // When the input box is empty and a confirmation card is waiting, bind Enter / Tab / Esc!
        if self.input.trim().is_empty()
            && let Some(is_cmd) = pending_kind
        {
            match key.to_ascii_lowercase().as_str() {
                "enter" => {
                    return AiSidebarKeyOutcome::ApprovePending;
                }
                "tab" if is_cmd => {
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

pub(crate) fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len())
}
