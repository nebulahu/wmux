use crate::ai::{
    AiStreamEvent, COMPACTION_KEEP_RECENT_MESSAGES, COMPACTION_TRIGGER_BYTES, ChatMessage,
    MAX_AUTO_AGENT_STEPS, MAX_CONVERSATION_TURNS, ToolCall, build_agent_system_prompt,
    compact_conversation_messages, extract_screen_text, stream_ai_chat, truncate_tool_output,
};
use crate::ai_tools::{
    DiffLineKind, MAX_TOOL_OUTPUT_BYTES, MAX_TOOL_READ_LINES, PathAccess, PreparedFilePatch,
    apply_prepared_patch, builtin_tool_definitions, check_read_path_access,
    check_write_path_access, detect_pane_busy_reason, evaluate_run_command_risk,
    execute_git_inspect, execute_list_directory, execute_read_file, execute_search_files,
    format_panes_list, normalize_path, prepare_edit_file, prepare_write_file,
    resolve_pane_in_workspace, undo_file_patch, wrap_cmd_completion_command,
};
use crate::config::AppConfig;
use crate::mcp_client::{
    DEFAULT_MCP_TIMEOUT_MS, MCP_DISCOVERY_TIMEOUT_MS, McpToolSpec, call_server_tool_blocking,
    discover_all_mcp_tools, mcp_tool_to_openai_schema,
};
use crate::ui::ai_panel::{
    ActiveAgentRun, ActiveRunPhase, AgentDisplayItem, AiSettingsModal, ApprovalTarget,
    CommandInterruptKind, CommandWaitMode, PendingAgentAction, ToolExecutionQueue, ToolStepStatus,
    WorkspaceAgentSession, delete_workspace_session_at, extract_incremental_pane_output,
    workspace_session_path,
};
use crate::ui::app_view::WmuxApp;
use crate::ui::code_editor::CodeEditorState;
use gpui::{Context, Window};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::sync::oneshot;
use wmux_protocol::ipc::ClientRequest;
use wmux_protocol::layout::SplitAxis;
use wmux_protocol::model::{PaneId, PaneInfo, WorkspaceId};

impl WmuxApp {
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
            updated.sidebar_width = (self.ai.sidebar_width.round() as u16).clamp(280, 640);
            updated.auto_approve_safe = self.config.ai.auto_approve_safe;
            updated.profiles = self.config.ai.profiles.clone();
            updated.mcp_servers = self.config.ai.mcp_servers.clone();
            // Editing settings directly applies to default `[ai]` (clears active_profile override)
            // unless an active profile matches, in which case update that profile in place!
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
                // Preserve top-level fallback fields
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
            self.config.ai = updated;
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
        // Cycle: None (default) -> profiles[0] -> profiles[1] -> ... -> None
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

    pub fn toggle_ai_auto_approve_safe(&mut self, cx: &mut Context<Self>) {
        self.config.ai.auto_approve_safe = !self.config.ai.auto_approve_safe;
        if let Err(err) = AppConfig::save_ai_config(&self.config.ai) {
            tracing::warn!("failed to persist [ai] auto_approve_safe: {err}");
        } else {
            self.refresh_config_stamp();
        }
        let msg = if self.config.ai.auto_approve_safe {
            "✓ 已开启只读探测命令自动执行"
        } else {
            "已切换为全部命令手动确认模式"
        };
        self.show_toast(msg, cx);
    }

    pub fn toggle_ai_attach_screen(&mut self, cx: &mut Context<Self>) {
        if let Some(ws) = self.active_workspace() {
            let ws_id = ws.id;
            let sess = self.ai.session_mut(ws_id);
            sess.attach_screen = !sess.attach_screen;
            cx.notify();
        }
    }

    pub fn ensure_ai_session_loaded(&mut self, ws_id: WorkspaceId) {
        if !self.ai.loaded_persisted_sessions.insert(ws_id) {
            return;
        }
        if self.ai.sessions.contains_key(&ws_id) {
            return;
        }
        let path = workspace_session_path(ws_id);
        if let Some(loaded) = WorkspaceAgentSession::load_from_path(&path) {
            self.ai.sessions.insert(ws_id, loaded);
        }
    }

    pub fn persist_ai_session(&self, ws_id: WorkspaceId) {
        if let Some(sess) = self.ai.sessions.get(&ws_id) {
            let path = workspace_session_path(ws_id);
            if sess.messages.is_empty() && sess.display_items.is_empty() {
                delete_workspace_session_at(&path);
            } else {
                let extra_secrets = self.config.ai.all_known_api_keys();
                if let Err(err) = sess.save_to_path_with_secrets(ws_id, &path, &extra_secrets) {
                    tracing::warn!("failed to persist AI session for {ws_id}: {err}");
                }
            }
        }
    }

    pub fn clear_active_ai_conversation(&mut self, cx: &mut Context<Self>) {
        if let Some(ws) = self.active_workspace() {
            let ws_id = ws.id;
            self.ai.session_mut(ws_id).reset_conversation();
            delete_workspace_session_at(&workspace_session_path(ws_id));
            cx.notify();
        }
    }

    pub fn stop_active_ai_run(&mut self, cx: &mut Context<Self>) {
        if let Some(ws) = self.active_workspace() {
            let ws_id = ws.id;
            let sess = self.ai.session_mut(ws_id);
            if sess.cancel_active_run() {
                Self::repair_dangling_tool_calls(&mut sess.messages, "用户已手动停止当前轮次");
                sess.display_items.push(AgentDisplayItem::SystemNotice {
                    text: "已停止当前智能体执行。".to_string(),
                    is_error: false,
                });
                self.persist_ai_session(ws_id);
                self.ai.scroll_handle.scroll_to_bottom();
                cx.notify();
            }
        }
    }

    pub fn interrupt_waiting_ai_command(
        &mut self,
        kind: CommandInterruptKind,
        cx: &mut Context<Self>,
    ) {
        let Some(ws_id) = self.active_workspace().map(|w| w.id) else {
            return;
        };
        let mut ctrl_c_pane: Option<PaneId> = None;
        if let Some(sess) = self.ai.sessions.get_mut(&ws_id)
            && let Some(run) = &mut sess.active_run
            && let ActiveRunPhase::WaitingCommand {
                pane_id,
                interrupt_tx,
                ..
            } = &mut run.phase
        {
            if kind == CommandInterruptKind::SendCtrlC {
                ctrl_c_pane = Some(*pane_id);
            }
            if let Some(tx) = interrupt_tx.take() {
                let _ = tx.send(kind);
            }
        }
        if let Some(pid) = ctrl_c_pane {
            self.ai.busy_panes.remove(&pid);
            self.bridge.send(ClientRequest::SendInput {
                pane_id: pid,
                data: vec![0x03],
            });
        }
        cx.notify();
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

    fn repair_dangling_tool_calls(messages: &mut Vec<ChatMessage>, reason: &str) {
        let Some(last_assistant_idx) = messages
            .iter()
            .rposition(|m| m.role == crate::ai::ChatRole::Assistant)
        else {
            return;
        };
        let expected_calls = messages[last_assistant_idx].tool_calls.clone();
        if expected_calls.is_empty() {
            return;
        }
        let answered_ids: std::collections::HashSet<String> = messages[last_assistant_idx + 1..]
            .iter()
            .filter_map(|m| m.tool_call_id.clone())
            .collect();
        for tc in expected_calls {
            if !answered_ids.contains(&tc.id) {
                messages.push(ChatMessage::tool(tc.id, tc.name, reason.to_string()));
            }
        }
    }

    pub fn submit_ai_prompt(
        &mut self,
        user_text: String,
        forced_screen_snippet: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let trimmed = user_text.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        self.ai.open_and_focus();

        if !self.config.ai.is_ready() {
            if let Some(ws_id) = self.active_workspace().map(|w| w.id) {
                self.ai
                    .session_mut(ws_id)
                    .display_items
                    .push(AgentDisplayItem::SystemNotice {
                        text: "尚未配置 AI API Key，请先在弹窗中配置百炼 Qwen / DeepSeek / OpenAI 或本地 Ollama。".to_string(),
                        is_error: true,
                    });
            }
            self.open_ai_settings(cx);
            return;
        }

        let Some((ws_id, _, active_pane_id)) = self.active_tab_and_pane() else {
            return;
        };
        self.ensure_ai_session_loaded(ws_id);

        let auto_snippet = {
            let sess = self.ai.session_mut(ws_id);
            let _ = sess.cancel_active_run();
            sess.pending_action = None;
            Self::repair_dangling_tool_calls(&mut sess.messages, "用户发起了新问题，跳过未执行操作");
            let take_attach = sess.attach_screen;
            sess.attach_screen = false;
            take_attach
        };

        let screen_snippet = forced_screen_snippet.or_else(|| {
            if auto_snippet {
                self.screens
                    .get(&active_pane_id)
                    .map(|s| extract_screen_text(&s.rows_data, 40))
                    .filter(|s| !s.trim().is_empty())
            } else {
                None
            }
        });

        let attached_screen = screen_snippet.is_some();
        let wire_prompt = match screen_snippet {
            Some(snippet) => format!(
                "{trimmed}\n\n【附带当前焦点分屏 #{} 近期屏幕输出】\n```\n{}\n```",
                active_pane_id.short(),
                truncate_tool_output(&snippet, 80, 4096)
            ),
            None => trimmed.clone(),
        };

        {
            let sess = self.ai.session_mut(ws_id);
            sess.display_items.push(AgentDisplayItem::UserBubble {
                prompt: trimmed,
                attached_screen,
            });
            sess.messages.push(ChatMessage::user(wire_prompt));
        }

        self.ai.scroll_handle.scroll_to_bottom();
        self.start_agent_llm_step(ws_id, 0, false, cx);
    }

    pub fn diagnose_pane_error(
        &mut self,
        pane_id: PaneId,
        summary_line: String,
        snippet: String,
        cx: &mut Context<Self>,
    ) {
        self.bridge.send(ClientRequest::FocusPane { pane_id });
        let prompt = format!("请诊断以下终端命令异常原因，并协助定位修复：{summary_line}");
        self.submit_ai_prompt(prompt, Some(snippet), cx);
    }

    pub fn ask_ai_about_selection(
        &mut self,
        pane_id: PaneId,
        selected: String,
        cx: &mut Context<Self>,
    ) {
        self.selection = None;
        self.context_menu = None;
        self.bridge.send(ClientRequest::FocusPane { pane_id });
        let snippet = self
            .screens
            .get(&pane_id)
            .map(|s| extract_screen_text(&s.rows_data, 25));
        let prompt = format!("请解释以下终端选中文本，若包含报错或操作意图请给出方案：\n```\n{selected}\n```");
        self.submit_ai_prompt(prompt, snippet, cx);
    }

    pub fn approve_pending_ai_action(&mut self, cx: &mut Context<Self>) {
        let Some(ws_id) = self.active_workspace().map(|w| w.id) else {
            return;
        };
        let pending = self
            .ai
            .sessions
            .get_mut(&ws_id)
            .and_then(|s| s.pending_action.take());
        match pending {
            Some(PendingAgentAction::Approval {
                call_id,
                target: ApprovalTarget::WritePatch { patch, .. },
                mut queue,
            }) => {
                let front = queue.pending_calls.pop_front();
                queue.auto_steps_used += 1;
                let tool_name = front
                    .as_ref()
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "edit_file".to_string());
                let (status, msg) = match apply_prepared_patch(&patch) {
                    Ok(undo_entry) => {
                        let path_disp = patch.path.display().to_string();
                        if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
                            sess.push_undo(undo_entry);
                        }
                        if self.editor.as_ref().is_some_and(|ed| {
                            !ed.is_dirty() && paths_match_case_aware(ed.path(), &patch.path)
                        }) && let Ok(reloaded) = CodeEditorState::open_file(&patch.path, None)
                        {
                            self.editor = Some(reloaded);
                        }
                        self.show_toast(
                            format!("✓ 已写入 {} (+{} / -{})", path_disp, patch.added_lines, patch.removed_lines),
                            cx,
                        );
                        (
                            ToolStepStatus::Completed,
                            format!(
                                "已写入 `{}`（+{} 行 / -{} 行，已加入 AI 撤回栈）。",
                                path_disp, patch.added_lines, patch.removed_lines
                            ),
                        )
                    }
                    Err(err) => (ToolStepStatus::Error, format!("写入文件失败: {err:#}")),
                };
                self.finish_single_tool_call(
                    ws_id, &call_id, &tool_name, msg, status, queue, cx,
                );
            }
            Some(PendingAgentAction::Approval { mut queue, .. }) => {
                queue.approved_current = true;
                self.advance_agent_tool_queue(ws_id, queue, cx);
            }
            _ => {}
        }
    }

    pub fn undo_last_ai_file_patch(&mut self, cx: &mut Context<Self>) {
        let Some(ws_id) = self.active_workspace().map(|w| w.id) else {
            return;
        };
        let entry = self
            .ai
            .sessions
            .get_mut(&ws_id)
            .and_then(|s| s.undo_stack.pop());
        let Some(entry) = entry else {
            return;
        };
        let path_disp = entry.path.display().to_string();
        match undo_file_patch(&entry) {
            Ok(summary) => {
                if self.editor.as_ref().is_some_and(|ed| {
                    !ed.is_dirty() && paths_match_case_aware(ed.path(), &entry.path)
                }) {
                    if entry.original_bytes.is_some() {
                        if let Ok(reloaded) = CodeEditorState::open_file(&entry.path, None) {
                            self.editor = Some(reloaded);
                        }
                    } else {
                        self.editor = None;
                    }
                }
                if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
                    sess.display_items.push(AgentDisplayItem::SystemNotice {
                        text: format!("↶ {summary}"),
                        is_error: false,
                    });
                }
                self.persist_ai_session(ws_id);
                self.show_toast(format!("↶ 已撤回修改: {path_disp}"), cx);
            }
            Err(err) => {
                if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
                    sess.display_items.push(AgentDisplayItem::SystemNotice {
                        text: format!("撤回失败 ({path_disp}): {err:#}"),
                        is_error: true,
                    });
                }
                self.show_toast("撤回文件修改失败", cx);
            }
        }
        self.ai.scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    pub fn open_patch_diff_in_editor(
        &mut self,
        patch: &PreparedFilePatch,
        cx: &mut Context<Self>,
    ) {
        let mut lines = Vec::with_capacity(patch.diff_lines.len() + 3);
        lines.push(format!("--- a/{}", patch.path.display()));
        lines.push(format!("+++ b/{}", patch.path.display()));
        lines.push(format!("@@ {} @@", patch.summary));
        for dl in &patch.diff_lines {
            let prefix = match dl.kind {
                DiffLineKind::Insert => "+",
                DiffLineKind::Delete => "-",
                DiffLineKind::Context => " ",
            };
            let ln = match dl.kind {
                DiffLineKind::Delete => dl
                    .old_line
                    .map(|n| format!("{n:>4}     "))
                    .unwrap_or_else(|| "         ".to_string()),
                DiffLineKind::Insert => dl
                    .new_line
                    .map(|n| format!("     {n:>4}"))
                    .unwrap_or_else(|| "         ".to_string()),
                DiffLineKind::Context => match (dl.old_line, dl.new_line) {
                    (Some(o), Some(n)) => format!("{o:>4} {n:>4}"),
                    _ => "         ".to_string(),
                },
            };
            lines.push(format!("{ln} {prefix} {}", dl.text));
        }
        let body = lines.join("\n");
        self.editor = Some(CodeEditorState::open_diff_preview(
            &patch.path,
            &patch.summary,
            &body,
        ));
        cx.notify();
    }

    pub fn open_path_in_editor(
        &mut self,
        path: std::path::PathBuf,
        line: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        match CodeEditorState::open_file(&path, line) {
            Ok(ed) => {
                self.editor = Some(ed);
                cx.notify();
            }
            Err(err) => {
                self.show_toast(format!("打开编辑器失败: {err:#}"), cx);
            }
        }
    }

    pub fn fill_pending_command_to_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ws_id) = self.active_workspace().map(|w| w.id) else {
            return;
        };
        let pending = self
            .ai
            .sessions
            .get_mut(&ws_id)
            .and_then(|s| s.pending_action.take());
        if let Some(PendingAgentAction::Approval {
            call_id,
            target: ApprovalTarget::RunCommand {
                pane_id, command, ..
            },
            mut queue,
        }) = pending
        {
            if let Some(front) = queue.pending_calls.pop_front()
                && let Some(sess) = self.ai.sessions.get_mut(&ws_id)
            {
                sess.update_tool_step(
                    &call_id,
                    ToolStepStatus::Rejected,
                    Some("已填入终端交由用户手动编辑".to_string()),
                );
                sess.messages.push(ChatMessage::tool(
                    front.id,
                    front.name,
                    "用户选择将该命令填入终端自行编辑执行，智能体无需重复发送此命令。".to_string(),
                ));
                while let Some(rem) = queue.pending_calls.pop_front() {
                    sess.update_tool_step(&rem.id, ToolStepStatus::Rejected, None);
                    sess.messages.push(ChatMessage::tool(
                        rem.id,
                        rem.name,
                        "前序命令已转交用户手动编辑，跳过后续工具调用。".to_string(),
                    ));
                }
            }
            self.persist_ai_session(ws_id);
            self.ai.unfocus_input();
            self.send_command_to_pane(pane_id, &command, false, cx);
            window.focus(&self.focus_handle);
        }
    }

    pub fn reject_pending_ai_action(&mut self, cx: &mut Context<Self>) {
        let Some(ws_id) = self.active_workspace().map(|w| w.id) else {
            return;
        };
        let pending = self
            .ai
            .sessions
            .get_mut(&ws_id)
            .and_then(|s| s.pending_action.take());
        match pending {
            Some(PendingAgentAction::Approval {
                call_id, mut queue, ..
            }) => {
                if let Some(front) = queue.pending_calls.pop_front()
                    && let Some(sess) = self.ai.sessions.get_mut(&ws_id)
                {
                    sess.update_tool_step(
                        &call_id,
                        ToolStepStatus::Rejected,
                        Some("用户已拒绝此操作".to_string()),
                    );
                    sess.messages.push(ChatMessage::tool(
                        front.id,
                        front.name,
                        "用户拒绝执行该操作，请勿重复请求相同高危操作，请改用其他安全方案或直接说明步骤。".to_string(),
                    ));
                }
                queue.approved_current = false;
                self.advance_agent_tool_queue(ws_id, queue, cx);
            }
            Some(PendingAgentAction::StepLimitPause { .. }) => {
                if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
                    sess.display_items.push(AgentDisplayItem::SystemNotice {
                        text: "已结束本轮自动执行，您可以继续输入补充指令。".to_string(),
                        is_error: false,
                    });
                }
                self.persist_ai_session(ws_id);
                cx.notify();
            }
            None => {}
        }
    }

    pub fn continue_step_limit_ai_action(&mut self, cx: &mut Context<Self>) {
        let Some(ws_id) = self.active_workspace().map(|w| w.id) else {
            return;
        };
        let pending = self
            .ai
            .sessions
            .get_mut(&ws_id)
            .and_then(|s| s.pending_action.take());
        if let Some(PendingAgentAction::StepLimitPause {
            tools_downgraded, ..
        }) = pending
        {
            self.start_agent_llm_step(ws_id, 0, tools_downgraded, cx);
        }
    }

    fn start_agent_llm_step(
        &mut self,
        ws_id: WorkspaceId,
        auto_steps_used: usize,
        tools_downgraded: bool,
        cx: &mut Context<Self>,
    ) {
        let ws_info = self.state.workspaces.iter().find(|w| w.id == ws_id);
        let ws_cwd = ws_info.and_then(|w| w.cwd.clone());
        let active_pane = ws_info
            .and_then(|w| w.tabs.iter().find(|t| t.id == w.active_tab))
            .and_then(|t| self.pane_info(t.active_pane));
        let shell_name = active_pane
            .map(|p| p.shell.name.clone())
            .unwrap_or_else(|| "PowerShell".to_string());
        let active_pane_desc = active_pane
            .map(|p| {
                format!(
                    "pane_id={} (短ID: {}, 标题: {}, 目录: {})",
                    p.id,
                    p.id.short(),
                    p.title,
                    p.cwd.as_deref().unwrap_or("~")
                )
            })
            .unwrap_or_else(|| "(无活动分屏)".to_string());

        let system_prompt =
            build_agent_system_prompt(&shell_name, ws_cwd.as_deref(), &active_pane_desc);
        let ai_cfg = self.config.ai.clone();
        let cached_mcp_tools = self.ai.mcp_tools_cache.clone();
        let need_mcp_discovery = !tools_downgraded
            && !self.ai.mcp_tools_loaded
            && ai_cfg.mcp_servers.iter().any(|s| s.enabled);
        let mut tools = if tools_downgraded {
            Vec::new()
        } else {
            let mut t = builtin_tool_definitions();
            for spec in &cached_mcp_tools {
                t.push(mcp_tool_to_openai_schema(spec));
            }
            t
        };

        let run_id = self.ai.next_run_id();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_for_thread = cancel_flag.clone();

        let (messages_snapshot, bubble_id) = {
            let sess = self.ai.session_mut(ws_id);
            if let Some(report) = compact_conversation_messages(
                &mut sess.messages,
                MAX_CONVERSATION_TURNS,
                COMPACTION_TRIGGER_BYTES,
                COMPACTION_KEEP_RECENT_MESSAGES,
            ) {
                sess.display_items.push(AgentDisplayItem::SystemNotice {
                    text: format!(
                        "🗜 已自动压缩较早 {} 条上下文为摘要，保留最近 {} 条对话。",
                        report.compacted_messages, report.kept_messages
                    ),
                    is_error: false,
                });
            }
            let bid = sess.alloc_item_id();
            sess.display_items.push(AgentDisplayItem::AssistantBubble {
                id: bid,
                reasoning: String::new(),
                reasoning_expanded: false,
                content: String::new(),
                streaming: true,
            });
            sess.active_run = Some(ActiveAgentRun {
                run_id,
                cancel_flag,
                phase: ActiveRunPhase::StreamingLlm,
            });
            (sess.messages.clone(), bid)
        };
        self.ai.scroll_handle.scroll_to_bottom();
        cx.notify();

        enum WorkerMsg {
            McpDiscovered(Vec<McpToolSpec>, Vec<String>),
            Stream(AiStreamEvent),
            Done(anyhow::Result<crate::ai::AssistantTurnOutput>),
        }

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<WorkerMsg>();
        std::thread::Builder::new()
            .name("wmux-ai-stream".to_string())
            .spawn(move || {
                if need_mcp_discovery {
                    let (discovered, warnings) = discover_all_mcp_tools(
                        &ai_cfg.mcp_servers,
                        MCP_DISCOVERY_TIMEOUT_MS,
                        &cancel_for_thread,
                    );
                    for spec in &discovered {
                        tools.push(mcp_tool_to_openai_schema(spec));
                    }
                    let _ = tx.send(WorkerMsg::McpDiscovered(discovered, warnings));
                }
                let tx_stream = tx.clone();
                let res = stream_ai_chat(
                    &ai_cfg,
                    &system_prompt,
                    &messages_snapshot,
                    &tools,
                    &cancel_for_thread,
                    move |ev| {
                        let _ = tx_stream.send(WorkerMsg::Stream(ev));
                    },
                );
                let _ = tx.send(WorkerMsg::Done(res));
            })
            .ok();

        cx.spawn(async move |this, cx| {
            let mut saw_done = false;
            while let Some(msg) = rx.recv().await {
                if matches!(msg, WorkerMsg::Done(_)) {
                    saw_done = true;
                }
                let keep_going = this.update(cx, |app, cx| {
                    let is_current = app
                        .ai
                        .sessions
                        .get(&ws_id)
                        .and_then(|s| s.active_run.as_ref())
                        .is_some_and(|r| r.run_id == run_id);
                    if !is_current {
                        return false;
                    }

                    match msg {
                        WorkerMsg::McpDiscovered(specs, warnings) => {
                            app.ai.mcp_tools_cache = specs;
                            app.ai.mcp_tools_loaded = true;
                            if let Some(sess) = app.ai.sessions.get_mut(&ws_id) {
                                for w in warnings {
                                    sess.display_items.push(AgentDisplayItem::SystemNotice {
                                        text: w,
                                        is_error: false,
                                    });
                                }
                            }
                            cx.notify();
                            true
                        }
                        WorkerMsg::Stream(ev) => {
                            if let Some(sess) = app.ai.sessions.get_mut(&ws_id) {
                                match ev {
                                    AiStreamEvent::Notice(notice) => {
                                        sess.display_items.push(AgentDisplayItem::SystemNotice {
                                            text: notice,
                                            is_error: false,
                                        });
                                    }
                                    AiStreamEvent::ReasoningDelta(delta) => {
                                        if let Some(AgentDisplayItem::AssistantBubble {
                                            reasoning,
                                            ..
                                        }) = sess.display_items.iter_mut().rev().find(|it| {
                                            matches!(
                                                it,
                                                AgentDisplayItem::AssistantBubble { id, .. }
                                                    if *id == bubble_id
                                            )
                                        }) {
                                            reasoning.push_str(&delta);
                                        }
                                    }
                                    AiStreamEvent::ContentDelta(delta) => {
                                        if let Some(AgentDisplayItem::AssistantBubble {
                                            content,
                                            ..
                                        }) = sess.display_items.iter_mut().rev().find(|it| {
                                            matches!(
                                                it,
                                                AgentDisplayItem::AssistantBubble { id, .. }
                                                    if *id == bubble_id
                                            )
                                        }) {
                                            content.push_str(&delta);
                                        }
                                    }
                                    AiStreamEvent::ToolCallStarted { .. } => {}
                                }
                            }
                            app.ai.scroll_handle.scroll_to_bottom();
                            cx.notify();
                            true
                        }
                        WorkerMsg::Done(result) => {
                            let mut next_queue: Option<ToolExecutionQueue> = None;
                            if let Some(sess) = app.ai.sessions.get_mut(&ws_id) {
                                // Mark bubble finished or remove empty placeholder on pure tool-call turns.
                                if let Some(pos) = sess.display_items.iter().rposition(|it| {
                                    matches!(
                                        it,
                                        AgentDisplayItem::AssistantBubble { id, .. }
                                            if *id == bubble_id
                                    )
                                }) {
                                    let remove_empty = match &sess.display_items[pos] {
                                        AgentDisplayItem::AssistantBubble {
                                            content,
                                            reasoning,
                                            ..
                                        } => content.trim().is_empty() && reasoning.trim().is_empty(),
                                        _ => false,
                                    };
                                    if remove_empty {
                                        sess.display_items.remove(pos);
                                    } else if let AgentDisplayItem::AssistantBubble {
                                        streaming,
                                        ..
                                    } = &mut sess.display_items[pos]
                                    {
                                        *streaming = false;
                                    }
                                }

                                match result {
                                    Ok(out) => {
                                        sess.messages.push(ChatMessage::assistant(
                                            out.content.clone(),
                                            out.reasoning.clone(),
                                            out.tool_calls.clone(),
                                        ));
                                        if out.tool_calls.is_empty() {
                                            sess.active_run = None;
                                        } else {
                                            for tc in &out.tool_calls {
                                                let summary = summarize_tool_call(tc);
                                                sess.display_items.push(
                                                    AgentDisplayItem::ToolStep {
                                                        call_id: tc.id.clone(),
                                                        name: tc.name.clone(),
                                                        summary,
                                                        status: ToolStepStatus::Running,
                                                        output_preview: None,
                                                        expanded: false,
                                                    },
                                                );
                                            }
                                            next_queue = Some(ToolExecutionQueue {
                                                run_id,
                                                auto_steps_used,
                                                tools_downgraded: out.tools_downgraded
                                                    || tools_downgraded,
                                                pending_calls: out.tool_calls.into(),
                                                approved_current: false,
                                            });
                                        }
                                    }
                                    Err(err) => {
                                        sess.active_run = None;
                                        sess.display_items.push(AgentDisplayItem::SystemNotice {
                                            text: format!("{err:#}"),
                                            is_error: true,
                                        });
                                    }
                                }
                            }
                            app.ai.scroll_handle.scroll_to_bottom();
                            cx.notify();
                            if let Some(q) = next_queue {
                                app.persist_ai_session(ws_id);
                                app.advance_agent_tool_queue(ws_id, q, cx);
                            } else {
                                app.persist_ai_session(ws_id);
                            }
                            false
                        }
                    }
                });
                if keep_going.is_err() || !keep_going.unwrap_or(false) {
                    break;
                }
            }
            // Guarantee cleanup if the worker thread failed to spawn or panicked before `Done`.
            if !saw_done {
                let _ = this.update(cx, |app, cx| {
                    if let Some(sess) = app.ai.sessions.get_mut(&ws_id)
                        && sess.active_run.as_ref().is_some_and(|r| r.run_id == run_id)
                    {
                        sess.active_run = None;
                        for it in sess.display_items.iter_mut().rev() {
                            if let AgentDisplayItem::AssistantBubble { id, streaming, .. } = it
                                && *id == bubble_id
                            {
                                *streaming = false;
                                break;
                            }
                        }
                        sess.display_items.push(AgentDisplayItem::SystemNotice {
                            text: "AI 请求后台线程意外中止，请重试。".to_string(),
                            is_error: true,
                        });
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn advance_agent_tool_queue(
        &mut self,
        ws_id: WorkspaceId,
        mut queue: ToolExecutionQueue,
        cx: &mut Context<Self>,
    ) {
        let Some(call) = queue.pending_calls.pop_front() else {
            if queue.auto_steps_used >= MAX_AUTO_AGENT_STEPS {
                if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
                    sess.active_run = None;
                    sess.pending_action = Some(PendingAgentAction::StepLimitPause {
                        steps_executed: queue.auto_steps_used,
                        tools_downgraded: queue.tools_downgraded,
                    });
                }
                self.ai.scroll_handle.scroll_to_bottom();
                cx.notify();
            } else {
                self.start_agent_llm_step(
                    ws_id,
                    queue.auto_steps_used,
                    queue.tools_downgraded,
                    cx,
                );
            }
            return;
        };

        let was_approved = queue.approved_current;
        queue.approved_current = false;

        let args: serde_json::Value =
            serde_json::from_str(&call.arguments).unwrap_or_else(|_| serde_json::json!({}));
        let ws_info = self.state.workspaces.iter().find(|w| w.id == ws_id);
        let ws_root_buf = ws_info.and_then(|w| w.cwd.as_deref()).map(std::path::PathBuf::from);
        let default_pane = ws_info
            .and_then(|w| w.tabs.iter().find(|t| t.id == w.active_tab))
            .map(|t| t.active_pane);
        let ws_panes: Vec<PaneInfo> = self
            .state
            .panes
            .iter()
            .filter(|p| p.workspace_id == ws_id)
            .cloned()
            .collect();

        match call.name.as_str() {
            "list_directory" | "read_file" | "search_files" | "git_inspect" => {
                let raw_path = match call.name.as_str() {
                    "git_inspect" => ws_root_buf
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| ".".to_string()),
                    _ => args
                        .get("path")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(ToString::to_string)
                        .or_else(|| {
                            ws_root_buf
                                .as_ref()
                                .map(|p| p.to_string_lossy().into_owned())
                        })
                        .unwrap_or_else(|| ".".to_string()),
                };
                let check_sensitive = call.name == "read_file";
                let access = check_read_path_access(
                    &raw_path,
                    ws_root_buf.as_deref(),
                    check_sensitive,
                );
                let resolved_path = match access {
                    PathAccess::Allowed(p) => p,
                    PathAccess::RequiresApproval {
                        resolved_path,
                        reason,
                        risk,
                    } if !was_approved => {
                        let cid = call.id.clone();
                        queue.pending_calls.push_front(call);
                        if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
                            sess.active_run = None;
                            sess.update_tool_step(&cid, ToolStepStatus::AwaitingApproval, None);
                            sess.pending_action = Some(PendingAgentAction::Approval {
                                call_id: cid,
                                target: ApprovalTarget::ReadPath {
                                    resolved_path,
                                    reason,
                                    risk,
                                },
                                queue,
                            });
                        }
                        self.ai.scroll_handle.scroll_to_bottom();
                        cx.notify();
                        return;
                    }
                    PathAccess::RequiresApproval { resolved_path, .. } => resolved_path,
                };

                queue.auto_steps_used += 1;
                let tool_run_id = queue.run_id;
                if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
                    sess.update_tool_step(&call.id, ToolStepStatus::Running, None);
                    if sess.active_run.is_none() {
                        sess.active_run = Some(ActiveAgentRun {
                            run_id: tool_run_id,
                            cancel_flag: Arc::new(AtomicBool::new(false)),
                            phase: ActiveRunPhase::StreamingLlm,
                        });
                    }
                }
                cx.notify();

                let tool_name = call.name.clone();
                let call_id = call.id.clone();
                let start_line = args
                    .get("start_line")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);
                let end_line = args
                    .get("end_line")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);
                let pattern = args
                    .get("pattern")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let include_diff = args
                    .get("include_diff")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);

                let (tx, rx) = oneshot::channel::<String>();
                std::thread::Builder::new()
                    .name("wmux-ai-tool".to_string())
                    .spawn(move || {
                        let out = match tool_name.as_str() {
                            "list_directory" => execute_list_directory(&resolved_path),
                            "read_file" => execute_read_file(&resolved_path, start_line, end_line),
                            "search_files" => execute_search_files(&resolved_path, &pattern),
                            "git_inspect" => execute_git_inspect(&resolved_path, include_diff),
                            _ => String::new(),
                        };
                        let _ = tx.send(out);
                    })
                    .ok();

                let t_name = call.name.clone();
                cx.spawn(async move |this, cx| {
                    let output = rx
                        .await
                        .unwrap_or_else(|_| "本地工具执行异常中断".to_string());
                    let _ = this.update(cx, |app, cx| {
                        let is_current = app
                            .ai
                            .sessions
                            .get(&ws_id)
                            .and_then(|s| s.active_run.as_ref())
                            .is_some_and(|r| r.run_id == tool_run_id);
                        if !is_current {
                            return;
                        }
                        app.finish_single_tool_call(
                            ws_id,
                            &call_id,
                            &t_name,
                            output,
                            ToolStepStatus::Completed,
                            queue,
                            cx,
                        );
                    });
                })
                .detach();
            }

            "list_panes" => {
                queue.auto_steps_used += 1;
                let output = format_panes_list(&ws_panes, default_pane);
                self.finish_single_tool_call(
                    ws_id,
                    &call.id,
                    &call.name,
                    output,
                    ToolStepStatus::Completed,
                    queue,
                    cx,
                );
            }

            "edit_file" | "write_file" => {
                let raw_path = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .trim();
                let (resolved_path, risk, warning) =
                    check_write_path_access(raw_path, ws_root_buf.as_deref());

                let patch_res = if call.name == "edit_file" {
                    let old_text = args
                        .get("old_text")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let new_text = args
                        .get("new_text")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    prepare_edit_file(&resolved_path, old_text, new_text)
                } else {
                    let content = args
                        .get("content")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let create_only = args
                        .get("create_only")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    prepare_write_file(&resolved_path, content, create_only)
                };

                let patch = match patch_res {
                    Ok(p) => p,
                    Err(err) => {
                        queue.auto_steps_used += 1;
                        self.finish_single_tool_call(
                            ws_id,
                            &call.id,
                            &call.name,
                            format!("无法准备文件写入补丁：{err:#}"),
                            ToolStepStatus::Error,
                            queue,
                            cx,
                        );
                        return;
                    }
                };

                // All file writes ALWAYS require explicit user diff approval!
                let cid = call.id.clone();
                queue.pending_calls.push_front(call);
                if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
                    sess.active_run = None;
                    sess.update_tool_step(&cid, ToolStepStatus::AwaitingApproval, None);
                    sess.pending_action = Some(PendingAgentAction::Approval {
                        call_id: cid,
                        target: ApprovalTarget::WritePatch {
                            patch: Box::new(patch),
                            warning,
                            risk,
                        },
                        queue,
                    });
                }
                self.ai.scroll_handle.scroll_to_bottom();
                cx.notify();
            }

            "open_editor" => {
                let raw_path = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let line = args
                    .get("line")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);
                let access = check_read_path_access(raw_path, ws_root_buf.as_deref(), false);
                let resolved = match access {
                    PathAccess::Allowed(p) => p,
                    PathAccess::RequiresApproval {
                        resolved_path,
                        reason,
                        risk,
                    } if !was_approved => {
                        let cid = call.id.clone();
                        queue.pending_calls.push_front(call);
                        if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
                            sess.active_run = None;
                            sess.update_tool_step(&cid, ToolStepStatus::AwaitingApproval, None);
                            sess.pending_action = Some(PendingAgentAction::Approval {
                                call_id: cid,
                                target: ApprovalTarget::ReadPath {
                                    resolved_path,
                                    reason,
                                    risk,
                                },
                                queue,
                            });
                        }
                        cx.notify();
                        return;
                    }
                    PathAccess::RequiresApproval { resolved_path, .. } => resolved_path,
                };
                queue.auto_steps_used += 1;
                let (status, msg) = match CodeEditorState::open_file(&resolved, line) {
                    Ok(ed) => {
                        self.editor = Some(ed);
                        (
                            ToolStepStatus::Completed,
                            format!(
                                "已在内置编辑器打开 `{}`{}",
                                resolved.display(),
                                line.map(|l| format!("（定位第 {l} 行）")).unwrap_or_default()
                            ),
                        )
                    }
                    Err(err) => (
                        ToolStepStatus::Error,
                        format!("打开编辑器失败: {err:#}"),
                    ),
                };
                self.finish_single_tool_call(
                    ws_id,
                    &call.id,
                    &call.name,
                    msg,
                    status,
                    queue,
                    cx,
                );
            }

            "capture_pane" => {
                queue.auto_steps_used += 1;
                let raw_pid = args.get("pane_id").and_then(|v| v.as_str());
                let lines_cap = args
                    .get("lines")
                    .and_then(|v| v.as_u64())
                    .map(|n| (n as usize).clamp(10, MAX_TOOL_READ_LINES))
                    .unwrap_or(80);
                let target_pid =
                    match resolve_pane_in_workspace(raw_pid, default_pane, &ws_panes) {
                        Ok(pid) => pid,
                        Err(err) => {
                            self.finish_single_tool_call(
                                ws_id,
                                &call.id,
                                &call.name,
                                format!("{err:#}"),
                                ToolStepStatus::Error,
                                queue,
                                cx,
                            );
                            return;
                        }
                    };

                let fallback_text = self
                    .screens
                    .get(&target_pid)
                    .map(|s| extract_screen_text(&s.rows_data, lines_cap))
                    .unwrap_or_default();
                let (tx, rx) = oneshot::channel::<String>();
                self.ai_capture_waiters.push((target_pid, tx));
                self.bridge.send(ClientRequest::CapturePane {
                    pane_id: target_pid,
                    lines: Some(lines_cap),
                });

                let call_id = call.id.clone();
                let call_name = call.name.clone();
                cx.spawn(async move |this, cx| {
                    let captured = select_with_timeout_ms(rx, 1200, cx)
                        .await
                        .unwrap_or(fallback_text);
                    let formatted = if captured.trim().is_empty() {
                        format!("分屏 #{} 当前屏幕为空。", target_pid.short())
                    } else {
                        truncate_tool_output(&captured, lines_cap, MAX_TOOL_OUTPUT_BYTES)
                    };
                    let _ = this.update(cx, |app, cx| {
                        app.finish_single_tool_call(
                            ws_id,
                            &call_id,
                            &call_name,
                            formatted,
                            ToolStepStatus::Completed,
                            queue,
                            cx,
                        );
                    });
                })
                .detach();
            }

            "split_pane" => {
                queue.auto_steps_used += 1;
                let raw_pid = args.get("pane_id").and_then(|v| v.as_str());
                let base_pid = match resolve_pane_in_workspace(raw_pid, default_pane, &ws_panes) {
                    Ok(pid) => pid,
                    Err(err) => {
                        self.finish_single_tool_call(
                            ws_id,
                            &call.id,
                            &call.name,
                            format!("{err:#}"),
                            ToolStepStatus::Error,
                            queue,
                            cx,
                        );
                        return;
                    }
                };
                let axis = match args.get("direction").and_then(|v| v.as_str()) {
                    Some(d) if d.eq_ignore_ascii_case("down") => SplitAxis::Vertical,
                    _ => SplitAxis::Horizontal,
                };
                let cwd = args
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(ToString::to_string);

                let (tx, rx) = oneshot::channel::<PaneInfo>();
                self.ai_split_waiters.push(tx);
                self.bridge.send(ClientRequest::SplitPane {
                    pane_id: base_pid,
                    axis,
                    cwd,
                    shell_profile_id: None,
                });

                let call_id = call.id.clone();
                let call_name = call.name.clone();
                cx.spawn(async move |this, cx| {
                    let created = select_with_timeout_ms(rx, 3000, cx).await;
                    // Brief settle delay so the newly spawned ConPTY shell initializes its prompt.
                    cx.background_executor()
                        .timer(Duration::from_millis(300))
                        .await;
                    let _ = this.update(cx, |app, cx| {
                        let (st, msg) = match created {
                            Some(pane) => (
                                ToolStepStatus::Completed,
                                format!(
                                    "已成功新建分屏：pane_id={} (短ID: {}) | Shell: {} | 目录: {}",
                                    pane.id,
                                    pane.id.short(),
                                    pane.shell.name,
                                    pane.cwd.as_deref().unwrap_or("~")
                                ),
                            ),
                            None => (
                                ToolStepStatus::Error,
                                "新建分屏等待超时，请调用 list_panes 检查当前分屏状态".to_string(),
                            ),
                        };
                        app.finish_single_tool_call(
                            ws_id, &call_id, &call_name, msg, st, queue, cx,
                        );
                    });
                })
                .detach();
            }

            "run_command" => {
                let command = args
                    .get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if command.is_empty() {
                    queue.auto_steps_used += 1;
                    self.finish_single_tool_call(
                        ws_id,
                        &call.id,
                        &call.name,
                        "错误：run_command 的 command 参数不能为空".to_string(),
                        ToolStepStatus::Error,
                        queue,
                        cx,
                    );
                    return;
                }

                let raw_pid = args.get("pane_id").and_then(|v| v.as_str());
                let target_pid =
                    match resolve_pane_in_workspace(raw_pid, default_pane, &ws_panes) {
                        Ok(pid) => pid,
                        Err(err) => {
                            queue.auto_steps_used += 1;
                            self.finish_single_tool_call(
                                ws_id,
                                &call.id,
                                &call.name,
                                format!("{err:#}"),
                                ToolStepStatus::Error,
                                queue,
                                cx,
                            );
                            return;
                        }
                    };

                // 1. Busy pane protection: never inject commands into an occupied terminal!
                if let Some(pane_info) = ws_panes.iter().find(|p| p.id == target_pid) {
                    let screen = self.screens.get(&target_pid).map(|s| s.as_ref());
                    let busy_tracked = self.ai.busy_panes.contains(&target_pid);
                    if let Some(busy_reason) =
                        detect_pane_busy_reason(pane_info, screen, busy_tracked)
                    {
                        queue.auto_steps_used += 1;
                        self.finish_single_tool_call(
                            ws_id,
                            &call.id,
                            &call.name,
                            format!(
                                "拒绝执行：{busy_reason}。请先调用 `split_pane` 新建空闲分屏，或选择其他空闲分屏后再执行该命令。"
                            ),
                            ToolStepStatus::Error,
                            queue,
                            cx,
                        );
                        return;
                    }
                }

                let wait_mode =
                    CommandWaitMode::from_arg(args.get("wait_mode").and_then(|v| v.as_str()));
                let risk = evaluate_run_command_risk(&command, args.get("wait_mode").and_then(|v| v.as_str()).unwrap_or("completion"));
                let needs_approval =
                    !was_approved && (risk != crate::ai::RiskLevel::Safe || !self.config.ai.auto_approve_safe);

                if needs_approval {
                    let pane_label = ws_panes
                        .iter()
                        .find(|p| p.id == target_pid)
                        .map(|p| format!("#{} ({})", p.id.short(), p.shell.name))
                        .unwrap_or_else(|| format!("#{}", target_pid.short()));
                    let cid = call.id.clone();
                    queue.pending_calls.push_front(call);
                    if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
                        sess.active_run = None;
                        sess.update_tool_step(&cid, ToolStepStatus::AwaitingApproval, None);
                        sess.pending_action = Some(PendingAgentAction::Approval {
                            call_id: cid,
                            target: ApprovalTarget::RunCommand {
                                pane_id: target_pid,
                                pane_label,
                                command,
                                wait_mode,
                                risk,
                            },
                            queue,
                        });
                    }
                    self.ai.scroll_handle.scroll_to_bottom();
                    cx.notify();
                    return;
                }

                queue.auto_steps_used += 1;
                self.execute_approved_pane_command(
                    ws_id,
                    call,
                    target_pid,
                    command,
                    wait_mode,
                    queue,
                    cx,
                );
            }

            other if other.starts_with("mcp__") => {
                let spec_opt = self
                    .ai
                    .mcp_tools_cache
                    .iter()
                    .find(|s| s.namespaced_name == other)
                    .cloned();
                let Some(spec) = spec_opt else {
                    queue.auto_steps_used += 1;
                    self.finish_single_tool_call(
                        ws_id,
                        &call.id,
                        &call.name,
                        format!("未找到 MCP 工具 `{other}`，请检查 [[ai.mcp_servers]] 配置"),
                        ToolStepStatus::Error,
                        queue,
                        cx,
                    );
                    return;
                };
                let srv_opt = self
                    .config
                    .ai
                    .mcp_servers
                    .iter()
                    .find(|s| s.enabled && s.name == spec.server_name)
                    .cloned();
                let Some(srv_cfg) = srv_opt else {
                    queue.auto_steps_used += 1;
                    self.finish_single_tool_call(
                        ws_id,
                        &call.id,
                        &call.name,
                        format!("MCP 服务 `{}` 未启用或不存在", spec.server_name),
                        ToolStepStatus::Error,
                        queue,
                        cx,
                    );
                    return;
                };

                if !was_approved {
                    let args_pretty = serde_json::to_string_pretty(&args)
                        .unwrap_or_else(|_| call.arguments.clone());
                    let cid = call.id.clone();
                    queue.pending_calls.push_front(call);
                    if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
                        sess.active_run = None;
                        sess.update_tool_step(&cid, ToolStepStatus::AwaitingApproval, None);
                        sess.pending_action = Some(PendingAgentAction::Approval {
                            call_id: cid,
                            target: ApprovalTarget::McpTool {
                                server_name: spec.server_name,
                                tool_name: spec.tool_name,
                                arguments_pretty: args_pretty,
                                risk: crate::ai::RiskLevel::Caution,
                            },
                            queue,
                        });
                    }
                    self.ai.scroll_handle.scroll_to_bottom();
                    cx.notify();
                    return;
                }

                queue.auto_steps_used += 1;
                let mcp_run_id = queue.run_id;
                if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
                    sess.update_tool_step(&call.id, ToolStepStatus::Running, None);
                    sess.active_run = Some(ActiveAgentRun {
                        run_id: mcp_run_id,
                        cancel_flag: Arc::new(AtomicBool::new(false)),
                        phase: ActiveRunPhase::StreamingLlm,
                    });
                }
                cx.notify();

                let call_id = call.id.clone();
                let call_name = call.name.clone();
                let tool_name = spec.tool_name.clone();
                let (tx, rx) = oneshot::channel::<(ToolStepStatus, String)>();
                std::thread::Builder::new()
                    .name("wmux-mcp-call".to_string())
                    .spawn(move || {
                        let out = match call_server_tool_blocking(
                            &srv_cfg,
                            &tool_name,
                            &args,
                            DEFAULT_MCP_TIMEOUT_MS,
                        ) {
                            Ok(reply) => (ToolStepStatus::Completed, reply),
                            Err(err) => (ToolStepStatus::Error, format!("MCP 工具执行失败: {err:#}")),
                        };
                        let _ = tx.send(out);
                    })
                    .ok();

                cx.spawn(async move |this, cx| {
                    let (status, output) = rx
                        .await
                        .unwrap_or((ToolStepStatus::Error, "MCP 工具调用异常中断".to_string()));
                    let _ = this.update(cx, |app, cx| {
                        let is_current = app
                            .ai
                            .sessions
                            .get(&ws_id)
                            .and_then(|s| s.active_run.as_ref())
                            .is_some_and(|r| r.run_id == mcp_run_id);
                        if !is_current {
                            return;
                        }
                        app.finish_single_tool_call(
                            ws_id, &call_id, &call_name, output, status, queue, cx,
                        );
                    });
                })
                .detach();
            }

            other => {
                queue.auto_steps_used += 1;
                let msg = format!("未知工具 `{other}`");
                self.finish_single_tool_call(
                    ws_id,
                    &call.id,
                    &call.name,
                    msg,
                    ToolStepStatus::Error,
                    queue,
                    cx,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_approved_pane_command(
        &mut self,
        ws_id: WorkspaceId,
        call: ToolCall,
        pane_id: PaneId,
        command: String,
        wait_mode: CommandWaitMode,
        queue: ToolExecutionQueue,
        cx: &mut Context<Self>,
    ) {
        let before_snapshot = self
            .screens
            .get(&pane_id)
            .map(|s| extract_screen_text(&s.rows_data, 120))
            .unwrap_or_default();
        let shell_id = self
            .pane_info(pane_id)
            .map(|p| p.shell.id.clone())
            .unwrap_or_default();
        // Keep idle-prompt fallback enabled for `cmd` and `wsl-*` (in case user's WSL distro uses
        // zsh/fish or overrides PROMPT_COMMAND); `finish_rx` still fires immediately whenever OSC 133;D arrives.
        let has_osc133_hook = matches!(shell_id.as_str(), "pwsh" | "powershell" | "git-bash");
        let wire_command = if shell_id == "cmd" && wait_mode == CommandWaitMode::Completion {
            wrap_cmd_completion_command(&command)
        } else {
            command.clone()
        };

        let (finish_tx, mut finish_rx) = oneshot::channel::<Option<i32>>();
        self.ai_cmd_finish_waiters.push((pane_id, finish_tx));

        let (interrupt_tx, mut interrupt_rx) = oneshot::channel::<CommandInterruptKind>();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let run_id = queue.run_id;

        if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
            sess.update_tool_step(&call.id, ToolStepStatus::Running, None);
            sess.active_run = Some(ActiveAgentRun {
                run_id,
                cancel_flag,
                phase: ActiveRunPhase::WaitingCommand {
                    pane_id,
                    command: command.clone(),
                    wait_mode,
                    interrupt_tx: Some(interrupt_tx),
                },
            });
        }

        self.ai.busy_panes.insert(pane_id);
        self.send_command_to_pane(pane_id, &wire_command, true, cx);

        cx.spawn(async move |this, cx| {
            let max_wait_ms: u64 = match wait_mode {
                CommandWaitMode::Startup => 4_000,
                CommandWaitMode::Completion => 30_000,
            };
            let mut elapsed_ms = 0u64;
            let mut last_seen_screen = before_snapshot.clone();
            let mut stable_ms = 0u64;
            let mut saw_screen_change = false;

            enum WaitOutcome {
                Finished(Option<i32>),
                StartupObserved,
                TimedOut,
                Interrupted(CommandInterruptKind),
            }

            let outcome = loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                elapsed_ms += 200;

                if let Ok(kind) = interrupt_rx.try_recv() {
                    break WaitOutcome::Interrupted(kind);
                }
                if let Ok(exit_code) = finish_rx.try_recv() {
                    // Allow final PTY frame to flush into client screen state.
                    cx.background_executor()
                        .timer(Duration::from_millis(90))
                        .await;
                    break WaitOutcome::Finished(exit_code);
                }

                // Fallback idle-prompt detection for shells without OSC 133 hooks (e.g. CMD / WSL).
                if wait_mode == CommandWaitMode::Completion && !has_osc133_hook && elapsed_ms >= 600 {
                    let cur_state = this
                        .update(cx, |app, _| {
                            app.screens.get(&pane_id).map(|scr| {
                                let txt = extract_screen_text(&scr.rows_data, 120);
                                let cur_r = (scr.cursor.row as usize)
                                    .min(scr.rows_data.len().saturating_sub(1));
                                let cur_line = scr
                                    .rows_data
                                    .get(cur_r)
                                    .map(|r| {
                                        r.iter()
                                            .filter(|c| !c.flags.wide_spacer)
                                            .map(|c| if c.ch == '\0' { ' ' } else { c.ch })
                                            .collect::<String>()
                                    })
                                    .unwrap_or_default();
                                (txt, cur_line)
                            })
                        })
                        .ok()
                        .flatten();

                    if let Some((txt, cur_line)) = cur_state {
                        if txt != last_seen_screen {
                            saw_screen_change = true;
                            last_seen_screen = txt;
                            stable_ms = 0;
                        } else if saw_screen_change {
                            stable_ms += 200;
                            let trimmed_cur = cur_line.trim();
                            let prompt_ready = !trimmed_cur.is_empty()
                                && ['>', '$', '#', '%', '❯']
                                    .iter()
                                    .any(|ch| trimmed_cur.ends_with(*ch));
                            if stable_ms >= 1_000 && prompt_ready {
                                break WaitOutcome::Finished(None);
                            }
                        }
                    }
                }

                if elapsed_ms >= max_wait_ms {
                    break match wait_mode {
                        CommandWaitMode::Startup => WaitOutcome::StartupObserved,
                        CommandWaitMode::Completion => WaitOutcome::TimedOut,
                    };
                }
            };

            // Request fresh capture from daemon so scrolled-off output is included.
            let captured_opt = {
                let (cap_tx, cap_rx) = oneshot::channel::<String>();
                let sent = this.update(cx, |app, _| {
                    app.ai_capture_waiters.push((pane_id, cap_tx));
                    app.bridge.send(ClientRequest::CapturePane {
                        pane_id,
                        lines: Some(140),
                    });
                });
                if sent.is_ok() {
                    select_with_timeout_ms(cap_rx, 800, cx).await
                } else {
                    None
                }
            };

            let _ = this.update(cx, |app, cx| {
                // Prune any leftover waiter for `pane_id` if we exited via timeout/startup/interrupt.
                app.ai_cmd_finish_waiters.retain(|(pid, _)| *pid != pane_id);

                let after_text = captured_opt.unwrap_or_else(|| {
                    app.screens
                        .get(&pane_id)
                        .map(|s| extract_screen_text(&s.rows_data, 120))
                        .unwrap_or_default()
                });
                let delta_out = extract_incremental_pane_output(&before_snapshot, &after_text);
                let clipped = truncate_tool_output(&delta_out, MAX_TOOL_READ_LINES, MAX_TOOL_OUTPUT_BYTES);

                let (step_status, tool_reply) = match outcome {
                    WaitOutcome::Finished(code) => {
                        app.ai.busy_panes.remove(&pane_id);
                        let st = match code {
                            Some(0) | None => ToolStepStatus::Completed,
                            Some(_) => ToolStepStatus::Error,
                        };
                        let code_str = code
                            .map(|c| format!("exit_code={c}"))
                            .unwrap_or_else(|| "已完成".to_string());
                        (
                            st,
                            format!(
                                "分屏 #{} 命令执行结束（{code_str}）：\n{clipped}",
                                pane_id.short()
                            ),
                        )
                    }
                    WaitOutcome::StartupObserved => (
                        ToolStepStatus::Completed,
                        format!(
                            "常驻命令已在分屏 #{} 启动并观察 4 秒未退出（该分屏现保持运行占用状态，后续其他命令请使用其他分屏或 split_pane）。启动输出：\n{clipped}",
                            pane_id.short()
                        ),
                    ),
                    WaitOutcome::TimedOut => (
                        ToolStepStatus::Completed,
                        format!(
                            "命令在分屏 #{} 运行已满 30 秒仍未退出（仍在后台运行中）。当前已产生输出：\n{clipped}",
                            pane_id.short()
                        ),
                    ),
                    WaitOutcome::Interrupted(CommandInterruptKind::SkipWait) => (
                        ToolStepStatus::Completed,
                        format!(
                            "已跳过等待（命令仍在分屏 #{} 运行中）。当前输出：\n{clipped}",
                            pane_id.short()
                        ),
                    ),
                    WaitOutcome::Interrupted(CommandInterruptKind::SendCtrlC) => {
                        app.ai.busy_panes.remove(&pane_id);
                        (
                            ToolStepStatus::Rejected,
                            format!(
                                "用户已向分屏 #{} 发送 Ctrl+C 中断该命令。中断前输出：\n{clipped}",
                                pane_id.short()
                            ),
                        )
                    }
                };

                app.finish_single_tool_call(
                    ws_id,
                    &call.id,
                    &call.name,
                    tool_reply,
                    step_status,
                    queue,
                    cx,
                );
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_single_tool_call(
        &mut self,
        ws_id: WorkspaceId,
        call_id: &str,
        call_name: &str,
        output: String,
        status: ToolStepStatus,
        queue: ToolExecutionQueue,
        cx: &mut Context<Self>,
    ) {
        if let Some(sess) = self.ai.sessions.get_mut(&ws_id) {
            sess.update_tool_step(call_id, status, Some(output.clone()));
            sess.messages
                .push(ChatMessage::tool(call_id, call_name, output));
        }
        self.persist_ai_session(ws_id);
        self.ai.scroll_handle.scroll_to_bottom();
        cx.notify();
        self.advance_agent_tool_queue(ws_id, queue, cx);
    }

}

fn paths_match_case_aware(a: &std::path::Path, b: &std::path::Path) -> bool {
    let na = normalize_path(a);
    let nb = normalize_path(b);
    if cfg!(windows) {
        na.to_string_lossy().eq_ignore_ascii_case(&nb.to_string_lossy())
    } else {
        na == nb
    }
}

fn summarize_tool_call(tc: &ToolCall) -> String {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&tc.arguments) else {
        return String::new();
    };
    let raw = match tc.name.as_str() {
        "run_command" => val.get("command").and_then(|v| v.as_str()).unwrap_or(""),
        "read_file" | "list_directory" | "open_editor" | "edit_file" | "write_file" => {
            val.get("path").and_then(|v| v.as_str()).unwrap_or(".")
        }
        "search_files" => val.get("pattern").and_then(|v| v.as_str()).unwrap_or(""),
        "split_pane" => val.get("direction").and_then(|v| v.as_str()).unwrap_or("right"),
        "capture_pane" => val
            .get("pane_id")
            .and_then(|v| v.as_str())
            .unwrap_or("当前分屏"),
        _ => "",
    };
    raw.chars().take(42).collect()
}

async fn select_with_timeout_ms<T>(
    mut rx: oneshot::Receiver<T>,
    timeout_ms: u64,
    cx: &gpui::AsyncApp,
) -> Option<T> {
    let mut waited = 0u64;
    let step = 40u64;
    loop {
        match rx.try_recv() {
            Ok(val) => return Some(val),
            Err(oneshot::error::TryRecvError::Closed) => return None,
            Err(oneshot::error::TryRecvError::Empty) => {}
        }
        if waited >= timeout_ms {
            return None;
        }
        cx.background_executor()
            .timer(Duration::from_millis(step))
            .await;
        waited += step;
    }
}
