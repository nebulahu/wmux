use crate::config::{AppAction, KeyOutcome};
use crate::ui::ai_panel::{AiDialogKeyOutcome, AiSidebarKeyOutcome};
use crate::ui::app_view::WmuxApp;
use crate::ui::code_editor::EditorKeyOutcome;
use crate::ui::command_palette::PaletteKeyOutcome;
use crate::ui::key_encoding::{encode_keystroke_to_pty, encode_paste_payload, to_config_keystroke};
use crate::ui::mission_control::MissionControlKeyOutcome;
use crate::ui::search_bar::SearchKeyOutcome;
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
                    self.explorer_menu_installed =
                        wmux_cli::context_menu::is_context_menu_installed();
                    self.user_path_installed = wmux_cli::user_path::is_user_path_installed(None);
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

        if self.editor.is_some() {
            if event.keystroke.modifiers.control && !event.keystroke.modifiers.alt {
                if event.keystroke.key.eq_ignore_ascii_case("c") {
                    if let Some(ed) = &mut self.editor
                        && let Some(text) = ed.copy_selection()
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                if event.keystroke.key.eq_ignore_ascii_case("x") {
                    if let Some(ed) = &mut self.editor
                        && let Some(text) = ed.cut_selection()
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        self.reset_cursor_blink();
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                if event.keystroke.key.eq_ignore_ascii_case("v") {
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
                    self.send_terminal_input_bytes(pane_id, bytes);
                    cx.stop_propagation();
                }
            }
        }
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
        } else if let Some(ed) = &self.editor {
            ed.ime_preedit()
        } else if self.dialogs.is_open() {
            self.dialogs.ime_preedit()
        } else if self.search.open && self.search.input_focused {
            self.search.ime_preedit.as_deref()
        } else if self.ai.sidebar_open && self.ai.input_focused {
            self.ai.ime_preedit.as_deref()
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
        } else if let Some(ed) = &mut self.editor {
            ed.set_ime_preedit(None);
        } else if self.dialogs.is_open() {
            self.dialogs.set_ime_preedit(None);
        } else if self.search.open && self.search.input_focused {
            self.search.ime_preedit = None;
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
        if !text.is_empty()
            && let Some((_, _, pane_id)) = self.active_tab_and_pane()
        {
            self.selection = None;
            self.reset_cursor_blink();
            self.send_terminal_input_bytes(pane_id, text.as_bytes().to_vec());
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

