use crate::ai::{
    AiStreamEvent, ChatMessage, MAX_AUTO_AGENT_STEPS, ToolCall, build_agent_system_prompt,
    detect_terminal_error, extract_screen_text, stream_ai_chat, truncate_tool_output,
};
use crate::ai_tools::{
    MAX_TOOL_OUTPUT_BYTES, MAX_TOOL_READ_LINES, PathAccess, builtin_tool_definitions,
    check_read_path_access, detect_pane_busy_reason, evaluate_run_command_risk,
    execute_git_inspect, execute_list_directory, execute_read_file, execute_search_files,
    format_panes_list, resolve_pane_in_workspace,
};
use crate::config::{AppAction, AppConfig, KeyOutcome, KeymapRouter};
use crate::ui::ai_panel::{
    ActiveAgentRun, ActiveRunPhase, AgentDisplayItem, AiAssistantController, AiDialogKeyOutcome,
    AiSettingsModal, AiSidebarKeyOutcome, ApprovalTarget, CommandInterruptKind, CommandWaitMode,
    PendingAgentAction, ToolExecutionQueue, ToolStepStatus, extract_incremental_pane_output,
    render_ai_settings_modal, render_ai_sidebar, render_pane_error_banner,
};
use crate::ui::bridge::{
    DaemonBridge, DaemonUpdate, last_connected_daemon_pid, shutdown_background_daemon_once,
};
use crate::ui::code_editor::{CodeEditorState, EditorKeyOutcome, render_code_editor_modal};
use crate::ui::guide_modal::render_guide_modal;
use crate::ui::key_encoding::{encode_keystroke_to_pty, encode_paste_payload, to_config_keystroke};
use crate::ui::terminal_element::{
    CursorBlinkState, GridSelection, TerminalCanvas, TerminalMetrics, resolve_terminal_font_family,
};
use crate::ui::terminal_links::{DetectedUrl, extract_first_url_from_text, find_url_at_cell};
use crate::ui::theme::Theme;
use crate::ui::win32_window;
use crate::ui::workspace_dialogs::{
    DialogCommand, DialogKeyOutcome, NewWorkspaceField, WorkspaceDialogController,
    render_workspace_dialog, resolve_default_new_workspace_cwd,
};
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, Bounds, ClipboardItem, Context, CursorStyle, EntityInputHandler, FocusHandle,
    Focusable, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, ScrollDelta,
    ScrollWheelEvent, SharedString, StatefulInteractiveElement, Styled, UTF16Selection, Window,
    WindowControlArea, div, px, relative,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use wmux_protocol::ipc::{ClientRequest, DaemonStateSnapshot};
use wmux_protocol::layout::{SplitAxis, SplitBranch, SplitNode};
use wmux_protocol::model::{
    PaneId, PaneInfo, PaneLifecycle, ShellProfile, TabId, TerminalScreen, TopTabInfo, WorkspaceId,
    WorkspaceInfo,
};

struct ActiveSplitDrag {
    tab_id: TabId,
    path: Vec<SplitBranch>,
    axis: SplitAxis,
    start_mouse: Point<Pixels>,
    start_ratio: f32,
    container_span: f32,
}

#[derive(Debug, Clone)]
struct PaneContextMenu {
    pane_id: PaneId,
    position: Point<Pixels>,
    url: Option<String>,
}

pub struct WmuxApp {
    config: AppConfig,
    resolved_font_family: SharedString,
    keymap: KeymapRouter,
    bridge: DaemonBridge,
    pub(crate) focus_handle: FocusHandle,
    state: DaemonStateSnapshot,
    shells: Vec<ShellProfile>,
    selected_shell_idx: usize,
    screens: HashMap<PaneId, Arc<TerminalScreen>>,
    metrics: Rc<RefCell<HashMap<PaneId, TerminalMetrics>>>,
    last_sent_sizes: Rc<RefCell<HashMap<PaneId, (u16, u16)>>>,
    sidebar_visible: bool,
    show_guide: bool,
    selection: Option<GridSelection>,
    selecting_pane: Option<PaneId>,
    had_selection_before_click: bool,
    hovered_link: Option<(PaneId, DetectedUrl)>,
    context_menu: Option<PaneContextMenu>,
    toast_banner: Option<(String, u64)>,
    explorer_menu_installed: bool,
    ime_preedit: Option<String>,
    active_drag: Option<ActiveSplitDrag>,
    connection_error: Option<String>,
    started_at: Instant,
    cursor_blink: CursorBlinkState,
    dialogs: WorkspaceDialogController,
    editor: Option<CodeEditorState>,
    pub ai: AiAssistantController,
    ai_split_waiters: Vec<oneshot::Sender<PaneInfo>>,
    ai_capture_waiters: Vec<(PaneId, oneshot::Sender<String>)>,
    ai_cmd_finish_waiters: Vec<(PaneId, oneshot::Sender<Option<i32>>)>,
}

impl WmuxApp {
    pub fn new(
        config: AppConfig,
        focus_pane: Option<PaneId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let keymap = KeymapRouter::new(&config);
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle);

        let (bridge, mut ui_rx) = DaemonBridge::start(
            focus_pane,
            config.default_shell.clone(),
            config.default_cwd.clone(),
        )
        .expect("start IPC bridge");

        cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();
            this.notify_window_focus(active);
            let now = this.elapsed_ms();
            this.cursor_blink.set_focused(active, now);
            cx.notify();
        })
        .detach();

        cx.spawn(async move |this, cx| {
            while let Some(update) = ui_rx.recv().await {
                let res = this.update(cx, |app, cx| {
                    app.apply_daemon_update(update, cx);
                });
                if res.is_err() {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let res = this.update(cx, |app, cx| {
                    let now = app.elapsed_ms();
                    let mut dirty = app.cursor_blink.advance(now);
                    if let Some((_, expires_ms)) = &app.toast_banner
                        && now >= *expires_ms
                    {
                        app.toast_banner = None;
                        dirty = true;
                    }
                    if dirty {
                        cx.notify();
                    }
                });
                if res.is_err() {
                    break;
                }
            }
        })
        .detach();

        let show_guide = focus_pane.is_none() && config.show_guide_on_startup;
        let available_fonts = window.text_system().all_font_names();
        let resolved_font_family = SharedString::from(resolve_terminal_font_family(
            &config.font_family,
            &available_fonts,
        ));

        let explorer_menu_installed = wmux_cli::context_menu::is_context_menu_installed();
        let initial_ai_width = config.ai.sidebar_width;

        Self {
            config,
            resolved_font_family,
            keymap,
            bridge,
            focus_handle,
            state: DaemonStateSnapshot {
                active_top_tab: None,
                top_tabs: Vec::new(),
                active_workspace: None,
                workspaces: Vec::new(),
                panes: Vec::new(),
            },
            shells: Vec::new(),
            selected_shell_idx: 0,
            screens: HashMap::new(),
            metrics: Rc::new(RefCell::new(HashMap::new())),
            last_sent_sizes: Rc::new(RefCell::new(HashMap::new())),
            sidebar_visible: true,
            show_guide,
            selection: None,
            selecting_pane: None,
            had_selection_before_click: false,
            hovered_link: None,
            context_menu: None,
            toast_banner: None,
            explorer_menu_installed,
            ime_preedit: None,
            active_drag: None,
            connection_error: None,
            started_at: Instant::now(),
            cursor_blink: CursorBlinkState::new(0, 530),
            dialogs: WorkspaceDialogController::default(),
            editor: None,
            ai: AiAssistantController::new(initial_ai_width),
            ai_split_waiters: Vec::new(),
            ai_capture_waiters: Vec::new(),
            ai_cmd_finish_waiters: Vec::new(),
        }
    }

    pub fn close_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor = None;
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn editor_save(&mut self, cx: &mut Context<Self>) {
        if let Some(ed) = &mut self.editor {
            let _ = ed.handle_key("s", true, false, false);
            cx.notify();
        }
    }

    pub fn editor_open_find(&mut self, cx: &mut Context<Self>) {
        if let Some(ed) = &mut self.editor {
            let _ = ed.handle_key("f", true, false, false);
            cx.notify();
        }
    }

    pub fn editor_open_goto(&mut self, cx: &mut Context<Self>) {
        if let Some(ed) = &mut self.editor {
            let _ = ed.handle_key("g", true, false, false);
            cx.notify();
        }
    }

    pub fn editor_scroll(&mut self, delta: i32, cx: &mut Context<Self>) {
        if let Some(ed) = &mut self.editor {
            ed.scroll_by(delta);
            cx.notify();
        }
    }

    pub fn editor_click_line(&mut self, line_idx: usize, cx: &mut Context<Self>) {
        if let Some(ed) = &mut self.editor {
            let col = ed.lines().get(line_idx).map(|l| l.chars().count()).unwrap_or(0);
            ed.set_cursor(line_idx, col);
            self.reset_cursor_blink();
            cx.notify();
        }
    }

    pub fn close_workspace_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dialogs.close();
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn submit_workspace_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(cmd) = self.dialogs.submit() {
            self.dispatch_dialog_command(cmd);
        }
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn set_new_workspace_field(&mut self, field: NewWorkspaceField, cx: &mut Context<Self>) {
        self.dialogs.set_new_workspace_field(field);
        cx.notify();
    }

    pub fn dialog_set_cursor_in_field(
        &mut self,
        field: Option<NewWorkspaceField>,
        char_idx: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(f) = field {
            self.dialogs.set_new_workspace_field(f);
        }
        self.dialogs.set_cursor(char_idx);
        cx.notify();
    }

    pub fn dialog_select_all_in_field(
        &mut self,
        field: Option<NewWorkspaceField>,
        cx: &mut Context<Self>,
    ) {
        if let Some(f) = field {
            self.dialogs.set_new_workspace_field(f);
        }
        self.dialogs.select_all();
        cx.notify();
    }

    pub fn set_new_workspace_cwd(&mut self, cwd: String, cx: &mut Context<Self>) {
        self.dialogs.set_new_workspace_cwd(cwd);
        cx.notify();
    }

    fn open_new_workspace_dialog(&mut self, cx: &mut Context<Self>) {
        let active_cwd = self.active_workspace().and_then(|w| w.cwd.as_deref());
        let first_cwd = self
            .visible_workspaces()
            .first()
            .and_then(|w| w.cwd.as_deref())
            .or_else(|| self.state.workspaces.first().and_then(|w| w.cwd.as_deref()));
        let default_cwd = resolve_default_new_workspace_cwd(
            active_cwd,
            first_cwd,
            self.config.default_cwd.as_deref(),
        );
        self.ime_preedit = None;
        self.dialogs.open_new_workspace(default_cwd);
        cx.notify();
    }

    fn open_rename_workspace(&mut self, workspace_id: WorkspaceId, name: String, cx: &mut Context<Self>) {
        self.ime_preedit = None;
        self.dialogs.open_rename_workspace(workspace_id, name);
        cx.notify();
    }

    fn open_rename_tab(&mut self, tab_id: TabId, title: String, cx: &mut Context<Self>) {
        self.ime_preedit = None;
        self.dialogs.open_rename_tab(tab_id, title);
        cx.notify();
    }

    fn dispatch_dialog_command(&mut self, cmd: DialogCommand) {
        match cmd {
            DialogCommand::RenameWorkspace { workspace_id, name } => {
                self.bridge
                    .send(ClientRequest::RenameWorkspace { workspace_id, name });
            }
            DialogCommand::RenameTab { tab_id, title } => {
                self.bridge.send(ClientRequest::RenameTab { tab_id, title });
            }
            DialogCommand::CreateWorkspace { name, cwd } => {
                self.bridge.send(ClientRequest::CreateWorkspace {
                    name,
                    cwd,
                    shell_profile_id: self.current_shell_profile_id(),
                });
            }
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn reset_cursor_blink(&mut self) {
        let now = self.elapsed_ms();
        self.cursor_blink.reset(now);
    }

    pub fn reset_cursor_blink_pub(&mut self) {
        self.reset_cursor_blink();
    }

    pub fn close_guide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.show_guide {
            self.show_guide = false;
            window.focus(&self.focus_handle);
            cx.notify();
        }
    }

    pub fn toggle_guide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_guide = !self.show_guide;
        if self.show_guide {
            self.ime_preedit = None;
        }
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn toggle_show_guide_on_startup(&mut self, cx: &mut Context<Self>) {
        let next = !self.config.show_guide_on_startup;
        self.config.show_guide_on_startup = next;
        if let Err(err) = AppConfig::save_show_guide_on_startup(next) {
            tracing::warn!("failed to persist show_guide_on_startup: {err}");
        }
        cx.notify();
    }

    pub fn show_toast(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let expires = self.elapsed_ms() + 1800;
        self.toast_banner = Some((message.into(), expires));
        cx.notify();
    }

    pub fn copy_text_with_toast(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.selection = None;
        self.context_menu = None;
        self.show_toast("✓ 已复制到剪贴板", cx);
    }

    pub fn copy_active_selection(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.extract_selected_text() {
            self.copy_text_with_toast(text, cx);
        }
    }

    pub fn toggle_explorer_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.explorer_menu_installed {
            match wmux_cli::context_menu::uninstall_context_menu() {
                Ok(()) => {
                    self.explorer_menu_installed = false;
                    self.show_toast("已移除 Windows 资源管理器右键菜单", cx);
                }
                Err(err) => {
                    self.show_toast(format!("移除右键菜单失败: {err}"), cx);
                }
            }
        } else {
            match wmux_cli::context_menu::install_context_menu(None) {
                Ok(_) => {
                    self.explorer_menu_installed = true;
                    self.show_toast("✓ 已注册右键菜单「在此处打开 wmux」", cx);
                }
                Err(err) => {
                    self.show_toast(format!("注册右键菜单失败: {err}"), cx);
                }
            }
        }
    }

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
            if let Err(err) = AppConfig::save_ai_config(&updated) {
                tracing::warn!("failed to persist [ai] config: {err}");
            }
            self.config.ai = updated;
            self.show_toast("✓ AI 模型配置已保存", cx);
        }
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn toggle_ai_auto_approve_safe(&mut self, cx: &mut Context<Self>) {
        self.config.ai.auto_approve_safe = !self.config.ai.auto_approve_safe;
        let _ = AppConfig::save_ai_config(&self.config.ai);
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

    pub fn clear_active_ai_conversation(&mut self, cx: &mut Context<Self>) {
        if let Some(ws) = self.active_workspace() {
            let ws_id = ws.id;
            self.ai.session_mut(ws_id).reset_conversation();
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
        if let Some(PendingAgentAction::Approval { mut queue, .. }) = pending {
            queue.approved_current = true;
            self.advance_agent_tool_queue(ws_id, queue, cx);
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
        let tools = if tools_downgraded {
            Vec::new()
        } else {
            builtin_tool_definitions()
        };

        let run_id = self.ai.next_run_id();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_for_thread = cancel_flag.clone();

        let (messages_snapshot, bubble_id) = {
            let sess = self.ai.session_mut(ws_id);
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
            Stream(AiStreamEvent),
            Done(anyhow::Result<crate::ai::AssistantTurnOutput>),
        }

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<WorkerMsg>();
        std::thread::Builder::new()
            .name("wmux-ai-stream".to_string())
            .spawn(move || {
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
            while let Some(msg) = rx.recv().await {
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
                                app.advance_agent_tool_queue(ws_id, q, cx);
                            }
                            false
                        }
                    }
                });
                if keep_going.is_err() || !keep_going.unwrap_or(false) {
                    break;
                }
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
        let has_osc133_hook = matches!(shell_id.as_str(), "pwsh" | "powershell" | "git-bash");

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
        self.send_command_to_pane(pane_id, &command, true, cx);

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
        self.ai.scroll_handle.scroll_to_bottom();
        cx.notify();
        self.advance_agent_tool_queue(ws_id, queue, cx);
    }

    pub fn notify_window_focus(&self, focused: bool) {
        self.bridge.send(ClientRequest::SetWindowFocus { focused });
    }

    fn apply_daemon_update(&mut self, update: DaemonUpdate, cx: &mut Context<Self>) {
        match update {
            DaemonUpdate::Connected { state, shells } => {
                if !self.config.keep_daemon_on_close {
                    let daemon_pid = last_connected_daemon_pid();
                    if daemon_pid != 0 {
                        win32_window::bind_pid_to_app_job(daemon_pid);
                    }
                }
                self.state = state;
                self.shells = shells;
                self.connection_error = None;
            }
            DaemonUpdate::StateChanged(state) => {
                // Request screen snapshots for any newly discovered panes we don't have yet.
                for pane in &state.panes {
                    if !self.screens.contains_key(&pane.id) {
                        self.bridge
                            .send(ClientRequest::GetScreen { pane_id: pane.id });
                    }
                }
                self.state = state;
            }
            DaemonUpdate::ScreenUpdated(screen) => {
                self.screens.insert(screen.pane_id, Arc::new(screen));
            }
            DaemonUpdate::ActivatePane(pane_id) => {
                win32_window::bring_main_window_to_foreground();
                self.show_guide = false;
                self.bridge.send(ClientRequest::FocusPane { pane_id });
            }
            DaemonUpdate::OpenEditor { path, line } => {
                match CodeEditorState::open_file(Path::new(&path), line) {
                    Ok(ed) => {
                        self.show_guide = false;
                        self.dialogs.close();
                        self.ime_preedit = None;
                        self.editor = Some(ed);
                        self.reset_cursor_blink();
                    }
                    Err(err) => {
                        tracing::warn!("failed to open editor for {path}: {err:#}");
                    }
                }
            }
            DaemonUpdate::PaneCreated(pane) => {
                if !self.ai_split_waiters.is_empty() {
                    let tx = self.ai_split_waiters.remove(0);
                    let _ = tx.send(pane);
                }
            }
            DaemonUpdate::CapturedPane { pane_id, text } => {
                if let Some(pos) = self
                    .ai_capture_waiters
                    .iter()
                    .position(|(pid, _)| *pid == pane_id)
                {
                    let (_, tx) = self.ai_capture_waiters.remove(pos);
                    let _ = tx.send(text);
                }
            }
            DaemonUpdate::PaneCommandFinished { pane_id, exit_code } => {
                self.ai.busy_panes.remove(&pane_id);
                if let Some(pos) = self
                    .ai_cmd_finish_waiters
                    .iter()
                    .position(|(pid, _)| *pid == pane_id)
                {
                    let (_, tx) = self.ai_cmd_finish_waiters.remove(pos);
                    let _ = tx.send(exit_code);
                }
            }
            DaemonUpdate::Disconnected(msg) => {
                self.connection_error = Some(msg);
            }
        }
        cx.notify();
    }

    fn active_top_tab(&self) -> Option<&TopTabInfo> {
        if let Some(id) = self.state.active_top_tab
            && let Some(found) = self.state.top_tabs.iter().find(|t| t.id == id)
        {
            return Some(found);
        }
        self.state.top_tabs.first()
    }

    fn visible_workspaces(&self) -> Vec<&WorkspaceInfo> {
        if let Some(top_tab) = self.active_top_tab() {
            top_tab
                .workspace_ids
                .iter()
                .filter_map(|wid| self.state.workspaces.iter().find(|w| w.id == *wid))
                .collect()
        } else {
            self.state.workspaces.iter().collect()
        }
    }

    fn active_workspace(&self) -> Option<&WorkspaceInfo> {
        let id = self
            .active_top_tab()
            .and_then(|t| t.active_workspace)
            .or(self.state.active_workspace)?;
        self.state.workspaces.iter().find(|w| w.id == id)
    }

    fn active_tab_and_pane(&self) -> Option<(WorkspaceId, TabId, PaneId)> {
        let ws = self.active_workspace()?;
        let tab = ws.tabs.iter().find(|t| t.id == ws.active_tab)?;
        Some((ws.id, tab.id, tab.active_pane))
    }

    fn pane_info(&self, pane_id: PaneId) -> Option<&PaneInfo> {
        self.state.panes.iter().find(|p| p.id == pane_id)
    }

    fn current_shell_profile_id(&self) -> Option<String> {
        self.shells
            .get(self.selected_shell_idx)
            .map(|s| s.id.clone())
    }

    fn perform_action(&mut self, action: AppAction, cx: &mut Context<Self>) {
        match action {
            AppAction::SplitRight => {
                if let Some((_, _, pane_id)) = self.active_tab_and_pane() {
                    self.bridge.send(ClientRequest::SplitPane {
                        pane_id,
                        axis: SplitAxis::Horizontal,
                        cwd: None,
                        shell_profile_id: None,
                    });
                }
            }
            AppAction::SplitDown => {
                if let Some((_, _, pane_id)) = self.active_tab_and_pane() {
                    self.bridge.send(ClientRequest::SplitPane {
                        pane_id,
                        axis: SplitAxis::Vertical,
                        cwd: None,
                        shell_profile_id: None,
                    });
                }
            }
            AppAction::NewTab => {
                self.bridge.send(ClientRequest::CreateTab {
                    workspace_id: self.active_workspace().map(|w| w.id),
                    title: None,
                    cwd: None,
                    shell_profile_id: self.current_shell_profile_id(),
                });
            }
            AppAction::NextTab => {
                if self.state.top_tabs.len() > 1 {
                    let current_idx = self
                        .active_top_tab()
                        .and_then(|active| self.state.top_tabs.iter().position(|t| t.id == active.id))
                        .unwrap_or(0);
                    let next = &self.state.top_tabs[(current_idx + 1) % self.state.top_tabs.len()];
                    self.bridge.send(ClientRequest::FocusTab {
                        workspace_id: next.active_workspace,
                        tab_id: next.id,
                    });
                }
            }
            AppAction::PrevTab => {
                if self.state.top_tabs.len() > 1 {
                    let len = self.state.top_tabs.len();
                    let current_idx = self
                        .active_top_tab()
                        .and_then(|active| self.state.top_tabs.iter().position(|t| t.id == active.id))
                        .unwrap_or(0);
                    let prev = &self.state.top_tabs[(current_idx + len - 1) % len];
                    self.bridge.send(ClientRequest::FocusTab {
                        workspace_id: prev.active_workspace,
                        tab_id: prev.id,
                    });
                }
            }
            AppAction::NewWorkspace => {
                self.open_new_workspace_dialog(cx);
            }
            AppAction::ClosePane => {
                if let Some((_, _, pane_id)) = self.active_tab_and_pane() {
                    self.bridge.send(ClientRequest::ClosePane { pane_id });
                }
            }
            AppAction::ToggleZoom => {
                if let Some((_, tab_id, pane_id)) = self.active_tab_and_pane() {
                    self.bridge
                        .send(ClientRequest::ToggleZoom { tab_id, pane_id });
                }
            }
            AppAction::ToggleSidebar => {
                self.sidebar_visible = !self.sidebar_visible;
                cx.notify();
            }
            AppAction::ToggleHelp => {
                self.show_guide = !self.show_guide;
                if self.show_guide {
                    self.ime_preedit = None;
                }
                cx.notify();
            }
            AppAction::ToggleAiAgentMode | AppAction::ToggleAiAssistant => {
                self.ai.toggle_sidebar();
                self.reset_cursor_blink();
                cx.notify();
            }
            AppAction::FocusDirection(direction) => {
                if let Some((_, tab_id, _)) = self.active_tab_and_pane() {
                    self.bridge
                        .send(ClientRequest::FocusDirection { tab_id, direction });
                }
            }
            AppAction::SelectWorkspace(idx) => {
                if let Some(ws_id) = self.visible_workspaces().get(idx).map(|w| w.id) {
                    self.bridge.send(ClientRequest::FocusWorkspace {
                        workspace_id: ws_id,
                    });
                }
            }
            AppAction::Copy => {
                self.copy_active_selection(cx);
            }
            AppAction::Paste => {
                self.paste_from_clipboard(cx);
            }
        }
    }

    fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some((_, _, pane_id)) = self.active_tab_and_pane() else {
            return;
        };
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let Some(text) = item.text() else {
            return;
        };
        if self.ai.sidebar_open && self.ai.input_focused {
            self.ai.commit_input_text(&text);
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        let bracketed = self
            .screens
            .get(&pane_id)
            .is_some_and(|s| s.bracketed_paste);
        let payload = encode_paste_payload(&text, bracketed);
        self.context_menu = None;
        self.bridge.send(ClientRequest::SendInput {
            pane_id,
            data: payload,
        });
    }

    fn extract_selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        let screen = self.screens.get(&sel.pane_id)?;
        let ((sc, sr), (ec, er)) = sel.normalized();
        let mut lines = Vec::new();
        let max_row = er.min(screen.rows_data.len().saturating_sub(1));
        for (r, row) in screen.rows_data.iter().enumerate().take(max_row + 1).skip(sr) {
            let start_c = if r == sr { sc } else { 0 };
            let end_c = if r == er {
                ec.min(row.len().saturating_sub(1))
            } else {
                row.len().saturating_sub(1)
            };
            let mut s = String::new();
            for cell in row.iter().take(end_c + 1).skip(start_c) {
                if !cell.flags.wide_spacer {
                    s.push(cell.ch);
                }
            }
            lines.push(s.trim_end().to_string());
        }
        let joined = lines.join("\n");
        if joined.is_empty() {
            None
        } else {
            Some(joined)
        }
    }

    fn point_to_cell(&self, pane_id: PaneId, pos: Point<Pixels>) -> Option<(usize, usize)> {
        let metrics = self.metrics.borrow().get(&pane_id).copied()?;
        let rel_x = (f32::from(pos.x) - f32::from(metrics.origin.x)).max(0.0);
        let rel_y = (f32::from(pos.y) - f32::from(metrics.origin.y)).max(0.0);
        let col = (rel_x / f32::from(metrics.cell_width).max(1.0)).floor() as usize;
        let row = (rel_y / f32::from(metrics.line_height).max(1.0)).floor() as usize;
        Some((
            col.min(metrics.cols.saturating_sub(1) as usize),
            row.min(metrics.rows.saturating_sub(1) as usize),
        ))
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Never swallow Windows system Alt+F4.
        if event.keystroke.modifiers.alt
            && !event.keystroke.modifiers.control
            && !event.keystroke.modifiers.shift
            && event.keystroke.key.eq_ignore_ascii_case("f4")
        {
            return;
        }

        // If Windows IME claimed this keystroke (VK_PROCESSKEY) or has an active
        // composition / candidate list, yield without `stop_propagation()` so GPUI
        // calls Win32 `TranslateMessage` and Backspace/Enter/Arrows edit the IME
        // composition instead of mutating already-committed text.
        if win32_window::is_ime_processing_key(window) {
            return;
        }

        if self.context_menu.is_some() && event.keystroke.key.eq_ignore_ascii_case("escape") {
            self.context_menu = None;
            cx.notify();
            cx.stop_propagation();
            return;
        }

        if self.ai.settings_modal.is_some() {
            if event.keystroke.modifiers.control && !event.keystroke.modifiers.alt {
                if event.keystroke.key.eq_ignore_ascii_case("v") {
                    if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text())
                        && let Some(modal) = &mut self.ai.settings_modal
                    {
                        modal.commit_text(&text);
                        self.reset_cursor_blink();
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                if event.keystroke.key.eq_ignore_ascii_case("c") {
                    if let Some(modal) = &self.ai.settings_modal
                        && !modal.active_text().is_empty()
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            modal.active_text().to_string(),
                        ));
                    }
                    cx.stop_propagation();
                    return;
                }
            }
            let outcome = self.ai.settings_modal.as_mut().map(|m| {
                m.handle_key(
                    &event.keystroke.key,
                    event.keystroke.modifiers.control,
                    event.keystroke.modifiers.alt,
                )
            });
            match outcome {
                Some(AiDialogKeyOutcome::PassToIme) => {}
                Some(AiDialogKeyOutcome::Cancel) => {
                    self.close_ai_settings(window, cx);
                    cx.stop_propagation();
                }
                Some(AiDialogKeyOutcome::Save) => {
                    self.save_ai_settings_modal(window, cx);
                    cx.stop_propagation();
                }
                Some(AiDialogKeyOutcome::Consumed) | None => {
                    self.reset_cursor_blink();
                    cx.notify();
                    cx.stop_propagation();
                }
            }
            return;
        }

        if self.editor.is_some() {
            if event.keystroke.modifiers.alt
                && !event.keystroke.modifiers.control
                && !event.keystroke.modifiers.shift
                && event.keystroke.key.eq_ignore_ascii_case("f4")
            {
                return;
            }
            if event.keystroke.modifiers.control
                && !event.keystroke.modifiers.alt
                && event.keystroke.key.eq_ignore_ascii_case("v")
            {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
                    && let Some(ed) = &mut self.editor
                {
                    ed.commit_text(&text);
                    self.reset_cursor_blink();
                    cx.notify();
                }
                cx.stop_propagation();
                return;
            }
            let outcome = self.editor.as_mut().map(|ed| {
                ed.handle_key(
                    &event.keystroke.key,
                    event.keystroke.modifiers.control,
                    event.keystroke.modifiers.alt,
                    event.keystroke.modifiers.shift,
                )
            });
            match outcome {
                Some(EditorKeyOutcome::PassToIme) => {}
                Some(EditorKeyOutcome::Closed) => {
                    self.close_editor(window, cx);
                    cx.stop_propagation();
                }
                Some(EditorKeyOutcome::Saved | EditorKeyOutcome::Consumed) | None => {
                    self.reset_cursor_blink();
                    cx.notify();
                    cx.stop_propagation();
                }
            }
            return;
        }

        if self.dialogs.is_open() {
            if event.keystroke.modifiers.alt
                && !event.keystroke.modifiers.control
                && !event.keystroke.modifiers.shift
                && event.keystroke.key.eq_ignore_ascii_case("f4")
            {
                return;
            }
            if event.keystroke.modifiers.control && !event.keystroke.modifiers.alt {
                if event.keystroke.key.eq_ignore_ascii_case("v") {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.dialogs.commit_text(&text);
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                if event.keystroke.key.eq_ignore_ascii_case("c") {
                    if let Some(text) = self.dialogs.selected_text_for_copy() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
                    }
                    cx.stop_propagation();
                    return;
                }
                if event.keystroke.key.eq_ignore_ascii_case("x") {
                    if let Some(text) = self.dialogs.cut_selected_text() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
            }
            match self.dialogs.handle_key(
                &event.keystroke.key,
                event.keystroke.modifiers.control,
                event.keystroke.modifiers.alt,
            ) {
                DialogKeyOutcome::PassToIme => {}
                DialogKeyOutcome::Consumed => {
                    cx.notify();
                    cx.stop_propagation();
                }
                DialogKeyOutcome::Cancelled => {
                    window.focus(&self.focus_handle);
                    cx.notify();
                    cx.stop_propagation();
                }
                DialogKeyOutcome::Submit(cmd) => {
                    self.dispatch_dialog_command(cmd);
                    window.focus(&self.focus_handle);
                    cx.notify();
                    cx.stop_propagation();
                }
            }
            return;
        }

        if self.show_guide {
            // Never swallow Windows Alt+F4 while the guide modal is visible.
            if event.keystroke.modifiers.alt
                && !event.keystroke.modifiers.control
                && !event.keystroke.modifiers.shift
                && event.keystroke.key.eq_ignore_ascii_case("f4")
            {
                return;
            }
            if event.keystroke.key.eq_ignore_ascii_case("escape") {
                self.close_guide(window, cx);
                cx.stop_propagation();
                return;
            }
            if event.is_held && self.keymap.is_prefix_armed() {
                cx.stop_propagation();
                return;
            }
            let cfg_ks = to_config_keystroke(&event.keystroke);
            if matches!(
                self.keymap.handle_key(&cfg_ks),
                KeyOutcome::Action(AppAction::ToggleHelp)
            ) {
                self.close_guide(window, cx);
            }
            cx.stop_propagation();
            return;
        }

        if event.is_held && self.keymap.is_prefix_armed() {
            return;
        }
        let cfg_ks = to_config_keystroke(&event.keystroke);
        match self.keymap.handle_key(&cfg_ks) {
            KeyOutcome::Action(action) => {
                self.perform_action(action, cx);
                cx.stop_propagation();
            }
            KeyOutcome::ConsumedPrefix => {
                cx.notify();
                cx.stop_propagation();
            }
            KeyOutcome::PassThrough => {
                if self.ai.sidebar_open && self.ai.input_focused {
                    if event.keystroke.modifiers.control
                        && !event.keystroke.modifiers.alt
                        && event.keystroke.key.eq_ignore_ascii_case("v")
                    {
                        if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                            self.ai.commit_input_text(&text);
                            self.reset_cursor_blink();
                            cx.notify();
                        }
                        cx.stop_propagation();
                        return;
                    }
                    let active_ws_id = self.active_workspace().map(|w| w.id);
                    match self.ai.handle_sidebar_key(
                        active_ws_id,
                        &event.keystroke.key,
                        event.keystroke.modifiers.control,
                        event.keystroke.modifiers.alt,
                        event.keystroke.modifiers.shift,
                    ) {
                        AiSidebarKeyOutcome::PassToIme => {}
                        AiSidebarKeyOutcome::SubmitPrompt(text) => {
                            self.reset_cursor_blink();
                            self.submit_ai_prompt(text, None, cx);
                            cx.stop_propagation();
                        }
                        AiSidebarKeyOutcome::ApprovePending => {
                            self.approve_pending_ai_action(cx);
                            cx.stop_propagation();
                        }
                        AiSidebarKeyOutcome::FillCommandToTerminal => {
                            self.fill_pending_command_to_terminal(window, cx);
                            cx.stop_propagation();
                        }
                        AiSidebarKeyOutcome::RejectPending => {
                            self.reject_pending_ai_action(cx);
                            cx.stop_propagation();
                        }
                        AiSidebarKeyOutcome::ContinueStepLimit => {
                            self.continue_step_limit_ai_action(cx);
                            cx.stop_propagation();
                        }
                        AiSidebarKeyOutcome::StopActiveRun => {
                            self.stop_active_ai_run(cx);
                            cx.stop_propagation();
                        }
                        AiSidebarKeyOutcome::UnfocusToTerminal | AiSidebarKeyOutcome::Consumed => {
                            self.reset_cursor_blink();
                            cx.notify();
                            cx.stop_propagation();
                        }
                    }
                    return;
                }

                if let Some((_, _, pane_id)) = self.active_tab_and_pane()
                    && let Some(bytes) = encode_keystroke_to_pty(&event.keystroke)
                {
                    self.selection = None;
                    self.context_menu = None;
                    self.reset_cursor_blink();
                    self.bridge.send(ClientRequest::SendInput {
                        pane_id,
                        data: bytes,
                    });
                    cx.stop_propagation();
                }
            }
        }
    }

    fn render_titlebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_ws = self.active_workspace();
        let active_top_tab_id = self.active_top_tab().map(|t| t.id);
        let is_zoomed = active_ws
            .and_then(|w| w.tabs.iter().find(|t| t.id == w.active_tab))
            .is_some_and(|t| t.layout.zoomed_pane.is_some());

        let tabs: Vec<(TabId, Option<WorkspaceId>, String, bool, bool)> = self
            .state
            .top_tabs
            .iter()
            .map(|t| {
                let has_unread = t.workspace_ids.iter().any(|wid| {
                    self.state
                        .workspaces
                        .iter()
                        .find(|w| w.id == *wid)
                        .is_some_and(|w| w.unread_count > 0)
                });
                (
                    t.id,
                    t.active_workspace,
                    t.title.clone(),
                    Some(t.id) == active_top_tab_id,
                    has_unread,
                )
            })
            .collect();

        let prefix_armed = self.keymap.is_prefix_armed();

        div()
            .id("titlebar")
            .h(px(38.0))
            .w_full()
            .bg(Theme::bg_titlebar())
            .border_b_1()
            .border_color(Theme::border_subtle())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .pl(px(10.0))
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
                            .id("btn-toggle-sidebar")
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .bg(if self.sidebar_visible {
                                Theme::bg_card_active()
                            } else {
                                Theme::bg_card()
                            })
                            .text_color(Theme::accent_blue())
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("wmux")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.perform_action(AppAction::ToggleSidebar, cx);
                            })),
                    )
                    .children(tabs.into_iter().map(
                        |(tab_id, tab_active_ws, title, is_active, has_unread)| {
                            let title_for_dbl = title.clone();
                            let title_for_btn = title.clone();
                            div()
                                .id(SharedString::from(format!("tab-{tab_id}")))
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .px(px(10.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .bg(if is_active {
                                    Theme::bg_card_active()
                                } else {
                                    Theme::bg_titlebar()
                                })
                                .hover(|s| {
                                    if is_active {
                                        s.bg(Theme::bg_card_active())
                                    } else {
                                        s.bg(Theme::bg_card_hover())
                                    }
                                })
                                .border_1()
                                .border_color(if is_active {
                                    Theme::border_focus()
                                } else {
                                    Theme::bg_titlebar()
                                })
                                .text_xs()
                                .when(is_active, |el| el.font_weight(gpui::FontWeight::MEDIUM))
                                .text_color(if is_active {
                                    Theme::text_primary()
                                } else {
                                    Theme::text_secondary()
                                })
                                .when(!is_active && has_unread, |el| {
                                    el.child(
                                        div()
                                            .w(px(6.0))
                                            .h(px(6.0))
                                            .rounded(px(3.0))
                                            .bg(Theme::accent_blue()),
                                    )
                                })
                                .child(title)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                        if ev.click_count >= 2 {
                                            this.open_rename_tab(tab_id, title_for_dbl.clone(), cx);
                                            cx.stop_propagation();
                                        }
                                    }),
                                )
                                .on_click(cx.listener(move |this, _, window, _| {
                                    this.bridge.send(ClientRequest::FocusTab {
                                        workspace_id: tab_active_ws,
                                        tab_id,
                                    });
                                    window.focus(&this.focus_handle);
                                }))
                                .when(is_active, |el| {
                                    el.child(
                                        div()
                                            .id(SharedString::from(format!("tab-rename-{tab_id}")))
                                            .px(px(2.0))
                                            .text_color(Theme::text_muted())
                                            .hover(|s| s.text_color(Theme::accent_blue()))
                                            .child("✎")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.open_rename_tab(
                                                    tab_id,
                                                    title_for_btn.clone(),
                                                    cx,
                                                );
                                            })),
                                    )
                                })
                                .child(
                                    div()
                                        .id(SharedString::from(format!("tab-close-{tab_id}")))
                                        .px(px(3.0))
                                        .text_color(Theme::text_muted())
                                        .hover(|s| s.text_color(Theme::status_error()))
                                        .child("×")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.bridge.send(ClientRequest::CloseTab { tab_id });
                                        })),
                                )
                        },
                    ))
                    .child(
                        div()
                            .id("btn-new-tab")
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(Theme::text_secondary())
                            .hover(|s| s.bg(Theme::bg_card_hover()).text_color(Theme::text_primary()))
                            .child("+ Tab")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.perform_action(AppAction::NewTab, cx);
                                window.focus(&this.focus_handle);
                            })),
                    )
                    .when(is_zoomed, |el| {
                        el.child(
                            div()
                                .id("badge-zoom")
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(Theme::accent_blue())
                                .text_color(Theme::bg_canvas())
                                .text_xs()
                                .font_weight(gpui::FontWeight::BOLD)
                                .cursor_pointer()
                                .child("ZOOM")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.perform_action(AppAction::ToggleZoom, cx);
                                })),
                        )
                    })
                    .when(prefix_armed, |el| {
                        el.child(
                            div()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(Theme::status_waiting())
                                .text_color(Theme::bg_canvas())
                                .text_xs()
                                .font_weight(gpui::FontWeight::BOLD)
                                .child("PREFIX"),
                        )
                    }),
            )
            .child(
                // Draggable titlebar spacer: uses native GPUI `WindowControlArea::Drag` so
                // `WM_NCHITTEST` returns `HTCAPTION` for smooth Windows drag, double-click
                // maximize/restore, Aero Snap, and system menu with zero RefCell re-entrancy.
                // Top 4px stays clear when windowed so `HTTOP` top-edge resize works smoothly.
                // If a click arrives via `WM_LBUTTONDOWN` before hover updates hit-testing,
                // the `on_mouse_down` fallback triggers async `WM_SYSCOMMAND` move/maximize.
                div()
                    .id("titlebar-drag")
                    .flex_1()
                    .min_w(px(48.0))
                    .h_full()
                    .when(!window.is_maximized(), |el| el.pt(px(4.0)))
                    .child(
                        div()
                            .id("titlebar-drag-inner")
                            .size_full()
                            .window_control_area(WindowControlArea::Drag)
                            .on_mouse_down(MouseButton::Left, |ev: &MouseDownEvent, window, cx| {
                                if ev.click_count >= 2 {
                                    win32_window::release_capture_and_toggle_maximize(window);
                                    cx.stop_propagation();
                                } else if win32_window::is_client_captured(window) {
                                    win32_window::start_titlebar_drag_if_captured(window);
                                    cx.stop_propagation();
                                }
                            }),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .h_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        div()
                            .id("btn-split-h")
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(Theme::text_secondary())
                            .hover(|s| s.bg(Theme::bg_card_hover()).text_color(Theme::text_primary()))
                            .child("Split →")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.perform_action(AppAction::SplitRight, cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-split-v")
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(Theme::text_secondary())
                            .hover(|s| s.bg(Theme::bg_card_hover()).text_color(Theme::text_primary()))
                            .child("Split ↓")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.perform_action(AppAction::SplitDown, cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-titlebar-ai")
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .font_family("Microsoft YaHei UI")
                            .bg(if self.ai.sidebar_open {
                                Theme::bg_card_active()
                            } else {
                                Theme::bg_titlebar()
                            })
                            .border_1()
                            .border_color(if self.ai.sidebar_open {
                                Theme::accent_blue()
                            } else {
                                Theme::border_subtle()
                            })
                            .text_xs()
                            .text_color(if self.ai.sidebar_open {
                                Theme::accent_blue()
                            } else {
                                Theme::text_secondary()
                            })
                            .hover(|s| s.bg(Theme::bg_card_hover()).text_color(Theme::accent_blue()))
                            .child("✦ AI")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.ai.toggle_sidebar();
                                this.reset_cursor_blink();
                                window.focus(&this.focus_handle);
                                cx.stop_propagation();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-help-guide")
                            .mr(px(4.0))
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .font_family("Microsoft YaHei UI")
                            .bg(if self.show_guide {
                                Theme::bg_card_active()
                            } else {
                                Theme::bg_titlebar()
                            })
                            .text_xs()
                            .text_color(if self.show_guide {
                                Theme::accent_blue()
                            } else {
                                Theme::text_secondary()
                            })
                            .hover(|s| s.bg(Theme::bg_card_hover()).text_color(Theme::text_primary()))
                            .child("? 说明")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_guide(window, cx);
                                cx.stop_propagation();
                            })),
                    )
                    .child(
                        div()
                            .h_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .child(
                                div()
                                    .id("win-min")
                                    .w(px(42.0))
                                    .h_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .window_control_area(WindowControlArea::Min)
                                    .text_color(Theme::text_secondary())
                                    .hover(|s| {
                                        s.bg(Theme::bg_card_hover())
                                            .text_color(Theme::text_primary())
                                    })
                                    .child("─")
                                    .on_click(|_, window, cx| {
                                        win32_window::minimize_window(window);
                                        cx.stop_propagation();
                                    }),
                            )
                            .child(
                                div()
                                    .id("win-max")
                                    .w(px(42.0))
                                    .h_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .window_control_area(WindowControlArea::Max)
                                    .text_color(Theme::text_secondary())
                                    .hover(|s| {
                                        s.bg(Theme::bg_card_hover())
                                            .text_color(Theme::text_primary())
                                    })
                                    .child(if window.is_maximized() { "❐" } else { "□" })
                                    .on_click(cx.listener(|_, _, window, cx| {
                                        win32_window::toggle_maximize_window(window);
                                        cx.stop_propagation();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("win-close")
                                    .w(px(42.0))
                                    .h_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .window_control_area(WindowControlArea::Close)
                                    .text_color(Theme::text_secondary())
                                    .hover(|s| {
                                        s.bg(Theme::status_error())
                                            .text_color(Theme::bg_canvas())
                                    })
                                    .child("×")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let close_all = !this.config.keep_daemon_on_close;
                                        if !win32_window::close_window(window) {
                                            shutdown_background_daemon_once(close_all);
                                            window.remove_window();
                                            cx.quit();
                                        }
                                        cx.stop_propagation();
                                    })),
                            ),
                    ),
            )
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_ws_id = self.active_workspace().map(|w| w.id);
        let visible_workspaces = self.visible_workspaces();
        let running_panes = self
            .state
            .panes
            .iter()
            .filter(|p| p.lifecycle == PaneLifecycle::Running)
            .count();
        let shell_label = self
            .shells
            .get(self.selected_shell_idx)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "PowerShell".to_string());

        div()
            .id("sidebar")
            .w(px(248.0))
            .h_full()
            .bg(Theme::bg_sidebar())
            .border_r_1()
            .border_color(Theme::border_subtle())
            .flex()
            .flex_col()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .p(px(10.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(px(4.0))
                            .pb(px(4.0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(Theme::text_muted())
                                    .child("WORKSPACES"),
                            )
                            .child(
                                div()
                                    .id("btn-new-ws")
                                    .px(px(8.0))
                                    .py(px(2.0))
                                    .rounded(px(5.0))
                                    .cursor_pointer()
                                    .bg(Theme::bg_card())
                                    .hover(|s| s.bg(Theme::bg_card_active()))
                                    .text_xs()
                                    .text_color(Theme::accent_blue())
                                    .child("+ New")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.perform_action(AppAction::NewWorkspace, cx);
                                    })),
                            ),
                    )
                    .children(visible_workspaces.into_iter().enumerate().map(|(idx, ws)| {
                        let ws_id = ws.id;
                        let ws_name_for_dbl = ws.name.clone();
                        let ws_name_for_btn = ws.name.clone();
                        let is_active = Some(ws_id) == active_ws_id;
                        let short_cwd = format_compact_cwd(ws.cwd.as_deref());
                        let git_text = ws.git.as_ref().map(|g| {
                            if g.dirty {
                                format!("{}*", g.branch)
                            } else {
                                g.branch.clone()
                            }
                        });
                        let status_label = Theme::status_label(ws.agent_status);
                        let status_color = Theme::status_color(ws.agent_status);
                        let has_unread = ws.unread_count > 0;
                        let dormant = ws.dormant;

                        div()
                            .id(SharedString::from(format!("ws-{ws_id}")))
                            .p(px(9.0))
                            .rounded(px(8.0))
                            .cursor_pointer()
                            .bg(if is_active {
                                Theme::bg_card_active()
                            } else {
                                Theme::bg_card()
                            })
                            .border_1()
                            .border_color(if has_unread {
                                Theme::accent_blue()
                            } else if is_active {
                                Theme::border_focus()
                            } else {
                                Theme::border_subtle()
                            })
                            .hover(|s| s.bg(Theme::bg_card_hover()))
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    if ev.click_count >= 2 {
                                        this.open_rename_workspace(
                                            ws_id,
                                            ws_name_for_dbl.clone(),
                                            cx,
                                        );
                                        cx.stop_propagation();
                                    }
                                }),
                            )
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.bridge
                                    .send(ClientRequest::FocusWorkspace { workspace_id: ws_id });
                            }))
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
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .w(px(7.0))
                                                    .h(px(7.0))
                                                    .rounded(px(4.0))
                                                    .bg(if has_unread {
                                                        Theme::accent_blue()
                                                    } else {
                                                        status_color
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(if dormant {
                                                        Theme::text_secondary()
                                                    } else {
                                                        Theme::text_primary()
                                                    })
                                                    .child(ws.name.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .when(idx < 9, |el| {
                                                el.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(Theme::text_muted())
                                                        .child(format!("Alt+{}", idx + 1)),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "ws-rename-{ws_id}"
                                                    )))
                                                    .text_xs()
                                                    .text_color(Theme::text_muted())
                                                    .hover(|s| s.text_color(Theme::accent_blue()))
                                                    .child("✎")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.open_rename_workspace(
                                                                ws_id,
                                                                ws_name_for_btn.clone(),
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "ws-close-{ws_id}"
                                                    )))
                                                    .text_xs()
                                                    .text_color(Theme::text_muted())
                                                    .hover(|s| s.text_color(Theme::status_error()))
                                                    .child("×")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.bridge.send(
                                                                ClientRequest::CloseWorkspace {
                                                                    workspace_id: ws_id,
                                                                },
                                                            );
                                                        },
                                                    )),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .text_xs()
                                    .text_color(Theme::text_muted())
                                    .child(short_cwd)
                                    .when_some(git_text, |el, branch| {
                                        el.child(
                                            div()
                                                .px(px(5.0))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(Theme::bg_sidebar())
                                                .text_color(Theme::status_completed())
                                                .child(branch),
                                        )
                                    }),
                            )
                            .when_some(status_label, |el, label| {
                                let detail = ws
                                    .status_message
                                    .as_deref()
                                    .map(|m| format!("{label} · {m}"))
                                    .unwrap_or_else(|| label.to_string());
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(status_color)
                                        .child(detail),
                                )
                            })
                            .when(dormant, |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(Theme::text_muted())
                                        .child("Dormant (click to wake)"),
                                )
                            })
                    })),
            )
            .child(
                div()
                    .p(px(10.0))
                    .border_t_1()
                    .border_color(Theme::border_subtle())
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id("btn-cycle-shell")
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(Theme::bg_card())
                            .hover(|s| s.bg(Theme::bg_card_hover()))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .child(div().text_color(Theme::text_muted()).child("Shell"))
                            .child(div().text_color(Theme::text_primary()).child(shell_label))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if !this.shells.is_empty() {
                                    this.selected_shell_idx =
                                        (this.selected_shell_idx + 1) % this.shells.len();
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        div()
                            .id("btn-explorer-menu")
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(Theme::bg_card())
                            .hover(|s| s.bg(Theme::bg_card_hover()))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .font_family("Microsoft YaHei UI")
                            .text_xs()
                            .child(div().text_color(Theme::text_muted()).child("目录右键菜单"))
                            .child(
                                div()
                                    .text_color(if self.explorer_menu_installed {
                                        Theme::status_completed()
                                    } else {
                                        Theme::accent_blue()
                                    })
                                    .child(if self.explorer_menu_installed {
                                        "已启用"
                                    } else {
                                        "点击注册"
                                    }),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_explorer_context_menu(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-sidebar-ai-cfg")
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(Theme::bg_card())
                            .hover(|s| s.bg(Theme::bg_card_hover()))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .font_family("Microsoft YaHei UI")
                            .text_xs()
                            .child(div().text_color(Theme::text_muted()).child("AI 终端助手"))
                            .child(
                                div()
                                    .text_color(if self.config.ai.is_ready() {
                                        Theme::accent_blue()
                                    } else {
                                        Theme::status_waiting()
                                    })
                                    .child(if self.config.ai.is_ready() {
                                        self.config.ai.model.clone()
                                    } else {
                                        "点击配置".to_string()
                                    }),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_ai_settings(cx);
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if self.connection_error.is_some() {
                                Theme::status_error()
                            } else {
                                Theme::text_muted()
                            })
                            .child(match &self.connection_error {
                                Some(err) => format!("Daemon disconnected: {err}"),
                                None => format!("wmuxd alive · {running_panes} active"),
                            }),
                    ),
            )
    }

    fn render_split_node(
        &self,
        tab_id: TabId,
        active_pane: PaneId,
        node: &SplitNode,
        path: Vec<SplitBranch>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match node {
            SplitNode::Leaf { pane_id } => {
                self.render_pane_leaf(tab_id, *pane_id, *pane_id == active_pane, cx)
                    .into_any_element()
            }
            SplitNode::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let first_pct = (*ratio * 100.0).clamp(10.0, 90.0);
                let second_pct = 100.0 - first_pct;

                let mut p1 = path.clone();
                p1.push(SplitBranch::First);
                let mut p2 = path.clone();
                p2.push(SplitBranch::Second);

                let first_el = self.render_split_node(tab_id, active_pane, first, p1, cx);
                let second_el = self.render_split_node(tab_id, active_pane, second, p2, cx);

                let axis_copy = *axis;
                let ratio_copy = *ratio;
                let divider_path = path.clone();

                let divider = match axis_copy {
                    SplitAxis::Horizontal => div()
                        .id(SharedString::from(format!("div-{tab_id}-{:?}", path)))
                        .w(px(4.0))
                        .h_full()
                        .bg(Theme::border_subtle())
                        .hover(|s| s.bg(Theme::accent_blue()))
                        .cursor(CursorStyle::ResizeLeftRight)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, window, _| {
                                let span = f32::from(window.viewport_size().width)
                                    - if this.sidebar_visible { 248.0 } else { 0.0 };
                                this.active_drag = Some(ActiveSplitDrag {
                                    tab_id,
                                    path: divider_path.clone(),
                                    axis: axis_copy,
                                    start_mouse: ev.position,
                                    start_ratio: ratio_copy,
                                    container_span: span.max(200.0),
                                });
                            }),
                        ),
                    SplitAxis::Vertical => div()
                        .id(SharedString::from(format!("div-{tab_id}-{:?}", path)))
                        .h(px(4.0))
                        .w_full()
                        .bg(Theme::border_subtle())
                        .hover(|s| s.bg(Theme::accent_blue()))
                        .cursor(CursorStyle::ResizeUpDown)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, window, _| {
                                let span = f32::from(window.viewport_size().height) - 38.0;
                                this.active_drag = Some(ActiveSplitDrag {
                                    tab_id,
                                    path: divider_path.clone(),
                                    axis: axis_copy,
                                    start_mouse: ev.position,
                                    start_ratio: ratio_copy,
                                    container_span: span.max(200.0),
                                });
                            }),
                        ),
                };

                match axis_copy {
                    SplitAxis::Horizontal => div()
                        .size_full()
                        .flex()
                        .flex_row()
                        .child(
                            div()
                                .h_full()
                                .w(relative(first_pct / 100.0))
                                .overflow_hidden()
                                .child(first_el),
                        )
                        .child(divider)
                        .child(
                            div()
                                .h_full()
                                .w(relative(second_pct / 100.0))
                                .overflow_hidden()
                                .child(second_el),
                        )
                        .into_any_element(),
                    SplitAxis::Vertical => div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .w_full()
                                .h(relative(first_pct / 100.0))
                                .overflow_hidden()
                                .child(first_el),
                        )
                        .child(divider)
                        .child(
                            div()
                                .w_full()
                                .h(relative(second_pct / 100.0))
                                .overflow_hidden()
                                .child(second_el),
                        )
                        .into_any_element(),
                }
            }
        }
    }

    fn render_pane_leaf(
        &self,
        tab_id: TabId,
        pane_id: PaneId,
        is_active: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let info = self.pane_info(pane_id);
        let title = info
            .map(|p| p.title.clone())
            .unwrap_or_else(|| "Terminal".to_string());
        let lifecycle_tag = info.and_then(|p| match p.lifecycle {
            PaneLifecycle::Dormant => Some("Dormant"),
            PaneLifecycle::Exited { .. } => Some("Exited"),
            PaneLifecycle::Running => None,
        });
        let screen = self.screens.get(&pane_id).cloned();
        let agent_status = info.map(|p| p.agent_status).unwrap_or_default();
        let pane_cwd = info.and_then(|p| p.cwd.clone());
        let hovered_for_pane = self
            .hovered_link
            .as_ref()
            .filter(|(pid, _)| *pid == pane_id)
            .map(|(_, link)| link.clone());
        let detected_err = screen
            .as_ref()
            .and_then(|scr| detect_terminal_error(&scr.rows_data, agent_status));

        // Compute floating selection toolbar info when a non-empty selection has finished dragging.
        let selection_toolbar = if self.selecting_pane.is_none()
            && let Some(sel) = self.selection
            && sel.pane_id == pane_id
            && sel.start != sel.end
            && let Some(selected_text) = self.extract_selected_text()
        {
            let ((sc, sr), (_, er)) = sel.normalized();
            let metrics_opt = self.metrics.borrow().get(&pane_id).copied();
            let (left_px, top_px) = if let Some(m) = metrics_opt {
                let cell_w = f32::from(m.cell_width).max(6.0);
                let line_h = f32::from(m.line_height).max(14.0);
                let max_x = (m.cols as f32 * cell_w - 210.0).max(8.0);
                let x = (8.0 + sc as f32 * cell_w).clamp(8.0, max_x);
                let y = if sr >= 2 {
                    (6.0 + sr as f32 * line_h - 32.0).max(4.0)
                } else {
                    6.0 + (er + 1) as f32 * line_h + 4.0
                };
                (px(x), px(y))
            } else {
                (px(16.0), px(12.0))
            };
            let url_in_sel = extract_first_url_from_text(&selected_text);
            Some((left_px, top_px, selected_text, url_in_sel))
        } else {
            None
        };

        let metrics_map = Rc::clone(&self.metrics);
        let sizes_map = Rc::clone(&self.last_sent_sizes);
        let req_tx_bridge = self.bridge.clone_sender();
        let on_metrics: Rc<dyn Fn(PaneId, TerminalMetrics)> = Rc::new(move |pid, m| {
            metrics_map.borrow_mut().insert(pid, m);
            let mut sizes = sizes_map.borrow_mut();
            if sizes.get(&pid).copied() != Some((m.cols, m.rows)) {
                sizes.insert(pid, (m.cols, m.rows));
                let _ = req_tx_bridge.send(ClientRequest::ResizePane {
                    pane_id: pid,
                    cols: m.cols,
                    rows: m.rows,
                });
            }
        });

        let ai_has_keyboard = self.ai.sidebar_open && self.ai.input_focused;
        let show_terminal_ime = is_active && !ai_has_keyboard && self.ai.settings_modal.is_none();

        let canvas = TerminalCanvas::new(
            pane_id,
            screen,
            self.resolved_font_family.clone(),
            px(self.config.font_size),
            self.config.line_height,
            is_active,
            self.cursor_blink.is_visible() && !ai_has_keyboard,
            self.selection,
            hovered_for_pane.clone(),
            if show_terminal_ime {
                self.ime_preedit.clone()
            } else {
                None
            },
            self.focus_handle.clone(),
            cx.entity(),
            on_metrics,
        );

        let err_banner_el = render_pane_error_banner(pane_id, &self.ai, detected_err.as_ref(), cx);

        div()
            .id(SharedString::from(format!("pane-{pane_id}")))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg_canvas())
            .border_1()
            .border_color(if is_active {
                Theme::border_focus()
            } else {
                Theme::border_subtle()
            })
            .child(
                div()
                    .h(px(26.0))
                    .w_full()
                    .px(px(8.0))
                    .bg(Theme::bg_sidebar())
                    .border_b_1()
                    .border_color(Theme::border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .text_xs()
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
                                    .flex_shrink_0()
                                    .w(px(6.0))
                                    .h(px(6.0))
                                    .rounded(px(3.0))
                                    .bg(if is_active {
                                        Theme::accent_blue()
                                    } else {
                                        Theme::text_muted()
                                    }),
                            )
                            .child(
                                div()
                                    .whitespace_nowrap()
                                    .text_color(if is_active {
                                        Theme::text_primary()
                                    } else {
                                        Theme::text_muted()
                                    })
                                    .child(title),
                            )
                            .when_some(lifecycle_tag, |el, tag| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(Theme::status_waiting())
                                        .child(format!("[{tag}]")),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!("pane-zoom-{pane_id}")))
                                    .cursor_pointer()
                                    .px(px(2.0))
                                    .text_color(Theme::text_muted())
                                    .hover(|s| s.text_color(Theme::text_primary()))
                                    .child("⤢")
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.bridge
                                            .send(ClientRequest::ToggleZoom { tab_id, pane_id });
                                    })),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("pane-close-{pane_id}")))
                                    .cursor_pointer()
                                    .px(px(2.0))
                                    .text_color(Theme::text_muted())
                                    .hover(|s| s.text_color(Theme::status_error()))
                                    .child("×")
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.bridge.send(ClientRequest::ClosePane { pane_id });
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("pane-body-{pane_id}")))
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .cursor(if hovered_for_pane.is_some() {
                        CursorStyle::PointingHand
                    } else {
                        CursorStyle::IBeam
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus_handle);
                            this.ai.unfocus_input();
                            this.reset_cursor_blink();
                            this.context_menu = None;
                            this.had_selection_before_click =
                                this.selection.is_some_and(|s| s.start != s.end);
                            this.bridge.send(ClientRequest::FocusPane { pane_id });
                            if let Some(cell) = this.point_to_cell(pane_id, ev.position) {
                                this.selecting_pane = Some(pane_id);
                                this.selection = Some(GridSelection {
                                    pane_id,
                                    start: cell,
                                    end: cell,
                                });
                            } else {
                                this.selection = None;
                            }
                            cx.notify();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus_handle);
                            this.reset_cursor_blink();
                            this.bridge.send(ClientRequest::FocusPane { pane_id });
                            let clicked_url = this
                                .point_to_cell(pane_id, ev.position)
                                .and_then(|(c, r)| {
                                    this.screens
                                        .get(&pane_id)
                                        .and_then(|scr| find_url_at_cell(&scr.rows_data, c, r))
                                })
                                .map(|u| u.url)
                                .or_else(|| {
                                    this.extract_selected_text()
                                        .and_then(|t| extract_first_url_from_text(&t))
                                });
                            this.context_menu = Some(PaneContextMenu {
                                pane_id,
                                position: ev.position,
                                url: clicked_url,
                            });
                            cx.notify();
                        }),
                    )
                    .on_scroll_wheel(cx.listener(move |this, ev: &ScrollWheelEvent, _, _| {
                        let lines = match ev.delta {
                            ScrollDelta::Lines(pt) => (pt.y * 3.0).round() as i32,
                            ScrollDelta::Pixels(pt) => (f32::from(pt.y) / 16.0).round() as i32,
                        };
                        if lines != 0 {
                            this.bridge.send(ClientRequest::ScrollPane {
                                pane_id,
                                delta_lines: lines,
                            });
                        }
                    }))
                    .child(canvas)
                    // Floating Selection Action Pill: Click to Copy / Open Link / Ask AI
                    .when_some(
                        selection_toolbar,
                        |body_el, (left_px, top_px, selected_text, sel_url)| {
                            let sel_for_ai = selected_text.clone();
                            body_el.child(
                                div()
                                    .id(SharedString::from(format!("sel-toolbar-{pane_id}")))
                                    .absolute()
                                    .left(left_px)
                                    .top(top_px)
                                    .px(px(6.0))
                                    .py(px(4.0))
                                    .rounded(px(6.0))
                                    .bg(Theme::bg_modal())
                                    .border_1()
                                    .border_color(Theme::border_focus())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_mouse_up(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("sel-copy-{pane_id}")))
                                            .px(px(8.0))
                                            .py(px(2.0))
                                            .rounded(px(4.0))
                                            .cursor_pointer()
                                            .bg(Theme::accent_blue())
                                            .font_family("Microsoft YaHei UI")
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(Theme::bg_canvas())
                                            .child("复制")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_text_with_toast(
                                                    selected_text.clone(),
                                                    cx,
                                                );
                                            })),
                                    )
                                    .when_some(sel_url, |bar, url_target| {
                                        bar.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "sel-open-url-{pane_id}"
                                                )))
                                                .px(px(8.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .cursor_pointer()
                                                .bg(Theme::bg_card_active())
                                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                                .font_family("Microsoft YaHei UI")
                                                .text_xs()
                                                .text_color(Theme::accent_blue())
                                                .child("打开链接")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if win32_window::open_external_url(&url_target)
                                                    {
                                                        this.selection = None;
                                                        this.show_toast(
                                                            "✓ 已在浏览器中打开链接",
                                                            cx,
                                                        );
                                                    }
                                                })),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "sel-ask-ai-{pane_id}"
                                            )))
                                            .px(px(8.0))
                                            .py(px(2.0))
                                            .rounded(px(4.0))
                                            .cursor_pointer()
                                            .bg(Theme::bg_card_active())
                                            .hover(|s| s.bg(Theme::bg_card_hover()))
                                            .font_family("Microsoft YaHei UI")
                                            .text_xs()
                                            .text_color(Theme::text_primary())
                                            .child("✦ 问 AI")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.ask_ai_about_selection(
                                                    pane_id,
                                                    sel_for_ai.clone(),
                                                    cx,
                                                );
                                            })),
                                    ),
                            )
                        },
                    )
                    // Hovered URL bottom-left tooltip badge
                    .when_some(hovered_for_pane, |body_el, link| {
                        let preview: String = link.url.chars().take(72).collect();
                        body_el.child(
                            div()
                                .absolute()
                                .left(px(8.0))
                                .bottom(px(6.0))
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(5.0))
                                .bg(Theme::bg_modal())
                                .border_1()
                                .border_color(Theme::border_kbd())
                                .font_family("Microsoft YaHei UI")
                                .text_xs()
                                .text_color(Theme::accent_blue())
                                .child(format!("单击跳转浏览器: {preview}")),
                        )
                    }),
            )
            .when_some(err_banner_el, |el, banner| el.child(banner))
            .when_some(pane_cwd, |el, _| el)
    }
}

impl Focusable for WmuxApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl WmuxApp {
    fn active_ime_preedit(&self) -> Option<&str> {
        if let Some(modal) = &self.ai.settings_modal {
            modal.ime_preedit.as_deref()
        } else if let Some(ed) = &self.editor {
            ed.ime_preedit()
        } else if self.dialogs.is_open() {
            self.dialogs.ime_preedit()
        } else if self.ai.sidebar_open && self.ai.input_focused {
            self.ai.ime_preedit.as_deref()
        } else {
            self.ime_preedit.as_deref()
        }
    }

    fn find_pane_under_point(&self, pos: Point<Pixels>) -> Option<(PaneId, (usize, usize))> {
        let map = self.metrics.borrow();
        for (&pane_id, m) in map.iter() {
            let left = f32::from(m.origin.x);
            let top = f32::from(m.origin.y);
            let right = left + m.cols as f32 * f32::from(m.cell_width);
            let bottom = top + m.rows as f32 * f32::from(m.line_height);
            let px_x = f32::from(pos.x);
            let px_y = f32::from(pos.y);
            if px_x >= left && px_x <= right && px_y >= top && px_y <= bottom {
                drop(map);
                if let Some(cell) = self.point_to_cell(pane_id, pos) {
                    return Some((pane_id, cell));
                }
                return None;
            }
        }
        None
    }

    fn render_context_menu(&self, menu: &PaneContextMenu, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let vp = window.viewport_size();
        let max_x = (f32::from(vp.width) - 210.0).max(8.0);
        let max_y = (f32::from(vp.height) - 38.0 - 180.0).max(8.0);
        let x = px(f32::from(menu.position.x).clamp(8.0, max_x));
        let y = px((f32::from(menu.position.y) - 38.0).clamp(8.0, max_y));

        let pane_id = menu.pane_id;
        let has_selection = self.selection.is_some_and(|s| s.start != s.end);
        let url_opt = menu.url.clone();
        let selected_for_ai = self.extract_selected_text();
        let pane_cwd = self.pane_info(pane_id).and_then(|p| p.cwd.clone());
        let is_ai_open = self.ai.sidebar_open;

        let menu_item = |id: &'static str, label: &'static str, accent: bool| {
            div()
                .id(id)
                .w_full()
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(5.0))
                .cursor_pointer()
                .hover(|s| s.bg(Theme::bg_card_active()))
                .font_family("Microsoft YaHei UI")
                .text_xs()
                .text_color(if accent {
                    Theme::accent_blue()
                } else {
                    Theme::text_primary()
                })
                .child(label)
        };

        div()
            .id("pane-context-menu-backdrop")
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.context_menu = None;
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.context_menu = None;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("pane-context-menu")
                    .absolute()
                    .left(x)
                    .top(y)
                    .w(px(202.0))
                    .p(px(5.0))
                    .rounded(px(8.0))
                    .bg(Theme::bg_modal())
                    .border_1()
                    .border_color(Theme::border_kbd())
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_up(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .when(has_selection, |el| {
                        el.child(
                            menu_item("ctx-copy", "复制选中内容 (Ctrl+Shift+C)", true).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.copy_active_selection(cx);
                                }),
                            ),
                        )
                    })
                    .child(
                        menu_item("ctx-paste", "粘贴剪贴板 (Ctrl+Shift+V)", false).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.paste_from_clipboard(cx);
                            }),
                        ),
                    )
                    .when_some(url_opt, |el, target_url| {
                        el.child(
                            menu_item("ctx-open-url", "在浏览器中打开链接", true).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.context_menu = None;
                                    if win32_window::open_external_url(&target_url) {
                                        this.show_toast("✓ 已在浏览器中打开链接", cx);
                                    }
                                }),
                            ),
                        )
                    })
                    .when_some(selected_for_ai, |el, sel_txt| {
                        el.child(
                            menu_item("ctx-ask-ai", "✦ 让 AI 分析选中内容", false).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.ask_ai_about_selection(pane_id, sel_txt.clone(), cx);
                                }),
                            ),
                        )
                    })
                    .child(div().h(px(1.0)).my(px(2.0)).bg(Theme::border_subtle()))
                    .child(
                        menu_item("ctx-new-tab-here", "在此目录新建独立 Tab", false).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.bridge.send(ClientRequest::CreateTab {
                                    workspace_id: this.active_workspace().map(|w| w.id),
                                    title: None,
                                    cwd: pane_cwd.clone(),
                                    shell_profile_id: this.current_shell_profile_id(),
                                });
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        menu_item(
                            "ctx-toggle-ai",
                            if is_ai_open {
                                "收起右侧 AI 智能体"
                            } else {
                                "✦ 打开右侧 AI 智能体"
                            },
                            false,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.context_menu = None;
                            this.ai.toggle_sidebar();
                            cx.notify();
                        })),
                    ),
            )
    }
}

impl EntityInputHandler for WmuxApp {
    fn text_for_range(
        &mut self,
        _range: Range<usize>,
        _adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        self.active_ime_preedit().map(ToString::to_string)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let len = self
            .active_ime_preedit()
            .map(|s| s.encode_utf16().count())
            .unwrap_or(0);
        Some(UTF16Selection {
            range: len..len,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.active_ime_preedit().and_then(|s| {
            let len = s.encode_utf16().count();
            if len > 0 { Some(0..len) } else { None }
        })
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(modal) = &mut self.ai.settings_modal {
            modal.ime_preedit = None;
        } else if let Some(ed) = &mut self.editor {
            ed.set_ime_preedit(None);
        } else if self.dialogs.is_open() {
            self.dialogs.set_ime_preedit(None);
        } else if self.ai.sidebar_open && self.ai.input_focused {
            self.ai.ime_preedit = None;
        } else {
            self.ime_preedit = None;
        }
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(modal) = &mut self.ai.settings_modal {
            modal.commit_text(text);
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if let Some(ed) = &mut self.editor {
            ed.commit_text(text);
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if self.dialogs.is_open() {
            self.dialogs.commit_text(text);
            cx.notify();
            return;
        }
        self.ime_preedit = None;
        if self.show_guide {
            cx.notify();
            return;
        }
        if !text.is_empty() && self.ai.sidebar_open && self.ai.input_focused {
            self.ai.commit_input_text(text);
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if !text.is_empty()
            && let Some((_, _, pane_id)) = self.active_tab_and_pane()
        {
            self.selection = None;
            self.reset_cursor_blink();
            self.bridge.send(ClientRequest::SendInput {
                pane_id,
                data: text.as_bytes().to_vec(),
            });
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next_preedit = if new_text.is_empty() {
            None
        } else {
            Some(new_text.to_string())
        };
        if let Some(modal) = &mut self.ai.settings_modal {
            modal.ime_preedit = next_preedit;
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if let Some(ed) = &mut self.editor {
            ed.set_ime_preedit(next_preedit);
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if self.dialogs.is_open() {
            self.dialogs.set_ime_preedit(next_preedit);
            cx.notify();
            return;
        }
        if self.show_guide {
            self.ime_preedit = None;
            cx.notify();
            return;
        }
        if self.ai.sidebar_open && self.ai.input_focused {
            self.ai.ime_preedit = next_preedit;
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        self.reset_cursor_blink();
        self.ime_preedit = next_preedit;
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let (_, _, pane_id) = self.active_tab_and_pane()?;
        let metrics = self.metrics.borrow().get(&pane_id).copied()?;
        let cursor = self
            .screens
            .get(&pane_id)
            .map(|s| s.cursor)
            .unwrap_or(wmux_protocol::model::CursorSnapshot {
                col: 0,
                row: 0,
                visible: true,
            });
        Some(Bounds::new(
            Point::new(
                metrics.origin.x + metrics.cell_width * cursor.col as f32,
                metrics.origin.y + metrics.line_height * cursor.row as f32,
            ),
            gpui::Size::new(metrics.cell_width, metrics.line_height)
                .min(&element_bounds.size),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(0)
    }
}

impl Render for WmuxApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_ws_id = self.active_workspace().map(|w| w.id);
        let active_ws_name = self.active_workspace().map(|w| w.name.clone());
        let active_pane_snapshot = self
            .active_tab_and_pane()
            .and_then(|(_, _, pid)| self.pane_info(pid).cloned());

        let main_viewport: AnyElement = if let Some(ws) = self.active_workspace()
            && let Some(tab) = ws.tabs.iter().find(|t| t.id == ws.active_tab)
        {
            if let Some(zoomed) = tab.layout.zoomed_pane {
                self.render_pane_leaf(tab.id, zoomed, true, cx)
                    .into_any_element()
            } else {
                self.render_split_node(tab.id, tab.active_pane, &tab.layout.root, Vec::new(), cx)
            }
        } else {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(Theme::bg_canvas())
                .text_color(Theme::text_muted())
                .child("Connecting to wmuxd...")
                .into_any_element()
        };

        let ai_sidebar_el: Option<AnyElement> = if self.ai.sidebar_open {
            let mono_font = self.resolved_font_family.to_string();
            let cursor_vis = self.cursor_blink.is_visible();
            Some(
                render_ai_sidebar(
                    active_ws_id,
                    active_ws_name.as_deref(),
                    active_pane_snapshot.as_ref(),
                    &self.ai,
                    &self.config.ai,
                    &mono_font,
                    cursor_vis,
                    cx,
                )
                .into_any_element(),
            )
        } else {
            None
        };

        div()
            .id("wmux-root")
            .size_full()
            .bg(Theme::bg_canvas())
            .text_color(Theme::text_primary())
            .flex()
            .flex_col()
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if let Some((start_x, start_w)) = this.ai.resizing_sidebar {
                    let delta = start_x - f32::from(ev.position.x);
                    this.ai.sidebar_width = (start_w + delta).clamp(280.0, 640.0);
                    cx.notify();
                } else if let Some(drag) = &this.active_drag {
                    let delta = match drag.axis {
                        SplitAxis::Horizontal => {
                            f32::from(ev.position.x) - f32::from(drag.start_mouse.x)
                        }
                        SplitAxis::Vertical => {
                            f32::from(ev.position.y) - f32::from(drag.start_mouse.y)
                        }
                    };
                    let new_ratio = (drag.start_ratio + delta / drag.container_span).clamp(0.1, 0.9);
                    this.bridge.send(ClientRequest::ResizeSplit {
                        tab_id: drag.tab_id,
                        path: drag.path.clone(),
                        ratio: new_ratio,
                    });
                } else if let Some(pid) = this.selecting_pane
                    && let Some(cell) = this.point_to_cell(pid, ev.position)
                    && let Some(sel) = &mut this.selection
                    && sel.pane_id == pid
                {
                    sel.end = cell;
                    cx.notify();
                } else {
                    let next_hover = this.find_pane_under_point(ev.position).and_then(
                        |(pid, (col, row))| {
                            this.screens
                                .get(&pid)
                                .and_then(|scr| find_url_at_cell(&scr.rows_data, col, row))
                                .map(|url| (pid, url))
                        },
                    );
                    if this.hovered_link != next_hover {
                        this.hovered_link = next_hover;
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, _, cx| {
                    if this.ai.resizing_sidebar.take().is_some() {
                        this.config.ai.sidebar_width =
                            (this.ai.sidebar_width.round() as u16).clamp(280, 640);
                        let _ = AppConfig::save_ai_config(&this.config.ai);
                    }
                    this.active_drag = None;
                    let finished_pane = this.selecting_pane.take();
                    if let Some(sel) = this.selection
                        && sel.start == sel.end
                    {
                        this.selection = None;
                        // Single click (without dragging or clearing an existing selection) on a link opens the browser!
                        if !this.had_selection_before_click
                            && let Some(pid) = finished_pane
                            && let Some((col, row)) = this.point_to_cell(pid, ev.position)
                            && let Some(link) = this
                                .screens
                                .get(&pid)
                                .and_then(|scr| find_url_at_cell(&scr.rows_data, col, row))
                            && win32_window::open_external_url(&link.url)
                        {
                            this.show_toast("✓ 已在浏览器中打开链接", cx);
                        }
                    }
                    this.had_selection_before_click = false;
                    cx.notify();
                }),
            )
            .child(self.render_titlebar(window, cx))
            .child(
                // Keep `.track_focus` on the body below the titlebar: GPUI's `track_focus`
                // calls `window.prevent_default()` on MouseDown, which causes GPUI's Windows
                // `handle_nc_mouse_down_msg` to swallow `WM_NCLBUTTONDOWN(HTCAPTION)` if it
                // is an ancestor of the draggable titlebar.
                div()
                    .id("wmux-body")
                    .relative()
                    .track_focus(&self.focus_handle)
                    .on_key_down(cx.listener(Self::on_key_down))
                    .flex_1()
                    .w_full()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .when(self.sidebar_visible, |el| el.child(self.render_sidebar(cx)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_hidden()
                            .child(main_viewport),
                    )
                    .when_some(ai_sidebar_el, |el, sidebar| el.child(sidebar))
                    .when(self.show_guide, |el| {
                        el.child(render_guide_modal(&self.config, cx))
                    })
                    .when(self.dialogs.is_open(), |el| {
                        let first_cwd = self
                            .visible_workspaces()
                            .first()
                            .and_then(|w| w.cwd.clone())
                            .or_else(|| self.state.workspaces.first().and_then(|w| w.cwd.clone()));
                        el.child(render_workspace_dialog(&self.dialogs, first_cwd, cx))
                    })
                    .when_some(self.editor.as_ref(), |el, ed| {
                        el.child(render_code_editor_modal(
                            ed,
                            &self.resolved_font_family,
                            self.cursor_blink.is_visible(),
                            cx,
                        ))
                    })
                    .when_some(self.ai.settings_modal.clone(), |el, modal| {
                        el.child(render_ai_settings_modal(
                            &modal,
                            &self.config.ai,
                            self.cursor_blink.is_visible(),
                            cx,
                        ))
                    })
                    .when_some(self.context_menu.clone(), |el, menu| {
                        el.child(self.render_context_menu(&menu, window, cx))
                    })
                    .when_some(self.toast_banner.as_ref(), |el, (msg, _)| {
                        el.child(
                            div()
                                .id("toast-banner")
                                .absolute()
                                .top(px(12.0))
                                .right(px(16.0))
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .bg(Theme::bg_modal())
                                .border_1()
                                .border_color(Theme::accent_blue())
                                .font_family("Microsoft YaHei UI")
                                .text_xs()
                                .text_color(Theme::text_primary())
                                .child(msg.clone()),
                        )
                    }),
            )
    }
}

fn format_compact_cwd(cwd: Option<&str>) -> String {
    let Some(raw) = cwd else {
        return "~".to_string();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "~".to_string();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 26 {
        return trimmed.to_string();
    }
    let tail: String = chars[chars.len() - 24..].iter().collect();
    format!("…{tail}")
}

fn summarize_tool_call(tc: &ToolCall) -> String {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&tc.arguments) else {
        return String::new();
    };
    let raw = match tc.name.as_str() {
        "run_command" => val.get("command").and_then(|v| v.as_str()).unwrap_or(""),
        "read_file" | "list_directory" | "open_editor" => {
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
