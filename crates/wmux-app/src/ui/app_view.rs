use crate::config::{AppAction, AppConfig, KeyOutcome, KeymapRouter};
use crate::ui::bridge::{DaemonBridge, DaemonUpdate};
use crate::ui::guide_modal::render_guide_modal;
use crate::ui::key_encoding::{encode_keystroke_to_pty, to_config_keystroke};
use crate::ui::terminal_element::{GridSelection, TerminalCanvas, TerminalMetrics};
use crate::ui::theme::Theme;
use crate::ui::win32_window;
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
use std::rc::Rc;
use std::sync::Arc;
use wmux_protocol::ipc::{ClientRequest, DaemonStateSnapshot};
use wmux_protocol::layout::{SplitAxis, SplitBranch, SplitNode};
use wmux_protocol::model::{
    PaneId, PaneInfo, PaneLifecycle, ShellProfile, TabId, TerminalScreen, WorkspaceId,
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

pub struct WmuxApp {
    config: AppConfig,
    keymap: KeymapRouter,
    bridge: DaemonBridge,
    focus_handle: FocusHandle,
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
    ime_preedit: Option<String>,
    active_drag: Option<ActiveSplitDrag>,
    connection_error: Option<String>,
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

        cx.observe_window_activation(window, |this, window, _| {
            this.notify_window_focus(window.is_window_active());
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

        let show_guide = focus_pane.is_none() && config.show_guide_on_startup;

        Self {
            config,
            keymap,
            bridge,
            focus_handle,
            state: DaemonStateSnapshot {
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
            ime_preedit: None,
            active_drag: None,
            connection_error: None,
        }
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

    pub fn notify_window_focus(&self, focused: bool) {
        self.bridge.send(ClientRequest::SetWindowFocus { focused });
    }

    fn apply_daemon_update(&mut self, update: DaemonUpdate, cx: &mut Context<Self>) {
        match update {
            DaemonUpdate::Connected { state, shells } => {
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
                self.bridge.send(ClientRequest::FocusPane { pane_id });
            }
            DaemonUpdate::Disconnected(msg) => {
                self.connection_error = Some(msg);
            }
        }
        cx.notify();
    }

    fn active_workspace(&self) -> Option<&WorkspaceInfo> {
        let id = self.state.active_workspace?;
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
                if let Some(ws) = self.active_workspace() {
                    self.bridge.send(ClientRequest::CreateTab {
                        workspace_id: ws.id,
                        title: None,
                        cwd: None,
                        shell_profile_id: self.current_shell_profile_id(),
                    });
                }
            }
            AppAction::NewWorkspace => {
                self.bridge.send(ClientRequest::CreateWorkspace {
                    name: None,
                    cwd: self.config.default_cwd.clone(),
                    shell_profile_id: self.current_shell_profile_id(),
                });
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
            AppAction::FocusDirection(direction) => {
                if let Some((_, tab_id, _)) = self.active_tab_and_pane() {
                    self.bridge
                        .send(ClientRequest::FocusDirection { tab_id, direction });
                }
            }
            AppAction::SelectWorkspace(idx) => {
                if let Some(ws) = self.state.workspaces.get(idx) {
                    self.bridge.send(ClientRequest::FocusWorkspace {
                        workspace_id: ws.id,
                    });
                }
            }
            AppAction::Copy => {
                if let Some(text) = self.extract_selected_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.selection = None;
                    cx.notify();
                }
            }
            AppAction::Paste => {
                self.paste_from_clipboard(cx);
            }
        }
    }

    fn paste_from_clipboard(&self, cx: &mut Context<Self>) {
        let Some((_, _, pane_id)) = self.active_tab_and_pane() else {
            return;
        };
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let Some(text) = item.text() else {
            return;
        };
        let bracketed = self
            .screens
            .get(&pane_id)
            .is_some_and(|s| s.bracketed_paste);
        let mut payload = Vec::new();
        if bracketed {
            payload.extend_from_slice(b"\x1b[200~");
        }
        payload.extend_from_slice(text.replace("\r\n", "\r").as_bytes());
        if bracketed {
            payload.extend_from_slice(b"\x1b[201~");
        }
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
                if let Some((_, _, pane_id)) = self.active_tab_and_pane()
                    && let Some(bytes) = encode_keystroke_to_pty(&event.keystroke)
                {
                    self.selection = None;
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
        let active_tab_id = active_ws.map(|w| w.active_tab);
        let active_ws_id = active_ws.map(|w| w.id);
        let is_zoomed = active_ws
            .and_then(|w| w.tabs.iter().find(|t| t.id == w.active_tab))
            .is_some_and(|t| t.layout.zoomed_pane.is_some());

        let tabs: Vec<(TabId, String, bool)> = active_ws
            .map(|w| {
                w.tabs
                    .iter()
                    .map(|t| (t.id, t.title.clone(), Some(t.id) == active_tab_id))
                    .collect()
            })
            .unwrap_or_default();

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
                    .children(tabs.into_iter().map(|(tab_id, title, is_active)| {
                        let ws_id = active_ws_id;
                        div()
                            .id(SharedString::from(format!("tab-{tab_id}")))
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
                            .border_1()
                            .border_color(if is_active {
                                Theme::border_subtle()
                            } else {
                                Theme::bg_titlebar()
                            })
                            .text_xs()
                            .text_color(if is_active {
                                Theme::text_primary()
                            } else {
                                Theme::text_secondary()
                            })
                            .child(title)
                            .on_click(cx.listener(move |this, _, _, _| {
                                if let Some(workspace_id) = ws_id {
                                    this.bridge.send(ClientRequest::FocusTab {
                                        workspace_id,
                                        tab_id,
                                    });
                                }
                            }))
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
                    }))
                    .child(
                        div()
                            .id("btn-new-tab")
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(Theme::text_secondary())
                            .hover(|s| s.bg(Theme::bg_card_hover()).text_color(Theme::text_primary()))
                            .child("+ Tab")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.perform_action(AppAction::NewTab, cx);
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
                                    .on_click(|_, window, cx| {
                                        // Close GUI window cleanly via async WM_CLOSE (0 GPU/GUI
                                        // memory); wmuxd stays alive in the background.
                                        if !win32_window::close_window(window) {
                                            window.remove_window();
                                            cx.quit();
                                        }
                                        cx.stop_propagation();
                                    }),
                            ),
                    ),
            )
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_ws_id = self.state.active_workspace;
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
                    .children(self.state.workspaces.iter().enumerate().map(|(idx, ws)| {
                        let ws_id = ws.id;
                        let is_active = Some(ws_id) == active_ws_id;
                        let short_cwd = ws
                            .cwd
                            .as_deref()
                            .and_then(|p| std::path::Path::new(p).file_name())
                            .and_then(|s| s.to_str())
                            .unwrap_or("~")
                            .to_string();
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

        let canvas = TerminalCanvas::new(
            pane_id,
            screen,
            SharedString::from(self.config.font_family.clone()),
            px(self.config.font_size),
            self.config.line_height,
            is_active,
            self.selection,
            if is_active {
                self.ime_preedit.clone()
            } else {
                None
            },
            self.focus_handle.clone(),
            cx.entity(),
            on_metrics,
        );

        div()
            .id(SharedString::from(format!("pane-{pane_id}")))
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
                    .h(px(24.0))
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
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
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
                                        .text_color(Theme::status_waiting())
                                        .child(format!("[{tag}]")),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!("pane-zoom-{pane_id}")))
                                    .cursor_pointer()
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
                    .flex_1()
                    .size_full()
                    .overflow_hidden()
                    .cursor(CursorStyle::IBeam)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus_handle);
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
                        cx.listener(move |this, _, window, cx| {
                            window.focus(&this.focus_handle);
                            this.bridge.send(ClientRequest::FocusPane { pane_id });
                            this.paste_from_clipboard(cx);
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
                    .child(canvas),
            )
    }
}

impl Focusable for WmuxApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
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
        self.ime_preedit.clone()
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let len = self
            .ime_preedit
            .as_deref()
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
        self.ime_preedit.as_deref().and_then(|s| {
            let len = s.encode_utf16().count();
            if len > 0 { Some(0..len) } else { None }
        })
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.ime_preedit = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ime_preedit = None;
        if self.show_guide {
            cx.notify();
            return;
        }
        if !text.is_empty()
            && let Some((_, _, pane_id)) = self.active_tab_and_pane()
        {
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
        if self.show_guide {
            self.ime_preedit = None;
            cx.notify();
            return;
        }
        self.ime_preedit = if new_text.is_empty() {
            None
        } else {
            Some(new_text.to_string())
        };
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

        div()
            .id("wmux-root")
            .size_full()
            .bg(Theme::bg_canvas())
            .text_color(Theme::text_primary())
            .flex()
            .flex_col()
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if let Some(drag) = &this.active_drag {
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
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    this.active_drag = None;
                    this.selecting_pane = None;
                    if let Some(sel) = this.selection
                        && sel.start == sel.end
                    {
                        this.selection = None;
                    }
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
                    .child(div().flex_1().size_full().overflow_hidden().child(main_viewport))
                    .when(self.show_guide, |el| {
                        el.child(render_guide_modal(&self.config, cx))
                    }),
            )
    }
}
