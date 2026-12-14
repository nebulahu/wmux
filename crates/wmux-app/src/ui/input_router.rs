use crate::config::{AppAction, KeyOutcome};
use crate::ui::ai_panel::{
    AgentSessionTarget, AiDialogKeyOutcome, AiSidebarKeyOutcome, ApprovalTarget,
    ContextAttachment, PendingAgentAction,
};
use crate::ui::app_view::WmuxApp;
use crate::ui::command_palette::PaletteKeyOutcome;
use crate::ui::key_encoding::{encode_keystroke_to_pty, encode_paste_payload, to_config_keystroke};
use crate::ui::mission_control::MissionControlKeyOutcome;
use crate::ui::search_bar::SearchKeyOutcome;
use crate::ui::warp_input::{
    CompletionItem, CompletionKind, ResolvedInputKind, WarpInputAction,
    detect_shell_continuation_prompt, format_submission_for_shell_with_options,
    should_use_warp_input,
};
use crate::ui::win32_window;
use crate::ui::workspace_dialogs::DialogKeyOutcome;
use gpui::{
    App, Bounds, ClipboardItem, Context, EntityInputHandler, FocusHandle, Focusable, KeyDownEvent,
    Pixels, Point, UTF16Selection, Window,
};
use std::ops::Range;
use wmux_protocol::ipc::ClientRequest;
use wmux_protocol::layout::SplitAxis;
use wmux_protocol::model::PaneId;

impl WmuxApp {
    pub(crate) fn perform_action(&mut self, action: AppAction, cx: &mut Context<Self>) {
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
                    self.system.refresh_os_flags();
                }
                cx.notify();
            }
            AppAction::ToggleAiAgentMode | AppAction::ToggleAiAssistant => {
                self.ai.toggle_sidebar();
                self.reset_cursor_blink();
                cx.notify();
            }
            AppAction::FindInPane => {
                self.open_pane_search(cx);
            }
            AppAction::CommandPalette => {
                self.open_command_palette(cx);
            }
            AppAction::ToggleBroadcastInput => {
                self.toggle_broadcast_input(cx);
            }
            AppAction::ToggleMissionControl => {
                self.toggle_mission_control(cx);
            }
            AppAction::TogglePaneViewMode => {
                if let Some((_, _, pane_id)) = self.active_tab_and_pane() {
                    self.toggle_pane_view_mode(pane_id, cx);
                }
            }
            AppAction::SelectPrevBlock => {
                if let Some((_, _, pane_id)) = self.active_tab_and_pane()
                    && self.pane_view_mode(pane_id) == wmux_protocol::model::PaneViewMode::Blocks
                {
                    let default_mode = self.default_pane_view_mode();
                    let entry = self
                        .pane_blocks
                        .entry(pane_id)
                        .or_insert_with(|| crate::ui::block_state::PaneBlockUiState::new(default_mode));
                    entry.select_prev();
                    cx.notify();
                }
            }
            AppAction::SelectNextBlock => {
                if let Some((_, _, pane_id)) = self.active_tab_and_pane()
                    && self.pane_view_mode(pane_id) == wmux_protocol::model::PaneViewMode::Blocks
                {
                    let default_mode = self.default_pane_view_mode();
                    let entry = self
                        .pane_blocks
                        .entry(pane_id)
                        .or_insert_with(|| crate::ui::block_state::PaneBlockUiState::new(default_mode));
                    entry.select_next();
                    cx.notify();
                }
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

    pub(crate) fn is_warp_input_active(&self, pane_id: PaneId) -> bool {
        if self.search.open && self.search.pane_id == Some(pane_id) {
            return false;
        }
        let Some(entry) = self.pane_blocks.get(&pane_id) else {
            return false;
        };
        let is_running = entry.active_block.is_some();
        let alt_screen = self.screens.get(&pane_id).is_some_and(|s| s.alt_screen);
        should_use_warp_input(
            entry.view_mode,
            is_running,
            alt_screen,
            entry.running_fullscreen,
            entry.warp_input.raw_pty_override,
        )
    }

    pub(crate) fn is_warp_input_ime_target(&self, pane_id: PaneId) -> bool {
        self.is_warp_input_active(pane_id)
            && self
                .pane_blocks
                .get(&pane_id)
                .is_some_and(|e| e.filter_open.is_none())
    }

    pub(crate) fn submit_warp_input_command(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        let shell_id = self
            .pane_info(pane_id)
            .map(|p| p.shell.id.clone())
            .unwrap_or_else(|| "pwsh".to_string());
        let in_cont = self
            .screens
            .get(&pane_id)
            .is_some_and(|s| detect_shell_continuation_prompt(s).is_some());
        let submitted = {
            let Some(entry) = self.pane_blocks.get_mut(&pane_id) else {
                return;
            };
            entry.warp_input.in_continuation = in_cont;
            let kind = entry.warp_input.resolve_input_kind();
            entry.warp_input.submit_checked(&shell_id).map(|cmd| {
                let atts = if kind == ResolvedInputKind::Agent {
                    entry.warp_input.take_attachments()
                } else {
                    Vec::new()
                };
                (cmd, kind, atts)
            })
        };
        let Some((cmd, kind, attachments)) = submitted else {
            self.reset_cursor_blink();
            cx.notify();
            return;
        };
        self.dispatch_warp_input_submission(pane_id, &cmd, kind, attachments, cx);
    }

    fn dispatch_warp_input_submission(
        &mut self,
        pane_id: PaneId,
        cmd: &str,
        kind: ResolvedInputKind,
        attachments: Vec<ContextAttachment>,
        cx: &mut Context<Self>,
    ) {
        match kind {
            ResolvedInputKind::Shell => {
                self.submit_warp_input_text(pane_id, cmd, cx);
            }
            ResolvedInputKind::Nl2Cmd => {
                let intent = cmd.trim().strip_prefix("# ").unwrap_or(cmd.trim()).trim();
                if !intent.is_empty() {
                    self.generate_nl2cmd_into_warp_input(pane_id, intent.to_string(), cx);
                }
            }
            ResolvedInputKind::Agent => {
                self.submit_universal_agent_input(pane_id, cmd.to_string(), attachments, cx);
            }
        }
    }

    pub(crate) fn refresh_warp_special_completions(&mut self, pane_id: PaneId) {
        let Some((at_opt, slash_opt, was_special_open)) = self.pane_blocks.get(&pane_id).map(|e| {
            let special_open = e.warp_input.completion().open
                && e.warp_input.completion().items.iter().any(|it| {
                    matches!(
                        it.kind,
                        CompletionKind::ContextAttachment | CompletionKind::SlashCommand
                    )
                });
            (
                e.warp_input.active_at_mention(),
                e.warp_input.active_slash_command(),
                special_open,
            )
        }) else {
            return;
        };

        if let Some((range, query)) = at_opt {
            let items = self.build_at_context_completions(pane_id, range, &query);
            if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
                entry.warp_input.open_custom_completion(items);
            }
            return;
        }

        if let Some((range, query)) = slash_opt {
            let items = self.build_slash_command_completions(pane_id, range, &query);
            if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
                entry.warp_input.open_custom_completion(items);
            }
            return;
        }

        if was_special_open
            && let Some(entry) = self.pane_blocks.get_mut(&pane_id)
        {
            entry.warp_input.open_custom_completion(Vec::new());
        }
    }

    fn build_at_context_completions(
        &self,
        pane_id: PaneId,
        replace_range: Range<usize>,
        query: &str,
    ) -> Vec<CompletionItem> {
        let q_lower = query.trim().to_ascii_lowercase();
        let mut items: Vec<CompletionItem> = Vec::new();

        // 1. @git diff
        if q_lower.is_empty() || "git".contains(&q_lower) || "diff".contains(&q_lower) {
            items.push(CompletionItem {
                label: "@git diff".to_string(),
                insert_text: String::new(),
                replace_range: replace_range.clone(),
                kind: CompletionKind::ContextAttachment,
                detail: Some("附带当前仓库 Git 状态与 Diff".to_string()),
                attachment: Some(ContextAttachment::GitDiff { staged: false }),
            });
        }

        // 2. @block (recent completed terminal blocks in this pane)
        if let Some(ui) = self.pane_blocks.get(&pane_id) {
            for blk in ui.blocks.iter().rev().take(6) {
                let cmd_short: String = blk.summary.command.trim().chars().take(36).collect();
                let label = format!("@block #{} · {cmd_short}", blk.summary.id);
                let searchable = format!("block {} {}", blk.summary.id, blk.summary.command)
                    .to_ascii_lowercase();
                if q_lower.is_empty() || searchable.contains(&q_lower) {
                    let exit_code = match blk.summary.state {
                        wmux_protocol::model::BlockState::Completed { exit_code } => exit_code,
                        _ => None,
                    };
                    items.push(CompletionItem {
                        label,
                        insert_text: String::new(),
                        replace_range: replace_range.clone(),
                        kind: CompletionKind::ContextAttachment,
                        detail: Some(match exit_code {
                            Some(0) => "命令块 · 成功".to_string(),
                            Some(c) => format!("命令块 · 失败 ({c})"),
                            None => "命令块".to_string(),
                        }),
                        attachment: Some(ContextAttachment::Block {
                            block_id: blk.summary.id,
                            command_preview: blk.summary.command.clone(),
                            exit_code,
                        }),
                    });
                }
            }
        }

        // 3. @pane (other panes in the same workspace)
        if let Some(ws_id) = self.pane_info(pane_id).map(|p| p.workspace_id) {
            for p in self
                .state
                .panes
                .iter()
                .filter(|p| p.workspace_id == ws_id && p.id != pane_id)
                .take(4)
            {
                let label = format!("@pane #{} · {}", p.id.short(), p.shell.name);
                let searchable = format!("pane {} {}", p.id.short(), p.title).to_ascii_lowercase();
                if q_lower.is_empty() || searchable.contains(&q_lower) {
                    items.push(CompletionItem {
                        label,
                        insert_text: String::new(),
                        replace_range: replace_range.clone(),
                        kind: CompletionKind::ContextAttachment,
                        detail: Some(p.cwd.clone().unwrap_or_else(|| "分屏输出".to_string())),
                        attachment: Some(ContextAttachment::PaneOutput {
                            pane_id: p.id,
                            label: p.shell.name.clone(),
                        }),
                    });
                }
            }
        }

        // 4. @file (Worktree-aware cached file index fuzzy search)
        if let Some(ws_id) = self.pane_info(pane_id).map(|p| p.workspace_id)
            && let Some(root) = self.resolve_pane_effective_cwd(ws_id, Some(pane_id))
        {
            let file_query = q_lower
                .strip_prefix("file:")
                .or_else(|| q_lower.strip_prefix("file/"))
                .unwrap_or(&q_lower);
            let index = crate::repo_index::get_or_build_repo_index(&root);
            for (rel, abs) in index.search_files(file_query, 12) {
                items.push(CompletionItem {
                    label: format!("@file {rel}"),
                    insert_text: String::new(),
                    replace_range: replace_range.clone(),
                    kind: CompletionKind::ContextAttachment,
                    detail: Some("引用文件内容".to_string()),
                    attachment: Some(ContextAttachment::File {
                        path: abs,
                        line_range: None,
                    }),
                });
            }
        }

        items.truncate(16);
        items
    }

    fn build_slash_command_completions(
        &self,
        pane_id: PaneId,
        replace_range: Range<usize>,
        query: &str,
    ) -> Vec<CompletionItem> {
        let q_lower = query.trim().to_ascii_lowercase();
        let builtins: &[(&str, &str, &str)] = &[
            ("/plan", "/plan ", "先只读调研并生成可审批执行计划"),
            ("/execute", "/execute ", "切换为动手执行模式并执行任务"),
            ("/diagnose", "/diagnose ", "切换为只读诊断问答模式"),
            ("/clear", "/clear", "清空当前分屏内联 AI 会话上下文"),
            ("/compact", "/compact", "立即压缩较早对话上下文为证据摘要"),
            ("/rules", "/rules", "查看当前项目已自动加载的 AI Rules"),
        ];
        let mut items = Vec::new();
        for (label, insert, desc) in builtins {
            let name = label.trim_start_matches('/');
            if q_lower.is_empty() || name.contains(&q_lower) {
                items.push(CompletionItem {
                    label: (*label).to_string(),
                    insert_text: (*insert).to_string(),
                    replace_range: replace_range.clone(),
                    kind: CompletionKind::SlashCommand,
                    detail: Some((*desc).to_string()),
                    attachment: None,
                });
            }
        }
        if let Some(ws_id) = self.pane_info(pane_id).map(|p| p.workspace_id)
            && let Some(dir) = self.resolve_pane_effective_cwd(ws_id, Some(pane_id))
        {
            for wf in crate::project_rules::load_project_workflows(&dir) {
                if q_lower.is_empty() || wf.name.to_ascii_lowercase().contains(&q_lower) {
                    items.push(CompletionItem {
                        label: format!("/{}", wf.name),
                        insert_text: format!("/{} ", wf.name),
                        replace_range: replace_range.clone(),
                        kind: CompletionKind::SlashCommand,
                        detail: Some(format!("工作流 · {}", wf.description)),
                        attachment: None,
                    });
                }
            }
        }
        items
    }

    fn submit_warp_input_text(&mut self, pane_id: PaneId, cmd: &str, cx: &mut Context<Self>) {
        let shell_id = self
            .pane_info(pane_id)
            .map(|p| p.shell.id.clone())
            .unwrap_or_else(|| "pwsh".to_string());
        let bracketed_paste = self
            .screens
            .get(&pane_id)
            .is_some_and(|s| s.bracketed_paste);
        let bytes = format_submission_for_shell_with_options(cmd, &shell_id, bracketed_paste);
        if !bytes.is_empty() {
            self.selection = None;
            self.context_menu = None;
            self.send_terminal_input_bytes(pane_id, bytes);
        }
        if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
            entry.clear_selection();
            entry.pinned_to_bottom = true;
            entry.scroll_handle.scroll_to_bottom();
        }
        self.reset_cursor_blink();
        cx.notify();
    }

    pub(crate) fn send_terminal_input_bytes(&mut self, primary_pane: PaneId, data: Vec<u8>) {
        let broadcast = self.active_tab_broadcast_panes();
        if broadcast.len() >= 2 && broadcast.contains(&primary_pane) {
            for pid in broadcast {
                self.bridge.send(ClientRequest::SendInput {
                    pane_id: pid,
                    data: data.clone(),
                });
            }
        } else {
            self.bridge.send(ClientRequest::SendInput {
                pane_id: primary_pane,
                data,
            });
        }
    }

    pub(crate) fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some((_, _, pane_id)) = self.active_tab_and_pane() else {
            return;
        };
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let Some(text) = item.text() else {
            return;
        };
        if self.palette.open {
            self.palette.commit_text(&text);
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if self.ai.sidebar_open && self.ai.input_focused {
            self.ai.commit_input_text(&text);
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if self.search.open && self.search.input_focused {
            if self.search.commit_text(&text) {
                self.dispatch_pane_search();
            }
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if self.is_warp_input_active(pane_id) {
            if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
                entry.warp_input.paste(&text);
            }
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        self.context_menu = None;
        let broadcast = self.active_tab_broadcast_panes();
        if broadcast.len() >= 2 && broadcast.contains(&pane_id) {
            for pid in broadcast {
                let bracketed = self.screens.get(&pid).is_some_and(|s| s.bracketed_paste);
                let payload = encode_paste_payload(&text, bracketed);
                self.bridge.send(ClientRequest::SendInput {
                    pane_id: pid,
                    data: payload,
                });
            }
        } else {
            let bracketed = self
                .screens
                .get(&pane_id)
                .is_some_and(|s| s.bracketed_paste);
            let payload = encode_paste_payload(&text, bracketed);
            self.bridge.send(ClientRequest::SendInput {
                pane_id,
                data: payload,
            });
        }
    }

    pub(crate) fn extract_selected_text(&self) -> Option<String> {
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

    pub(crate) fn point_to_cell(&self, pane_id: PaneId, pos: Point<Pixels>) -> Option<(usize, usize)> {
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

    pub(crate) fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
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

        if self.mission_control.open {
            if event.keystroke.modifiers.control || event.keystroke.modifiers.alt {
                let cfg_ks = to_config_keystroke(&event.keystroke);
                if matches!(
                    self.keymap.handle_key(&cfg_ks),
                    KeyOutcome::Action(AppAction::ToggleMissionControl)
                ) {
                    self.close_mission_control(window, cx);
                    cx.stop_propagation();
                    return;
                }
            }
            match self.mission_control.handle_key(
                &event.keystroke.key,
                event.keystroke.modifiers.control,
                event.keystroke.modifiers.alt,
            ) {
                MissionControlKeyOutcome::Close => {
                    self.close_mission_control(window, cx);
                }
                MissionControlKeyOutcome::ToggleFilter => {
                    self.toggle_mission_control_filter(cx);
                }
                MissionControlKeyOutcome::Jump(entry) => {
                    self.jump_to_mission_control_entry(*entry, window, cx);
                }
                MissionControlKeyOutcome::Consumed => {
                    cx.notify();
                }
            }
            cx.stop_propagation();
            return;
        }

        if self.palette.open {
            if event.keystroke.modifiers.control
                && !event.keystroke.modifiers.alt
                && event.keystroke.key.eq_ignore_ascii_case("v")
            {
                if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    self.palette.commit_text(&text);
                    self.reset_cursor_blink();
                    cx.notify();
                }
                cx.stop_propagation();
                return;
            }
            match self.palette.handle_key(
                &event.keystroke.key,
                event.keystroke.modifiers.control,
                event.keystroke.modifiers.alt,
            ) {
                PaletteKeyOutcome::PassToIme => {}
                PaletteKeyOutcome::Close => {
                    self.close_command_palette(window, cx);
                    cx.stop_propagation();
                }
                PaletteKeyOutcome::Execute(cmd) => {
                    self.execute_palette_command(cmd, window, cx);
                    cx.stop_propagation();
                }
                PaletteKeyOutcome::Consumed => {
                    self.reset_cursor_blink();
                    cx.notify();
                    cx.stop_propagation();
                }
            }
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

        if self.dialogs.is_open() {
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
                    self.dispatch_dialog_command(cmd, cx);
                    window.focus(&self.focus_handle);
                    cx.notify();
                    cx.stop_propagation();
                }
            }
            return;
        }

        if self.show_guide {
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
                if self.search.open && self.search.input_focused {
                    if event.keystroke.modifiers.control
                        && !event.keystroke.modifiers.alt
                        && event.keystroke.key.eq_ignore_ascii_case("v")
                    {
                        if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text())
                            && self.search.commit_text(&text)
                        {
                            self.dispatch_pane_search();
                            self.reset_cursor_blink();
                            cx.notify();
                        }
                        cx.stop_propagation();
                        return;
                    }
                    match self.search.handle_key(
                        &event.keystroke.key,
                        event.keystroke.modifiers.control,
                        event.keystroke.modifiers.alt,
                        event.keystroke.modifiers.shift,
                    ) {
                        SearchKeyOutcome::PassToIme => {}
                        SearchKeyOutcome::Close => {
                            self.close_pane_search(window, cx);
                            cx.stop_propagation();
                        }
                        SearchKeyOutcome::TriggerSearch => {
                            self.reset_cursor_blink();
                            self.dispatch_pane_search();
                            cx.notify();
                            cx.stop_propagation();
                        }
                        SearchKeyOutcome::StepMatch(delta) => {
                            self.step_pane_search(delta, cx);
                            cx.stop_propagation();
                        }
                        SearchKeyOutcome::Consumed => {
                            self.reset_cursor_blink();
                            cx.notify();
                            cx.stop_propagation();
                        }
                    }
                    return;
                }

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

                if let Some((_, _, pane_id)) = self.active_tab_and_pane() {
                    if self.handle_block_pane_key(pane_id, &event.keystroke, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if self.is_warp_input_active(pane_id) {
                        // Keyboard approval shortcuts when bottom WarpInput is empty and this
                        // pane's inline Agent has a pending approval or active run!
                        if let Some(ws_id) = self.pane_info(pane_id).map(|p| p.workspace_id)
                            && self
                                .pane_blocks
                                .get(&pane_id)
                                .is_some_and(|e| e.warp_input.is_empty() && !e.warp_input.completion().open)
                            && !event.keystroke.modifiers.control
                            && !event.keystroke.modifiers.alt
                        {
                            let target = AgentSessionTarget::Pane { ws_id, pane_id };
                            let lower_k = event.keystroke.key.to_ascii_lowercase();
                            let pending_kind = self
                                .ai
                                .pane_session(pane_id)
                                .and_then(|s| s.pending_action.as_ref())
                                .map(|p| matches!(
                                    p,
                                    PendingAgentAction::Approval {
                                        target: ApprovalTarget::RunCommand { .. },
                                        ..
                                    }
                                ));
                            if let Some(is_cmd) = pending_kind {
                                if lower_k == "enter" && !event.keystroke.modifiers.shift {
                                    self.approve_pending_ai_action_for(target, cx);
                                    cx.stop_propagation();
                                    return;
                                }
                                if lower_k == "tab" && is_cmd {
                                    self.fill_pending_command_to_terminal_for(target, window, cx);
                                    cx.stop_propagation();
                                    return;
                                }
                                if lower_k == "escape" {
                                    self.reject_pending_ai_action_for(target, cx);
                                    cx.stop_propagation();
                                    return;
                                }
                            } else if lower_k == "escape"
                                && self.ai.pane_session(pane_id).is_some_and(|s| s.is_running())
                            {
                                self.stop_active_ai_run_for(target, cx);
                                cx.stop_propagation();
                                return;
                            }
                        }

                        let cwd_path = self
                            .pane_info(pane_id)
                            .and_then(|p| self.resolve_pane_effective_cwd(p.workspace_id, Some(pane_id)))
                            .or_else(|| {
                                self.pane_info(pane_id)
                                    .and_then(|p| p.cwd.as_deref())
                                    .map(std::path::PathBuf::from)
                            });
                        let shell_id = self
                            .pane_info(pane_id)
                            .map(|p| p.shell.id.clone())
                            .unwrap_or_else(|| "pwsh".to_string());
                        let in_cont = self
                            .screens
                            .get(&pane_id)
                            .is_some_and(|s| detect_shell_continuation_prompt(s).is_some());
                        let pre_kind = self
                            .pane_blocks
                            .get(&pane_id)
                            .map(|e| e.warp_input.resolve_input_kind())
                            .unwrap_or(ResolvedInputKind::Shell);
                        let action = self.pane_blocks.get_mut(&pane_id).map(|entry| {
                            entry.warp_input.in_continuation = in_cont;
                            entry.warp_input.handle_key(
                                &event.keystroke.key,
                                event.keystroke.modifiers.control,
                                event.keystroke.modifiers.alt,
                                event.keystroke.modifiers.shift,
                                cwd_path.as_deref(),
                                &shell_id,
                            )
                        });
                        if let Some(action) = action {
                            match action {
                                WarpInputAction::PassToIme => {
                                    // Do NOT stop_propagation so GPUI / Win32 IME delivers text via EntityInputHandler.
                                    return;
                                }
                                WarpInputAction::Ignored => {
                                    // Unbound Ctrl/Alt chord: do not leak raw bytes to hidden idle PTY.
                                    return;
                                }
                                WarpInputAction::Consumed => {
                                    if matches!(
                                        event.keystroke.key.to_ascii_lowercase().as_str(),
                                        "backspace" | "delete"
                                    ) {
                                        self.refresh_warp_special_completions(pane_id);
                                        self.schedule_ghost_command_suggestion(pane_id, false, cx);
                                    }
                                    self.reset_cursor_blink();
                                    cx.notify();
                                    cx.stop_propagation();
                                    return;
                                }
                                WarpInputAction::SubmitCommand(cmd) => {
                                    let attachments = if pre_kind == ResolvedInputKind::Agent {
                                        self.pane_blocks
                                            .get_mut(&pane_id)
                                            .map(|e| e.warp_input.take_attachments())
                                            .unwrap_or_default()
                                    } else {
                                        Vec::new()
                                    };
                                    self.dispatch_warp_input_submission(
                                        pane_id,
                                        &cmd,
                                        pre_kind,
                                        attachments,
                                        cx,
                                    );
                                    cx.stop_propagation();
                                    return;
                                }
                                WarpInputAction::CopyToClipboard(text) => {
                                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                                    self.reset_cursor_blink();
                                    cx.notify();
                                    cx.stop_propagation();
                                    return;
                                }
                                WarpInputAction::RequestPaste => {
                                    if let Some(text) =
                                        cx.read_from_clipboard().and_then(|i| i.text())
                                        && let Some(entry) = self.pane_blocks.get_mut(&pane_id)
                                    {
                                        entry.warp_input.paste(&text);
                                    }
                                    self.reset_cursor_blink();
                                    cx.notify();
                                    cx.stop_propagation();
                                    return;
                                }
                                WarpInputAction::ForwardCtrlC => {
                                    self.send_terminal_input_bytes(pane_id, vec![0x03]);
                                    self.reset_cursor_blink();
                                    cx.notify();
                                    cx.stop_propagation();
                                    return;
                                }
                                WarpInputAction::SelectPrevBlock => {
                                    if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
                                        entry.select_prev();
                                    }
                                    cx.notify();
                                    cx.stop_propagation();
                                    return;
                                }
                                WarpInputAction::SelectNextBlock => {
                                    if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
                                        entry.select_next();
                                    }
                                    cx.notify();
                                    cx.stop_propagation();
                                    return;
                                }
                                WarpInputAction::FocusChanged(_) => {
                                    cx.notify();
                                    cx.stop_propagation();
                                    return;
                                }
                            }
                        }
                    }
                    if let Some(bytes) = encode_keystroke_to_pty(&event.keystroke) {
                        self.selection = None;
                        self.context_menu = None;
                        self.reset_cursor_blink();
                        self.send_terminal_input_bytes(pane_id, bytes);
                        cx.stop_propagation();
                    }
                }
            }
        }
    }

    fn handle_block_pane_key(
        &mut self,
        pane_id: PaneId,
        keystroke: &gpui::Keystroke,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.pane_view_mode(pane_id) != wmux_protocol::model::PaneViewMode::Blocks {
            return false;
        }
        if self
            .screens
            .get(&pane_id)
            .is_some_and(|scr| scr.alt_screen)
        {
            return false;
        }
        let (filter_block, selected_block, running_fullscreen) = {
            let Some(entry) = self.pane_blocks.get(&pane_id) else {
                return false;
            };
            (
                entry.filter_open,
                entry.selected_block,
                entry.running_fullscreen,
            )
        };
        if running_fullscreen {
            return false;
        }

        let key = keystroke.key.as_str();
        let has_ctrl_or_alt = keystroke.modifiers.control || keystroke.modifiers.alt;

        // 1. Active inline per-block filter typing.
        if let Some(block_id) = filter_block {
            if key == "escape" {
                if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
                    entry.filter_open = None;
                }
                cx.notify();
                return true;
            }
            if key == "backspace" {
                if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
                    entry.pop_filter_query(block_id);
                }
                cx.notify();
                return true;
            }
            if key == "enter" {
                if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
                    entry.filter_open = None;
                }
                cx.notify();
                return true;
            }
            if !has_ctrl_or_alt {
                let text = keystroke.key_char.as_deref().or_else(|| {
                    if key.chars().count() == 1 {
                        Some(key)
                    } else if key == "space" {
                        Some(" ")
                    } else {
                        None
                    }
                });
                if let Some(ch) = text
                    && !ch.chars().any(char::is_control)
                {
                    if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
                        entry.push_filter_query(block_id, ch);
                    }
                    cx.notify();
                    return true;
                }
            }
            return false;
        }

        // 2. Selected Block card keyboard shortcuts (when browsing cards via Ctrl+Up/Down or click).
        if let Some(block_id) = selected_block {
            if !has_ctrl_or_alt {
                match key {
                    "escape" => {
                        if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
                            entry.clear_selection();
                            entry.pinned_to_bottom = true;
                            entry.scroll_handle.scroll_to_bottom();
                        }
                        cx.notify();
                        return true;
                    }
                    "space" | "enter" => {
                        if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
                            entry.toggle_collapsed(block_id);
                        }
                        cx.notify();
                        return true;
                    }
                    "c" => {
                        let copied = self.pane_blocks.get(&pane_id).and_then(|e| {
                            e.find_block(block_id)
                                .map(|b| b.plain_output())
                                .or_else(|| {
                                    e.active_block
                                        .as_ref()
                                        .filter(|a| a.id == block_id)
                                        .map(|a| a.command.clone())
                                })
                        });
                        if let Some(txt) = copied {
                            cx.write_to_clipboard(ClipboardItem::new_string(txt));
                            self.show_toast("已复制选中块内容", cx);
                        }
                        return true;
                    }
                    "r" => {
                        self.rerun_block_command(pane_id, Some(block_id), cx);
                        return true;
                    }
                    "i" => {
                        let blk = self
                            .pane_blocks
                            .get(&pane_id)
                            .and_then(|e| e.find_block(block_id).cloned());
                        if let Some(b) = blk {
                            self.ask_ai_about_block(pane_id, &b, cx);
                        }
                        return true;
                    }
                    "f" | "/" => {
                        if let Some(entry) = self.pane_blocks.get_mut(&pane_id)
                            && entry.find_block(block_id).is_some()
                        {
                            entry.toggle_filter_open(block_id);
                            cx.notify();
                            return true;
                        }
                    }
                    "e" => {
                        if let Some(entry) = self.pane_blocks.get_mut(&pane_id)
                            && entry.find_block(block_id).is_some()
                        {
                            entry.toggle_errors_only(block_id);
                            cx.notify();
                            return true;
                        }
                    }
                    "delete" | "backspace" => {
                        let is_completed = self
                            .pane_blocks
                            .get(&pane_id)
                            .is_some_and(|e| e.find_block(block_id).is_some());
                        if is_completed {
                            self.delete_pane_block(pane_id, block_id, cx);
                            return true;
                        }
                    }
                    _ => {}
                }
            }
            // Any other input immediately returns focus to the native PTY prompt without swallowing keys.
            if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
                entry.clear_selection();
                entry.pinned_to_bottom = true;
                entry.scroll_handle.scroll_to_bottom();
            }
        }

        false
    }

}

impl Focusable for WmuxApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl WmuxApp {
    pub(crate) fn active_ime_preedit(&self) -> Option<&str> {
        if self.palette.open {
            self.palette.ime_preedit.as_deref()
        } else if let Some(modal) = &self.ai.settings_modal {
            modal.ime_preedit.as_deref()
        } else if self.dialogs.is_open() {
            self.dialogs.ime_preedit()
        } else if self.search.open && self.search.input_focused {
            self.search.ime_preedit.as_deref()
        } else if self.ai.sidebar_open && self.ai.input_focused {
            self.ai.ime_preedit.as_deref()
        } else if let Some((_, _, pane_id)) = self.active_tab_and_pane()
            && self.is_warp_input_ime_target(pane_id)
            && let Some(entry) = self.pane_blocks.get(&pane_id)
        {
            entry.warp_input.ime_preedit()
        } else {
            self.ime_preedit.as_deref()
        }
    }

    pub(crate) fn find_pane_under_point(&self, pos: Point<Pixels>) -> Option<(PaneId, (usize, usize))> {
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
        if self.palette.open {
            self.palette.ime_preedit = None;
        } else if let Some(modal) = &mut self.ai.settings_modal {
            modal.ime_preedit = None;
        } else if self.dialogs.is_open() {
            self.dialogs.set_ime_preedit(None);
        } else if self.search.open && self.search.input_focused {
            self.search.ime_preedit = None;
        } else if self.ai.sidebar_open && self.ai.input_focused {
            self.ai.ime_preedit = None;
        } else {
            if let Some((_, _, pane_id)) = self.active_tab_and_pane()
                && self.is_warp_input_ime_target(pane_id)
                && let Some(entry) = self.pane_blocks.get_mut(&pane_id)
            {
                entry.warp_input.set_ime_preedit(None);
            }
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
        if self.mission_control.open {
            return;
        }
        if self.palette.open {
            self.palette.commit_text(text);
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if let Some(modal) = &mut self.ai.settings_modal {
            modal.commit_text(text);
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
        if !text.is_empty() && self.search.open && self.search.input_focused {
            if self.search.commit_text(text) {
                self.dispatch_pane_search();
            }
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if !text.is_empty() && self.ai.sidebar_open && self.ai.input_focused {
            self.ai.commit_input_text(text);
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if let Some((_, _, pane_id)) = self.active_tab_and_pane() {
            if self.pane_view_mode(pane_id) == wmux_protocol::model::PaneViewMode::Blocks
                && let Some(entry) = self.pane_blocks.get_mut(&pane_id)
            {
                if let Some(block_id) = entry.filter_open {
                    if !text.is_empty() {
                        entry.push_filter_query(block_id, text);
                    }
                    cx.notify();
                    return;
                }
                if entry.selected_block.is_some() && !text.is_empty() {
                    entry.clear_selection();
                    entry.pinned_to_bottom = true;
                    entry.scroll_handle.scroll_to_bottom();
                }
            }
            if self.is_warp_input_active(pane_id) {
                if let Some(entry) = self.pane_blocks.get_mut(&pane_id) {
                    entry.warp_input.commit_text(text);
                }
                if !text.is_empty() {
                    self.refresh_warp_special_completions(pane_id);
                    self.schedule_ghost_command_suggestion(pane_id, false, cx);
                    self.selection = None;
                    self.reset_cursor_blink();
                }
                cx.notify();
                return;
            }
            if !text.is_empty() {
                self.selection = None;
                self.reset_cursor_blink();
                self.send_terminal_input_bytes(pane_id, text.as_bytes().to_vec());
            }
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
        if self.palette.open {
            self.palette.ime_preedit = next_preedit;
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if let Some(modal) = &mut self.ai.settings_modal {
            modal.ime_preedit = next_preedit;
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
        if self.search.open && self.search.input_focused {
            self.search.ime_preedit = next_preedit;
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if self.ai.sidebar_open && self.ai.input_focused {
            self.ai.ime_preedit = next_preedit;
            self.reset_cursor_blink();
            cx.notify();
            return;
        }
        if let Some((_, _, pane_id)) = self.active_tab_and_pane()
            && self.is_warp_input_ime_target(pane_id)
            && let Some(entry) = self.pane_blocks.get_mut(&pane_id)
        {
            entry.warp_input.set_ime_preedit(next_preedit);
            self.ime_preedit = None;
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
        if self.is_warp_input_ime_target(pane_id)
            && let Some(caret_rect) = self
                .pane_blocks
                .get(&pane_id)
                .and_then(|e| e.warp_input.caret_bounds())
        {
            return Some(caret_rect);
        }
        let metrics = self.metrics.borrow().get(&pane_id).copied()?;
        let screen_opt = self.screens.get(&pane_id);
        let cursor = screen_opt
            .map(|s| s.cursor)
            .unwrap_or(wmux_protocol::model::CursorSnapshot {
                col: 0,
                row: 0,
                visible: true,
            });
        let slice_start = if self.pane_view_mode(pane_id) == wmux_protocol::model::PaneViewMode::Blocks
            && !screen_opt.is_some_and(|s| s.alt_screen)
            && !self
                .pane_blocks
                .get(&pane_id)
                .is_some_and(|b| b.running_fullscreen)
        {
            let is_running = self
                .pane_blocks
                .get(&pane_id)
                .is_some_and(|b| b.active_block.is_some());
            crate::ui::block_view::compute_live_slice(screen_opt.map(|s| s.as_ref()), is_running).0
                as u16
        } else {
            0
        };
        let vis_row = cursor.row.saturating_sub(slice_start);
        Some(Bounds::new(
            Point::new(
                metrics.origin.x + metrics.cell_width * cursor.col as f32,
                metrics.origin.y + metrics.line_height * vis_row as f32,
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

