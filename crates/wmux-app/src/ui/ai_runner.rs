//! Thin GPUI UI adapter bridging `WmuxApp` actions and `RuntimeEvent`s
//! to the headless `crate::ai_runtime::AgentRuntime` deep module.
//!
//! All agent loop orchestration, LLM streaming, MCP discovery/invocation,
//! two-phase tool scheduling, approval freshness validation, compaction,
//! slash commands, and session JSON persistence live inside `crate::ai_runtime`.

use crate::ai::extract_screen_text;
use crate::ai_runtime::{
    ActionDecision, ConfigUpdate, Nl2CmdStatus, OneShotAssist, RunControl, RuntimeEvent, UserInput,
};
use crate::ai_tools::{extract_prompt_cwd_from_screen, resolve_effective_cwd};
use crate::config::{AiAgentMode, AiPermissionMode, AppConfig};
use crate::ui::ai_panel::{
    AgentSessionTarget, AiSettingsModal, CommandInterruptKind, ContextAttachment,
};
use crate::ui::app_view::WmuxApp;
use crate::ui::warp_input::WarpInputMode;
use crate::ui::win32_window;
use gpui::{Context, Window};
use wmux_protocol::ipc::ClientRequest;
use wmux_protocol::model::{CommandBlock, PaneId, PaneViewMode, WorkspaceId};

impl WmuxApp {
    /// Single GPUI event pump handler receiving ordered `RuntimeEvent`s from `AgentRuntime`.
    pub(crate) fn apply_agent_runtime_event(&mut self, event: RuntimeEvent, cx: &mut Context<Self>) {
        match event {
            RuntimeEvent::SessionUpdated {
                target,
                scroll_to_bottom,
                ..
            } => {
                if let Some(snap) = self.agent_runtime.session_snapshot(target) {
                    self.ai.apply_snapshot(&snap);
                }
                if scroll_to_bottom {
                    self.scroll_ai_target_to_bottom(target);
                }
                self.refresh_mission_control_if_open();
            }
            RuntimeEvent::SessionCleared { target } => {
                if let Some(snap) = self.agent_runtime.session_snapshot(target) {
                    self.ai.apply_snapshot(&snap);
                } else {
                    self.ai.session_for_target_mut(target).reset_conversation();
                }
                if let AgentSessionTarget::Pane { pane_id, .. } = target
                    && let Some(ui) = self.pane_blocks.get_mut(&pane_id)
                {
                    ui.measured_agent_heights.borrow_mut().clear();
                    ui.collapsed_agent_turns.clear();
                    ui.selected_agent_turn = None;
                    ui.pending_scroll_to_agent_turn.set(None);
                }
                self.refresh_mission_control_if_open();
            }
            RuntimeEvent::AiNotConfigured { .. } => {
                self.open_ai_settings(cx);
                return;
            }
            RuntimeEvent::WorkflowExpanded {
                pane_id,
                workflow_name,
                command,
            } => {
                if let Some(ui) = self.pane_blocks.get_mut(&pane_id) {
                    ui.warp_input.set_text(&command);
                    ui.warp_input.mode = WarpInputMode::Shell;
                    ui.warp_input.nl2cmd_note =
                        Some(format!("⚡ 已展开工作流 `/{workflow_name}`，核对后按 Enter 执行"));
                }
            }
            RuntimeEvent::FillTerminalInput { pane_id, command } => {
                self.ai.unfocus_input();
                if self.is_warp_input_active(pane_id)
                    && let Some(ui) = self.pane_blocks.get_mut(&pane_id)
                {
                    ui.warp_input.set_text(&command);
                    ui.pinned_to_bottom = true;
                } else {
                    self.send_command_to_pane(pane_id, &command, false, cx);
                    return;
                }
            }
            RuntimeEvent::Nl2CmdUpdated { pane_id, status } => {
                if let Some(ui) = self.pane_blocks.get_mut(&pane_id) {
                    match status {
                        Nl2CmdStatus::Busy { note } => {
                            ui.warp_input.nl2cmd_busy = true;
                            ui.warp_input.nl2cmd_note = Some(note);
                        }
                        Nl2CmdStatus::Generated { command, note } => {
                            ui.warp_input.nl2cmd_busy = false;
                            ui.warp_input.set_text(&command);
                            ui.warp_input.nl2cmd_note = Some(note);
                            self.reset_cursor_blink();
                        }
                        Nl2CmdStatus::Failed { note } => {
                            ui.warp_input.nl2cmd_busy = false;
                            ui.warp_input.nl2cmd_note = Some(note);
                            self.reset_cursor_blink();
                        }
                    }
                }
            }
            RuntimeEvent::GhostSuggestionReady {
                pane_id,
                prefix,
                suggestion,
            } => {
                if let Some(ui) = self.pane_blocks.get_mut(&pane_id)
                    && ui.warp_input.text() == prefix
                {
                    ui.warp_input.ghost_suggestion = Some(suggestion);
                }
            }
            RuntimeEvent::QuickFixReady {
                pane_id,
                block_id,
                ..
            } => {
                if let Some(ui) = self.pane_blocks.get(&pane_id) {
                    ui.invalidate_block_layout(block_id);
                }
            }
            RuntimeEvent::ConfigChanged { config, toast } => {
                if self.config.ai != config {
                    if let Err(err) = AppConfig::save_ai_config(&config) {
                        tracing::warn!("failed to persist [ai] config: {err}");
                    } else {
                        self.refresh_config_stamp();
                    }
                    self.config.ai = config;
                }
                if let Some(msg) = toast {
                    self.show_toast(msg, cx);
                }
            }
            RuntimeEvent::Toast { message } => {
                self.show_toast(message, cx);
            }
        }
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // AI Settings Modal & Configuration Controls
    // -----------------------------------------------------------------------

    pub fn open_ai_settings(&mut self, cx: &mut Context<Self>) {
        self.show_guide = false;
        self.context_menu = None;
        self.ime_preedit = None;
        self.ai.settings_modal = Some(AiSettingsModal::from_config(&self.config.ai));
        self.reset_cursor_blink();
        cx.notify();
    }

    pub fn close_ai_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ai.settings_modal = None;
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn save_ai_settings_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(modal) = self.ai.settings_modal.take() {
            let mut updated = modal.to_config(true);
            updated.agent_mode = self.config.ai.agent_mode;
            updated.sidebar_width = (self.ai.sidebar_width.round() as u16).clamp(280, 640);
            updated.fast_profile = self.config.ai.fast_profile.clone();
            updated.plan_profile = self.config.ai.plan_profile.clone();
            updated.execute_profile = self.config.ai.execute_profile.clone();
            updated.max_execute_steps = self.config.ai.max_execute_steps;
            updated.ghost_suggestions = self.config.ai.ghost_suggestions;
            updated.profiles = self.config.ai.profiles.clone();
            updated.mcp_servers = self.config.ai.mcp_servers.clone();

            if let Some(active_name) = self.config.ai.active_profile.clone()
                && let Some(prof) = updated
                    .profiles
                    .iter_mut()
                    .find(|p| p.name.eq_ignore_ascii_case(&active_name))
            {
                prof.protocol = updated.protocol;
                prof.base_url = updated.base_url.clone();
                prof.model = updated.model.clone();
                prof.api_key = updated.api_key.clone();
                updated.active_profile = Some(active_name);
                updated.protocol = self.config.ai.protocol;
                updated.base_url = self.config.ai.base_url.clone();
                updated.model = self.config.ai.model.clone();
                updated.api_key = self.config.ai.api_key.clone();
            } else {
                updated.active_profile = None;
            }
            if let Err(err) = AppConfig::save_ai_config(&updated) {
                tracing::warn!("failed to persist [ai] config: {err}");
            } else {
                self.refresh_config_stamp();
            }
            self.config.ai = updated.clone();
            self.agent_runtime
                .configure(ConfigUpdate::ReplaceConfig(updated));
            self.show_toast("✓ AI 模型配置已保存", cx);
        }
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn switch_ai_profile(&mut self, profile_name: Option<String>, cx: &mut Context<Self>) {
        if !self.config.ai.switch_profile(profile_name.as_deref()) {
            return;
        }
        if let Err(err) = AppConfig::save_ai_config(&self.config.ai) {
            tracing::warn!("failed to persist [ai] active_profile: {err}");
        } else {
            self.refresh_config_stamp();
        }
        self.agent_runtime
            .configure(ConfigUpdate::SwitchProfile(profile_name));
        let eff = self.config.ai.effective_config();
        let label = self.config.ai.active_display_label();
        self.show_toast(
            format!("✦ 已切换 AI 模型: {label} ({})", eff.protocol.label()),
            cx,
        );
    }

    pub fn cycle_ai_profile(&mut self, cx: &mut Context<Self>) {
        if self.config.ai.profiles.is_empty() {
            self.open_ai_settings(cx);
            return;
        }
        let next = match self.config.ai.active_profile.as_deref() {
            None => Some(self.config.ai.profiles[0].name.clone()),
            Some(cur) => {
                let pos = self
                    .config
                    .ai
                    .profiles
                    .iter()
                    .position(|p| p.name.eq_ignore_ascii_case(cur));
                match pos {
                    Some(i) if i + 1 < self.config.ai.profiles.len() => {
                        Some(self.config.ai.profiles[i + 1].name.clone())
                    }
                    _ => None,
                }
            }
        };
        self.switch_ai_profile(next, cx);
    }

    pub fn cycle_ai_permission_mode(&mut self, cx: &mut Context<Self>) {
        let next = self.config.ai.effective_permission_mode().next();
        self.set_ai_permission_mode(next, cx);
    }

    pub fn set_ai_permission_mode(&mut self, next: AiPermissionMode, cx: &mut Context<Self>) {
        self.config.ai.set_permission_mode(next);
        if let Err(err) = AppConfig::save_ai_config(&self.config.ai) {
            tracing::warn!("failed to persist [ai] permission_mode: {err}");
        } else {
            self.refresh_config_stamp();
        }
        self.agent_runtime
            .configure(ConfigUpdate::SetPermissionMode(next));
        let msg = match next {
            AiPermissionMode::Manual => "已切换为全手动（所有命令与文件操作均需逐条确认）",
            AiPermissionMode::AutoSafe => "✓ 已切换为只读自动（只读探测自动放行，修改与命令需确认）",
            AiPermissionMode::FullAuto => "⚡ 已切换为目录内全自动（目录内读写与常规命令自动执行，高危操作仍拦截）",
        };
        self.show_toast(msg, cx);
    }

    pub fn set_ai_agent_mode(&mut self, next: AiAgentMode, cx: &mut Context<Self>) {
        if self.config.ai.agent_mode == next {
            return;
        }
        self.config.ai.agent_mode = next;
        if let Err(err) = AppConfig::save_ai_config(&self.config.ai) {
            tracing::warn!("failed to persist [ai] agent_mode: {err}");
        } else {
            self.refresh_config_stamp();
        }
        self.agent_runtime
            .configure(ConfigUpdate::SetAgentMode(next));
        let msg = match next {
            AiAgentMode::Diagnose => {
                "🔍 已切换为「诊断 / 问答」模式（最多 2 步只读，绝不自动运行命令）"
            }
            AiAgentMode::Plan => {
                "📐 已切换为「规划 / 方案」模式（只读调研输出可审批计划，批准后再执行）"
            }
            AiAgentMode::Execute => {
                "⚡ 已切换为「动手执行」模式（受控执行与改码，拒绝即停）"
            }
        };
        self.show_toast(msg, cx);
    }

    pub fn toggle_ai_attach_screen(&mut self, _cx: &mut Context<Self>) {
        if let Some(ws) = self.active_workspace() {
            self.agent_runtime.control_run(
                AgentSessionTarget::Workspace(ws.id),
                RunControl::ToggleAttachScreen,
            );
        }
    }

    // -----------------------------------------------------------------------
    // Session Loading, Scrolling & Lifecycle Forwarding
    // -----------------------------------------------------------------------

    pub fn ensure_ai_session_loaded(&mut self, ws_id: WorkspaceId) {
        self.agent_runtime
            .load_session(AgentSessionTarget::Workspace(ws_id));
    }

    pub(crate) fn scroll_ai_target_to_bottom(&mut self, target: AgentSessionTarget) {
        match target {
            AgentSessionTarget::Workspace(_) => {
                self.ai.scroll_handle.scroll_to_bottom();
            }
            AgentSessionTarget::Pane { pane_id, .. } => {
                if let Some(turn_id) = self
                    .ai
                    .pane_sessions
                    .get(&pane_id)
                    .and_then(|s| s.inline_turns.last())
                    .map(|t| t.turn_id)
                    && let Some(ui) = self.pane_blocks.get(&pane_id)
                {
                    ui.invalidate_agent_turn_layout(turn_id);
                }
                if let Some(ui) = self.pane_blocks.get_mut(&pane_id)
                    && ui.pinned_to_bottom
                {
                    ui.scroll_handle.scroll_to_bottom();
                }
            }
        }
    }

    pub fn clear_active_ai_conversation(&mut self, cx: &mut Context<Self>) {
        if let Some(ws) = self.active_workspace() {
            self.clear_ai_conversation_for(AgentSessionTarget::Workspace(ws.id), cx);
        }
    }

    pub fn clear_ai_conversation_for(
        &mut self,
        target: AgentSessionTarget,
        _cx: &mut Context<Self>,
    ) {
        self.agent_runtime
            .control_run(target, RunControl::ClearSession);
    }

    pub fn stop_active_ai_run(&mut self, cx: &mut Context<Self>) {
        if let Some(ws) = self.active_workspace() {
            self.stop_active_ai_run_for(AgentSessionTarget::Workspace(ws.id), cx);
        }
    }

    pub fn stop_active_ai_run_for(&mut self, target: AgentSessionTarget, _cx: &mut Context<Self>) {
        self.agent_runtime.control_run(target, RunControl::Stop);
    }

    pub fn interrupt_waiting_ai_command(
        &mut self,
        kind: CommandInterruptKind,
        cx: &mut Context<Self>,
    ) {
        if let Some(ws_id) = self.active_workspace().map(|w| w.id) {
            self.interrupt_waiting_ai_command_for(AgentSessionTarget::Workspace(ws_id), kind, cx);
        }
    }

    pub fn interrupt_waiting_ai_command_for(
        &mut self,
        target: AgentSessionTarget,
        kind: CommandInterruptKind,
        _cx: &mut Context<Self>,
    ) {
        self.agent_runtime
            .control_run(target, RunControl::InterruptCommand(kind));
    }

    pub fn send_command_to_pane(
        &mut self,
        pane_id: PaneId,
        cmd: &str,
        execute: bool,
        cx: &mut Context<Self>,
    ) {
        let mut data = cmd.replace("\r\n", "\r").replace('\n', "\r").into_bytes();
        if execute {
            data.push(b'\r');
        }
        self.selection = None;
        self.reset_cursor_blink();
        self.bridge.send(ClientRequest::SendInput { pane_id, data });
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // UI CWD Helpers (used by sidebar, split_view, block_view, input_router)
    // -----------------------------------------------------------------------

    fn resolve_target_pane_for_workspace(&self, ws_id: WorkspaceId) -> Option<PaneId> {
        if let Some(pinned) = self.ai.session(ws_id).and_then(|s| s.preferred_pane)
            && self
                .state
                .panes
                .iter()
                .any(|p| p.id == pinned && p.workspace_id == ws_id)
        {
            return Some(pinned);
        }
        self.state
            .workspaces
            .iter()
            .find(|w| w.id == ws_id)
            .and_then(|w| w.tabs.iter().find(|t| t.id == w.active_tab))
            .map(|t| t.active_pane)
    }

    pub(crate) fn resolve_pane_effective_cwd(
        &self,
        ws_id: WorkspaceId,
        pane_id: Option<PaneId>,
    ) -> Option<std::path::PathBuf> {
        let pane_info = pane_id.and_then(|pid| self.pane_info(pid));
        let pane_cwd = pane_info.and_then(|p| p.cwd.as_deref());
        let block_ui = pane_id.and_then(|pid| self.pane_blocks.get(&pid));
        let has_running = block_ui.is_some_and(|b| b.active_block.is_some())
            || pane_info.is_some_and(|p| p.active_block.is_some());

        if !has_running
            && let Some(live_prompt_cwd) = pane_id
                .and_then(|pid| self.screens.get(&pid))
                .and_then(|scr| extract_prompt_cwd_from_screen(scr))
        {
            return Some(std::path::PathBuf::from(live_prompt_cwd));
        }

        let active_block_cwd = block_ui
            .and_then(|b| b.active_block.as_ref())
            .or_else(|| pane_info.and_then(|p| p.active_block.as_ref()))
            .and_then(|b| b.cwd.as_deref());
        let latest_block_cwd = block_ui
            .and_then(|b| b.blocks.as_slice().last())
            .and_then(|b| b.summary.cwd.as_deref());
        let ws_cwd = self
            .state
            .workspaces
            .iter()
            .find(|w| w.id == ws_id)
            .and_then(|w| w.cwd.as_deref());

        resolve_effective_cwd(pane_cwd, active_block_cwd, latest_block_cwd, ws_cwd).or_else(|| {
            pane_id
                .and_then(|pid| self.screens.get(&pid))
                .and_then(|scr| extract_prompt_cwd_from_screen(scr))
                .map(std::path::PathBuf::from)
        })
    }

    pub(crate) fn effective_pane_cwd_string(
        &self,
        ws_id: WorkspaceId,
        pane_id: Option<PaneId>,
    ) -> Option<String> {
        self.resolve_pane_effective_cwd(ws_id, pane_id)
            .map(|p| p.to_string_lossy().into_owned())
    }

    pub(crate) fn effective_workspace_cwd(&self, ws_id: WorkspaceId) -> Option<String> {
        let active_pane = self.resolve_target_pane_for_workspace(ws_id);
        self.effective_pane_cwd_string(ws_id, active_pane)
    }

    // -----------------------------------------------------------------------
    // Prompt Submissions & Lightweight Assists (Delegated to AgentRuntime)
    // -----------------------------------------------------------------------

    pub fn submit_ai_prompt(
        &mut self,
        user_text: String,
        forced_screen_snippet: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.submit_ai_prompt_for_pane(None, user_text, forced_screen_snippet, cx);
    }

    pub fn submit_inline_ai_prompt(
        &mut self,
        pane_id: PaneId,
        user_text: String,
        attachments: Vec<ContextAttachment>,
        forced_screen_snippet: Option<String>,
        _cx: &mut Context<Self>,
    ) {
        let Some(ws_id) = self.pane_info(pane_id).map(|p| p.workspace_id) else {
            return;
        };
        if let Some(ui) = self.pane_blocks.get_mut(&pane_id) {
            ui.pinned_to_bottom = true;
            ui.scroll_handle.scroll_to_bottom();
        }
        let mut input = UserInput::inline(pane_id, user_text, attachments);
        input.forced_screen_snippet = forced_screen_snippet;
        self.agent_runtime
            .submit(AgentSessionTarget::Pane { ws_id, pane_id }, input);
    }

    pub fn submit_universal_agent_input(
        &mut self,
        pane_id: PaneId,
        raw: String,
        attachments: Vec<ContextAttachment>,
        _cx: &mut Context<Self>,
    ) {
        let Some(ws_id) = self.pane_info(pane_id).map(|p| p.workspace_id) else {
            return;
        };
        if let Some(ui) = self.pane_blocks.get_mut(&pane_id) {
            ui.pinned_to_bottom = true;
            ui.scroll_handle.scroll_to_bottom();
        }
        self.agent_runtime.submit(
            AgentSessionTarget::Pane { ws_id, pane_id },
            UserInput::universal(pane_id, raw, attachments),
        );
    }

    pub fn generate_nl2cmd_into_warp_input(
        &mut self,
        pane_id: PaneId,
        intent: String,
        _cx: &mut Context<Self>,
    ) {
        self.agent_runtime
            .assist(OneShotAssist::Nl2Cmd { pane_id, intent });
    }

    pub fn schedule_ghost_command_suggestion(
        &mut self,
        pane_id: PaneId,
        after_block_finish: bool,
        _cx: &mut Context<Self>,
    ) {
        if let Some(ui) = self.pane_blocks.get_mut(&pane_id) {
            ui.warp_input.refresh_local_history_ghost();
        }
        let (prefix, mode, has_local_ghost) = match self.pane_blocks.get(&pane_id) {
            Some(ui) => (
                ui.warp_input.text().to_string(),
                ui.warp_input.mode,
                ui.warp_input.ghost_suffix().is_some(),
            ),
            None => {
                self.agent_runtime
                    .assist(OneShotAssist::CancelGhost { pane_id });
                return;
            }
        };
        if mode == WarpInputMode::Agent
            || prefix.contains('\n')
            || prefix.trim_start().starts_with('#')
            || prefix.trim_start().starts_with('/')
            || (!after_block_finish && prefix.trim().len() < 2)
            || (!after_block_finish && has_local_ghost)
        {
            self.agent_runtime
                .assist(OneShotAssist::CancelGhost { pane_id });
            return;
        }
        self.agent_runtime.assist(OneShotAssist::GhostSuggestion {
            pane_id,
            prefix,
            after_block_finish,
        });
    }

    pub fn request_failed_block_quick_fix(
        &mut self,
        pane_id: PaneId,
        block: &CommandBlock,
        _cx: &mut Context<Self>,
    ) {
        self.agent_runtime
            .assist(OneShotAssist::FailedBlockQuickFix {
                pane_id,
                block: block.clone(),
            });
    }

    pub fn submit_ai_prompt_for_pane(
        &mut self,
        target_pane_id: Option<PaneId>,
        user_text: String,
        forced_screen_snippet: Option<String>,
        _cx: &mut Context<Self>,
    ) {
        if user_text.trim().is_empty() {
            return;
        }
        self.ai.open_and_focus();
        let resolved_ws_and_pane = target_pane_id
            .and_then(|pid| self.pane_info(pid).map(|p| (p.workspace_id, pid)))
            .or_else(|| self.active_tab_and_pane().map(|(ws, _, pid)| (ws, pid)));
        let Some((ws_id, _)) = resolved_ws_and_pane
            .or_else(|| self.active_workspace().map(|w| (w.id, PaneId::new())))
        else {
            return;
        };

        let mut input = UserInput::sidebar(user_text);
        input.forced_screen_snippet = forced_screen_snippet;
        input.preferred_pane = target_pane_id;
        self.ai.scroll_handle.scroll_to_bottom();
        self.agent_runtime
            .submit(AgentSessionTarget::Workspace(ws_id), input);
    }

    pub fn diagnose_pane_error(
        &mut self,
        pane_id: PaneId,
        summary_line: String,
        snippet: String,
        _cx: &mut Context<Self>,
    ) {
        self.bridge.send(ClientRequest::FocusPane { pane_id });
        let Some(ws_id) = self.pane_info(pane_id).map(|p| p.workspace_id) else {
            return;
        };
        let in_blocks_mode = self
            .pane_blocks
            .get(&pane_id)
            .is_some_and(|ui| ui.view_mode == PaneViewMode::Blocks);
        let inline = in_blocks_mode && !self.ai.sidebar_open;
        if !inline {
            self.ai.open_and_focus();
        }
        let target = if inline {
            AgentSessionTarget::Pane { ws_id, pane_id }
        } else {
            AgentSessionTarget::Workspace(ws_id)
        };
        self.agent_runtime
            .control_run(target, RunControl::SetAgentMode(AiAgentMode::Diagnose));
        self.agent_runtime.submit(
            target,
            UserInput::diagnose_pane(pane_id, summary_line, snippet, inline),
        );
    }

    pub fn ask_ai_about_selection(
        &mut self,
        pane_id: PaneId,
        selected: String,
        _cx: &mut Context<Self>,
    ) {
        self.selection = None;
        self.context_menu = None;
        self.bridge.send(ClientRequest::FocusPane { pane_id });
        let Some(ws_id) = self.pane_info(pane_id).map(|p| p.workspace_id) else {
            return;
        };
        let snippet = self
            .screens
            .get(&pane_id)
            .map(|s| extract_screen_text(&s.rows_data, 25));
        let in_blocks_mode = self
            .pane_blocks
            .get(&pane_id)
            .is_some_and(|ui| ui.view_mode == PaneViewMode::Blocks);
        let inline = in_blocks_mode && !self.ai.sidebar_open;
        if !inline {
            self.ai.open_and_focus();
        }
        let target = if inline {
            AgentSessionTarget::Pane { ws_id, pane_id }
        } else {
            AgentSessionTarget::Workspace(ws_id)
        };
        self.agent_runtime.submit(
            target,
            UserInput::ask_selection(pane_id, selected, snippet, inline),
        );
    }

    // -----------------------------------------------------------------------
    // Approval / Reject / Undo / Fill / Continue Forwarding
    // -----------------------------------------------------------------------

    pub fn approve_pending_ai_action(&mut self, cx: &mut Context<Self>) {
        if let Some(ws_id) = self.active_workspace().map(|w| w.id) {
            self.approve_pending_ai_action_for(AgentSessionTarget::Workspace(ws_id), cx);
        }
    }

    pub fn approve_pending_ai_action_for(
        &mut self,
        target: AgentSessionTarget,
        _cx: &mut Context<Self>,
    ) {
        self.agent_runtime
            .resolve_action(target, ActionDecision::Approve);
    }

    pub fn undo_last_ai_file_patch(&mut self, cx: &mut Context<Self>) {
        if let Some(ws_id) = self.active_workspace().map(|w| w.id) {
            self.undo_last_ai_file_patch_for(AgentSessionTarget::Workspace(ws_id), cx);
        }
    }

    pub fn undo_last_ai_file_patch_for(
        &mut self,
        target: AgentSessionTarget,
        _cx: &mut Context<Self>,
    ) {
        self.agent_runtime
            .control_run(target, RunControl::UndoLastPatch);
    }

    pub fn open_path_in_external_app(
        &mut self,
        path: std::path::PathBuf,
        cx: &mut Context<Self>,
    ) {
        let disp = path.display().to_string();
        if win32_window::open_file_in_external_app(&disp) {
            self.show_toast(format!("已在外部程序打开: {disp}"), cx);
        } else {
            self.show_toast(format!("无法打开文件: {disp}"), cx);
        }
    }

    pub fn fill_pending_command_to_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ws_id) = self.active_workspace().map(|w| w.id) {
            self.fill_pending_command_to_terminal_for(
                AgentSessionTarget::Workspace(ws_id),
                window,
                cx,
            );
        }
    }

    pub fn fill_pending_command_to_terminal_for(
        &mut self,
        target: AgentSessionTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.agent_runtime
            .resolve_action(target, ActionDecision::FillToTerminal);
        self.ai.unfocus_input();
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn reject_pending_ai_action(&mut self, cx: &mut Context<Self>) {
        if let Some(ws_id) = self.active_workspace().map(|w| w.id) {
            self.reject_pending_ai_action_for(AgentSessionTarget::Workspace(ws_id), cx);
        }
    }

    pub fn reject_pending_ai_action_for(
        &mut self,
        target: AgentSessionTarget,
        _cx: &mut Context<Self>,
    ) {
        self.agent_runtime
            .resolve_action(target, ActionDecision::Reject);
    }
}
