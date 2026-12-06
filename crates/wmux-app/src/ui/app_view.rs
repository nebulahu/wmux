use crate::config::{AppAction, AppConfig, KeymapRouter};
use crate::ui::ai_panel::{
    AiAssistantController, render_ai_settings_modal, render_ai_sidebar,
};
use crate::ui::bridge::{
    DaemonBridge, DaemonUpdate, last_connected_daemon_pid, shutdown_background_daemon_once,
};
use crate::ui::code_editor::{CodeEditorState, render_code_editor_modal};
use crate::ui::command_palette::{
    CommandPaletteState, PaletteCommand, PaletteEntry, render_command_palette_modal,
};
use crate::ui::guide_modal::render_guide_modal;
use crate::ui::mission_control::{
    MissionControlEntry, MissionControlState, collect_mission_control_entries,
    count_attention_panes, render_mission_control_modal,
};
use crate::ui::search_bar::PaneSearchState;
use crate::ui::terminal_element::{
    CursorBlinkState, GridSelection, TerminalMetrics, resolve_terminal_font_family,
};
use crate::ui::terminal_links::{DetectedUrl, find_url_at_cell};
use crate::ui::theme::{Theme, ThemeId};
use crate::ui::win32_window;
use crate::ui::workspace_dialogs::{
    DialogCommand, NewWorkspaceField, WorkspaceDialogController, render_workspace_dialog,
    resolve_default_new_workspace_cwd,
};
use crate::update_check::{
    ReleaseUpdateInfo, check_latest_github_release, perform_self_update, relaunch_updated_gui,
};
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, ClipboardItem, Context, FocusHandle, InteractiveElement, IntoElement, MouseButton,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, SharedString, Styled,
    Window, div, px,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::oneshot;
use wmux_cli::client::DaemonClient;
use wmux_cli::project_config::{
    LoadedProjectConfig, PROJECT_CONFIG_FILENAME, TrustedProjectsStore, execute_project_plan,
};
use wmux_cli::worktree::{
    create_git_worktree, inspect_linked_worktree, remove_git_worktree_with_retry,
};
use wmux_protocol::ipc::{ClientKind, ClientRequest, DaemonStateSnapshot, ServerResponse};
use wmux_protocol::layout::{SplitAxis, SplitBranch};
use wmux_protocol::model::{
    AgentStatus, PaneId, PaneInfo, ShellProfile, TabId, TerminalScreen, TopTabInfo, WorkspaceId,
    WorkspaceInfo,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReorderDragKind {
    TopTab {
        tab_id: TabId,
        origin_idx: usize,
    },
    Workspace {
        top_tab_id: Option<TabId>,
        workspace_id: WorkspaceId,
        origin_idx: usize,
    },
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ActiveReorderDrag {
    pub(crate) kind: ReorderDragKind,
    pub(crate) start_pos: Point<Pixels>,
    pub(crate) dragging: bool,
    pub(crate) hover_idx: usize,
}

fn read_config_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    Some((modified, meta.len()))
}

pub(crate) struct ActiveSplitDrag {
    pub(crate) tab_id: TabId,
    pub(crate) path: Vec<SplitBranch>,
    pub(crate) axis: SplitAxis,
    pub(crate) start_mouse: Point<Pixels>,
    pub(crate) start_ratio: f32,
    pub(crate) container_span: f32,
}

#[derive(Debug, Clone)]
pub(crate) struct PaneContextMenu {
    pub(crate) pane_id: PaneId,
    pub(crate) position: Point<Pixels>,
    pub(crate) url: Option<String>,
}

pub struct WmuxApp {
    pub(crate) config: AppConfig,
    pub(crate) available_fonts: Vec<String>,
    pub(crate) resolved_font_family: SharedString,
    pub(crate) last_config_stamp: Option<(SystemTime, u64)>,
    pub(crate) pending_config_stamp: Option<(SystemTime, u64, u64)>,
    pub(crate) config_error_banner: Option<String>,
    pub(crate) config_poll_ticks: u8,
    pub(crate) keymap: KeymapRouter,
    pub(crate) bridge: DaemonBridge,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) state: DaemonStateSnapshot,
    pub(crate) shells: Vec<ShellProfile>,
    pub(crate) selected_shell_idx: usize,
    pub(crate) screens: HashMap<PaneId, Arc<TerminalScreen>>,
    pub(crate) metrics: Rc<RefCell<HashMap<PaneId, TerminalMetrics>>>,
    pub(crate) last_sent_sizes: Rc<RefCell<HashMap<PaneId, (u16, u16)>>>,
    pub(crate) sidebar_visible: bool,
    pub(crate) show_guide: bool,
    pub(crate) selection: Option<GridSelection>,
    pub(crate) selecting_pane: Option<PaneId>,
    pub(crate) had_selection_before_click: bool,
    pub(crate) hovered_link: Option<(PaneId, DetectedUrl)>,
    pub(crate) context_menu: Option<PaneContextMenu>,
    pub(crate) toast_banner: Option<(String, u64)>,
    pub(crate) explorer_menu_installed: bool,
    pub(crate) user_path_installed: bool,
    pub(crate) user_path_busy: bool,
    pub(crate) available_update: Option<ReleaseUpdateInfo>,
    pub(crate) update_check_in_flight: bool,
    pub(crate) update_installing: bool,
    pub(crate) ime_preedit: Option<String>,
    pub(crate) active_drag: Option<ActiveSplitDrag>,
    pub(crate) reorder_drag: Option<ActiveReorderDrag>,
    pub(crate) suppress_next_reorder_click: bool,
    pub(crate) broadcast_panes: HashSet<PaneId>,
    pub(crate) connection_error: Option<String>,
    pub(crate) started_at: Instant,
    pub(crate) cursor_blink: CursorBlinkState,
    pub(crate) dialogs: WorkspaceDialogController,
    pub(crate) editor: Option<CodeEditorState>,
    pub(crate) search: PaneSearchState,
    pub(crate) palette: CommandPaletteState,
    pub(crate) mission_control: MissionControlState,
    pub(crate) pane_status_since: HashMap<PaneId, (AgentStatus, Instant)>,
    pub(crate) active_project_config_cache: (Option<String>, bool),
    pub ai: AiAssistantController,
    pub(crate) ai_split_waiters: Vec<oneshot::Sender<PaneInfo>>,
    pub(crate) ai_capture_waiters: Vec<(PaneId, oneshot::Sender<String>)>,
    pub(crate) ai_cmd_finish_waiters: Vec<(PaneId, oneshot::Sender<Option<i32>>)>,
}

impl WmuxApp {
    pub fn new(
        config: AppConfig,
        focus_pane: Option<PaneId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let keymap = KeymapRouter::new(&config);
        Theme::set_active(ThemeId::parse(&config.theme));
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
                    app.config_poll_ticks = app.config_poll_ticks.wrapping_add(1);
                    if app.config_poll_ticks.is_multiple_of(2)
                        && app.poll_config_hot_reload(now, cx)
                    {
                        dirty = true;
                    }
                    if app.mission_control.open && app.config_poll_ticks.is_multiple_of(8) {
                        app.refresh_mission_control_if_open();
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
        let last_config_stamp = read_config_stamp(&AppConfig::config_path());

        let explorer_menu_installed = wmux_cli::context_menu::is_context_menu_installed();
        let user_path_installed = wmux_cli::user_path::is_user_path_installed(None);
        let initial_ai_width = config.ai.sidebar_width;
        let should_check_updates = config.check_for_updates;

        if should_check_updates {
            let (tx, rx) = oneshot::channel();
            std::thread::Builder::new()
                .name("wmux-update-check".to_string())
                .spawn(move || {
                    let res = check_latest_github_release(env!("CARGO_PKG_VERSION")).ok().flatten();
                    let _ = tx.send(res);
                })
                .ok();
            cx.spawn(async move |this, cx| {
                if let Ok(Some(info)) = rx.await {
                    let _ = this.update(cx, |app, cx| {
                        app.available_update = Some(info);
                        cx.notify();
                    });
                }
            })
            .detach();
        }

        Self {
            config,
            available_fonts,
            resolved_font_family,
            last_config_stamp,
            pending_config_stamp: None,
            config_error_banner: None,
            config_poll_ticks: 0,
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
            user_path_installed,
            user_path_busy: false,
            available_update: None,
            update_check_in_flight: false,
            update_installing: false,
            ime_preedit: None,
            active_drag: None,
            reorder_drag: None,
            suppress_next_reorder_click: false,
            broadcast_panes: HashSet::new(),
            connection_error: None,
            started_at: Instant::now(),
            cursor_blink: CursorBlinkState::new(0, 530),
            dialogs: WorkspaceDialogController::default(),
            editor: None,
            search: PaneSearchState::default(),
            palette: CommandPaletteState::default(),
            mission_control: MissionControlState::default(),
            pane_status_since: HashMap::new(),
            active_project_config_cache: (None, false),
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

    pub fn editor_undo(&mut self, cx: &mut Context<Self>) {
        if let Some(ed) = &mut self.editor
            && ed.undo()
        {
            self.reset_cursor_blink();
            cx.notify();
        }
    }

    pub fn editor_redo(&mut self, cx: &mut Context<Self>) {
        if let Some(ed) = &mut self.editor
            && ed.redo()
        {
            self.reset_cursor_blink();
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

    pub fn editor_mouse_down_line(
        &mut self,
        line_idx: usize,
        window_x: f32,
        shift: bool,
        click_count: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(ed) = &mut self.editor {
            let col = ed.col_from_window_x(line_idx, window_x);
            ed.click_at(line_idx, col, shift, click_count);
            self.reset_cursor_blink();
            cx.notify();
        }
    }

    pub fn editor_mouse_down_point(
        &mut self,
        window_x: f32,
        window_y: f32,
        shift: bool,
        click_count: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(ed) = &mut self.editor {
            let (line, col, _) = ed.pos_from_window_point(window_x, window_y);
            ed.click_at(line, col, shift, click_count);
            self.reset_cursor_blink();
            cx.notify();
        }
    }

    pub fn editor_mouse_drag_point(
        &mut self,
        window_x: f32,
        window_y: f32,
        cx: &mut Context<Self>,
    ) {
        if let Some(ed) = &mut self.editor
            && ed.is_dragging()
        {
            ed.drag_at_window_point(window_x, window_y);
            cx.notify();
        }
    }

    pub fn editor_mouse_up(&mut self, cx: &mut Context<Self>) {
        if let Some(ed) = &mut self.editor
            && ed.is_dragging()
        {
            ed.end_drag();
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
            self.dispatch_dialog_command(cmd, cx);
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

    pub(crate) fn open_new_workspace_dialog(&mut self, cx: &mut Context<Self>) {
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

    pub(crate) fn open_rename_workspace(&mut self, workspace_id: WorkspaceId, name: String, cx: &mut Context<Self>) {
        self.ime_preedit = None;
        self.dialogs.open_rename_workspace(workspace_id, name);
        cx.notify();
    }

    pub(crate) fn open_rename_tab(&mut self, tab_id: TabId, title: String, cx: &mut Context<Self>) {
        self.ime_preedit = None;
        self.dialogs.open_rename_tab(tab_id, title);
        cx.notify();
    }

    pub(crate) fn open_new_worktree_workspace_dialog(&mut self, cx: &mut Context<Self>) {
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
        self.dialogs.open_new_worktree_workspace(default_cwd);
        cx.notify();
    }

    pub fn request_close_workspace(&mut self, workspace_id: WorkspaceId, cx: &mut Context<Self>) {
        if self.dialogs.is_open() {
            return;
        }
        let ws_opt = self
            .state
            .workspaces
            .iter()
            .find(|w| w.id == workspace_id)
            .map(|w| (w.name.clone(), w.cwd.clone()));
        let Some((ws_name, Some(cwd))) = ws_opt else {
            self.bridge
                .send(ClientRequest::CloseWorkspace { workspace_id });
            return;
        };
        let (tx, rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("wmux-wt-inspect".to_string())
            .spawn(move || {
                let st = inspect_linked_worktree(Path::new(&cwd));
                let _ = tx.send(st);
            })
            .ok();
        cx.spawn(async move |this, cx| {
            let linked = rx.await.ok().flatten();
            let _ = this.update(cx, |app, cx| {
                if !app.state.workspaces.iter().any(|w| w.id == workspace_id) {
                    return;
                }
                match linked {
                    Some(status) => {
                        if app.dialogs.is_open() {
                            return;
                        }
                        app.ime_preedit = None;
                        app.dialogs
                            .open_close_worktree_prompt(workspace_id, ws_name, status);
                        cx.notify();
                    }
                    None => {
                        app.bridge
                            .send(ClientRequest::CloseWorkspace { workspace_id });
                    }
                }
            });
        })
        .detach();
    }

    pub fn trigger_project_orchestration(
        &mut self,
        dir_override: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let target_dir = dir_override
            .or_else(|| self.active_workspace().and_then(|w| w.cwd.clone()))
            .or_else(|| self.config.default_cwd.clone());
        let Some(dir_str) = target_dir else {
            self.show_toast("⚠ 当前工作区无有效目录", cx);
            return;
        };
        match LoadedProjectConfig::load_from_dir(Path::new(&dir_str)) {
            Ok(Some(plan)) => {
                if !plan.has_startup_commands() {
                    self.launch_project_plan_async(plan, false, cx);
                } else {
                    match TrustedProjectsStore::load_default() {
                        Ok(store) => {
                            if store.is_trusted(&plan.project_root, &plan.sha256_hex) {
                                self.launch_project_plan_async(plan, true, cx);
                            } else {
                                self.ime_preedit = None;
                                self.dialogs.open_project_trust_prompt(plan);
                                cx.notify();
                            }
                        }
                        Err(err) => {
                            self.show_toast(
                                format!("⚠ 读取信任列表失败（已阻止自动执行）: {err:#}"),
                                cx,
                            );
                        }
                    }
                }
            }
            Ok(None) => {
                self.show_toast(format!("当前目录下未找到 {PROJECT_CONFIG_FILENAME}"), cx);
            }
            Err(err) => {
                self.show_toast(format!("解析 .wmux.toml 失败: {err:#}"), cx);
            }
        }
    }

    fn launch_project_plan_async(
        &mut self,
        plan: LoadedProjectConfig,
        run_commands: bool,
        cx: &mut Context<Self>,
    ) {
        let default_shell = self.current_shell_profile_id();
        let ws_name = plan.workspace_name.clone();
        self.show_toast(format!("⚡ 正在编排项目 `{ws_name}`..."), cx);
        let (tx, rx) = oneshot::channel::<anyhow::Result<(usize, usize)>>();
        std::thread::Builder::new()
            .name("wmux-project-up".to_string())
            .spawn(move || {
                let res = (|| -> anyhow::Result<(usize, usize)> {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    rt.block_on(async move {
                        let client =
                            DaemonClient::connect_existing(None, ClientKind::Cli, false).await?;
                        let rep =
                            execute_project_plan(&client, &plan, run_commands, default_shell)
                                .await?;
                        Ok((rep.pane_ids.len(), rep.commands_executed))
                    })
                })();
                let _ = tx.send(res);
            })
            .ok();
        cx.spawn(async move |this, cx| {
            let outcome = rx.await.unwrap_or_else(|_| Err(anyhow::anyhow!("编排线程中断")));
            let _ = this.update(cx, |app, cx| match outcome {
                Ok((panes, cmds)) => {
                    app.show_toast(
                        format!("✓ 已编排 `{ws_name}`（{panes} 分屏，执行 {cmds} 条启动命令）"),
                        cx,
                    );
                }
                Err(err) => {
                    app.show_toast(format!("编排失败: {err:#}"), cx);
                }
            });
        })
        .detach();
    }

    pub fn active_workspace_has_project_config(&self) -> bool {
        self.active_project_config_cache.1
    }

    fn refresh_active_project_config_probe(&mut self, cx: &mut Context<Self>) {
        let current_cwd = self.active_workspace().and_then(|w| w.cwd.clone());
        if current_cwd == self.active_project_config_cache.0 {
            return;
        }
        self.active_project_config_cache = (current_cwd.clone(), false);
        let Some(cwd_str) = current_cwd else {
            return;
        };
        let probe_cwd = cwd_str.clone();
        let (tx, rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("wmux-proj-probe".to_string())
            .spawn(move || {
                let exists = Path::new(&probe_cwd).join(PROJECT_CONFIG_FILENAME).is_file();
                let _ = tx.send(exists);
            })
            .ok();
        cx.spawn(async move |this, cx| {
            let exists = rx.await.unwrap_or(false);
            let _ = this.update(cx, |app, cx| {
                if app.active_project_config_cache.0.as_deref() == Some(cwd_str.as_str())
                    && app.active_project_config_cache.1 != exists
                {
                    app.active_project_config_cache.1 = exists;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn refresh_mission_control_if_open(&mut self) {
        if !self.mission_control.open {
            return;
        }
        let entries = collect_mission_control_entries(
            &self.state,
            &self.screens,
            &self.ai.sessions,
            &self.pane_status_since,
            Instant::now(),
            self.mission_control.show_all,
        );
        self.mission_control.refresh_entries(entries);
    }

    fn request_mission_control_background_screens(&self) {
        let active_tab_id = self.active_tab_and_pane().map(|(_, tid, _)| tid);
        for entry in &self.mission_control.entries {
            let pane_tab = self
                .state
                .panes
                .iter()
                .find(|p| p.id == entry.pane_id)
                .map(|p| p.tab_id);
            if pane_tab != active_tab_id {
                self.bridge.send(ClientRequest::GetScreen {
                    pane_id: entry.pane_id,
                });
            }
        }
    }

    pub fn toggle_mission_control(&mut self, cx: &mut Context<Self>) {
        if self.mission_control.open {
            self.mission_control.close();
            cx.notify();
            return;
        }
        self.palette.close();
        self.context_menu = None;
        self.ime_preedit = None;
        let show_all = false;
        let entries = collect_mission_control_entries(
            &self.state,
            &self.screens,
            &self.ai.sessions,
            &self.pane_status_since,
            Instant::now(),
            show_all,
        );
        self.mission_control.open_with(entries, show_all);
        self.request_mission_control_background_screens();
        cx.notify();
    }

    pub fn close_mission_control(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mission_control.close();
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn toggle_mission_control_filter(&mut self, cx: &mut Context<Self>) {
        let next_all = !self.mission_control.show_all;
        let entries = collect_mission_control_entries(
            &self.state,
            &self.screens,
            &self.ai.sessions,
            &self.pane_status_since,
            Instant::now(),
            next_all,
        );
        self.mission_control.open_with(entries, next_all);
        self.request_mission_control_background_screens();
        cx.notify();
    }

    pub fn jump_to_mission_control_entry(
        &mut self,
        entry: MissionControlEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mission_control.close();
        // Daemon's FocusPane atomically switches TopTab, Workspace, Tab, wakes dormant
        // workspaces, unzooms if another pane was zoomed, and clears unread ONLY on this pane.
        self.bridge.send(ClientRequest::FocusPane {
            pane_id: entry.pane_id,
        });
        if entry.pending_ai_approval {
            self.ai.open_and_focus();
        }
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub(crate) fn dispatch_dialog_command(&mut self, cmd: DialogCommand, cx: &mut Context<Self>) {
        match cmd {
            DialogCommand::RenameWorkspace { workspace_id, name } => {
                self.bridge
                    .send(ClientRequest::RenameWorkspace { workspace_id, name });
            }
            DialogCommand::RenameTab { tab_id, title } => {
                self.bridge.send(ClientRequest::RenameTab { tab_id, title });
            }
            DialogCommand::CreateWorkspace {
                name,
                cwd,
                worktree_branch: Some(branch),
            } => {
                let repo_dir = cwd.unwrap_or_else(|| {
                    dirs::home_dir()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| ".".to_string())
                });
                let shell_id = self.current_shell_profile_id();
                self.show_toast(format!("🌿 正在创建 Git Worktree `{branch}`..."), cx);
                let (tx, rx) = oneshot::channel();
                std::thread::Builder::new()
                    .name("wmux-wt-create".to_string())
                    .spawn(move || {
                        let res = create_git_worktree(Path::new(&repo_dir), &branch, None);
                        let _ = tx.send(res);
                    })
                    .ok();
                cx.spawn(async move |this, cx| {
                    let res = rx
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Worktree 创建线程中断")));
                    let _ = this.update(cx, |app, cx| match res {
                        Ok(created) => {
                            let ws_name = name.unwrap_or_else(|| format!("wt:{}", created.branch));
                            app.bridge.send(ClientRequest::CreateWorkspace {
                                name: Some(ws_name),
                                cwd: Some(created.worktree_path.to_string_lossy().into_owned()),
                                shell_profile_id: shell_id,
                            });
                            app.show_toast(
                                format!("✓ 已创建 Git Worktree 分支 `{}`", created.branch),
                                cx,
                            );
                        }
                        Err(err) => {
                            app.show_toast(format!("创建 Worktree 失败: {err:#}"), cx);
                        }
                    });
                })
                .detach();
            }
            DialogCommand::CreateWorkspace {
                name,
                cwd,
                worktree_branch: None,
            } => {
                self.bridge.send(ClientRequest::CreateWorkspace {
                    name,
                    cwd,
                    shell_profile_id: self.current_shell_profile_id(),
                });
            }
            DialogCommand::TrustAndRunProject(plan) => {
                match TrustedProjectsStore::load_default() {
                    Ok(mut store) => {
                        store.trust(&plan.project_root, &plan.sha256_hex);
                        if let Err(err) = store.save_default() {
                            tracing::warn!("failed to persist trusted_projects.json: {err}");
                            self.show_toast(format!("⚠ 保存信任记录失败: {err:#}"), cx);
                        }
                        self.launch_project_plan_async(*plan, true, cx);
                    }
                    Err(err) => {
                        self.show_toast(
                            format!("⚠ 无法读取信任列表（拒绝覆写）: {err:#}"),
                            cx,
                        );
                    }
                }
            }
            DialogCommand::RunProjectSkeletonOnly(plan) => {
                self.launch_project_plan_async(*plan, false, cx);
            }
            DialogCommand::CloseWorkspaceOnly(workspace_id) => {
                self.bridge
                    .send(ClientRequest::CloseWorkspace { workspace_id });
            }
            DialogCommand::CloseWorkspaceAndWorktree {
                workspace_id,
                status,
                force,
            } => {
                let wt_label = status
                    .branch
                    .clone()
                    .unwrap_or_else(|| status.worktree_path.display().to_string());
                let (tx, rx) = oneshot::channel();
                std::thread::Builder::new()
                    .name("wmux-wt-remove".to_string())
                    .spawn(move || {
                        let res = (|| -> anyhow::Result<()> {
                            let rt = tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()?;
                            rt.block_on(async move {
                                let client =
                                    DaemonClient::connect_existing(None, ClientKind::Cli, false)
                                        .await?;
                                let resp = client
                                    .request(ClientRequest::CloseWorkspace { workspace_id })
                                    .await?;
                                if let ServerResponse::Error { code, message } = resp {
                                    anyhow::bail!("[{code}] {message}");
                                }
                                Ok::<(), anyhow::Error>(())
                            })?;
                            remove_git_worktree_with_retry(&status, force, 2000)
                        })();
                        let _ = tx.send(res);
                    })
                    .ok();
                cx.spawn(async move |this, cx| {
                    let res = rx
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Worktree 清理线程中断")));
                    let _ = this.update(cx, |app, cx| match res {
                        Ok(()) => {
                            app.show_toast(format!("✓ 已关闭并清理 Worktree `{wt_label}`"), cx);
                        }
                        Err(err) => {
                            app.show_toast(format!("清理 Worktree 失败: {err:#}"), cx);
                        }
                    });
                })
                .detach();
            }
        }
    }

    pub(crate) fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    pub(crate) fn reset_cursor_blink(&mut self) {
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
            self.explorer_menu_installed = wmux_cli::context_menu::is_context_menu_installed();
            self.user_path_installed = wmux_cli::user_path::is_user_path_installed(None);
        }
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn toggle_show_guide_on_startup(&mut self, cx: &mut Context<Self>) {
        let next = !self.config.show_guide_on_startup;
        self.config.show_guide_on_startup = next;
        if let Err(err) = AppConfig::save_show_guide_on_startup(next) {
            tracing::warn!("failed to persist show_guide_on_startup: {err}");
        } else {
            self.refresh_config_stamp();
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

    pub fn open_pane_search(&mut self, cx: &mut Context<Self>) {
        let Some((_, _, pane_id)) = self.active_tab_and_pane() else {
            return;
        };
        let sel_text = self.extract_selected_text();
        self.ai.unfocus_input();
        self.context_menu = None;
        self.search.open_for_pane(pane_id, sel_text);
        self.reset_cursor_blink();
        self.dispatch_pane_search();
        cx.notify();
    }

    pub fn close_pane_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.close();
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn toggle_search_case_sensitive(&mut self, cx: &mut Context<Self>) {
        self.search.case_sensitive = !self.search.case_sensitive;
        self.dispatch_pane_search();
        cx.notify();
    }

    pub fn toggle_search_regex(&mut self, cx: &mut Context<Self>) {
        self.search.use_regex = !self.search.use_regex;
        self.dispatch_pane_search();
        cx.notify();
    }

    pub fn dispatch_pane_search(&mut self) {
        let Some(pane_id) = self.search.pane_id else {
            return;
        };
        self.search.active_idx = None;
        if !self.search.open || self.search.query.is_empty() {
            self.search.matches.clear();
            self.search.error = None;
            self.search.truncated = false;
            return;
        }
        self.bridge.send(ClientRequest::SearchPane {
            pane_id,
            query: self.search.query.clone(),
            case_sensitive: self.search.case_sensitive,
            use_regex: self.search.use_regex,
        });
    }

    pub fn step_pane_search(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.search.step_match(delta).is_some() {
            self.scroll_to_active_search_match();
        }
        cx.notify();
    }

    pub(crate) fn scroll_to_active_search_match(&mut self) {
        let Some(pane_id) = self.search.pane_id else {
            return;
        };
        let Some(scr) = self.screens.get(&pane_id) else {
            return;
        };
        if let Some(target_offset) =
            self.search
                .desired_scroll_offset(scr.display_offset, scr.rows, scr.history_size)
        {
            self.bridge.send(ClientRequest::SetScrollOffset {
                pane_id,
                display_offset: target_offset,
            });
        }
    }

    pub(crate) fn refresh_config_stamp(&mut self) {
        self.last_config_stamp = read_config_stamp(&AppConfig::config_path());
        self.pending_config_stamp = None;
    }

    pub(crate) fn poll_config_hot_reload(&mut self, now_ms: u64, cx: &mut Context<Self>) -> bool {
        let path = AppConfig::config_path();
        let Some((modified, len)) = read_config_stamp(&path) else {
            return false;
        };
        if self.last_config_stamp == Some((modified, len)) {
            self.pending_config_stamp = None;
            return false;
        }

        // 300ms debounce so multi-step editor saves settle before reading.
        match self.pending_config_stamp {
            Some((pm, pl, first_seen)) if pm == modified && pl == len => {
                if now_ms.saturating_sub(first_seen) < 300 {
                    return false;
                }
            }
            _ => {
                self.pending_config_stamp = Some((modified, len, now_ms));
                return false;
            }
        }

        // Read before advancing `last_config_stamp` so a transient Windows sharing lock retries next tick.
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return false;
        };
        self.last_config_stamp = Some((modified, len));
        self.pending_config_stamp = None;

        match AppConfig::from_toml(&raw) {
            Ok(updated) => {
                self.resolved_font_family = SharedString::from(resolve_terminal_font_family(
                    &updated.font_family,
                    &self.available_fonts,
                ));
                Theme::set_active(ThemeId::parse(&updated.theme));
                self.keymap = KeymapRouter::new(&updated);
                self.ai.sidebar_width = (updated.ai.sidebar_width.clamp(280, 640)) as f32;
                if updated.ai.mcp_servers != self.config.ai.mcp_servers {
                    self.ai.mcp_tools_cache.clear();
                    self.ai.mcp_tools_loaded = false;
                }
                self.config = updated;
                self.config_error_banner = None;
                self.show_toast("✓ 已热重载 config.toml 配置", cx);
                true
            }
            Err(err) => {
                let msg = err.to_string().lines().take(2).collect::<Vec<_>>().join(" ");
                self.config_error_banner = Some(format!(
                    "config.toml 解析失败（已保留原配置）: {}",
                    msg.chars().take(120).collect::<String>()
                ));
                true
            }
        }
    }

    pub fn apply_theme(&mut self, theme_id: ThemeId, cx: &mut Context<Self>) {
        Theme::set_active(theme_id);
        self.config.theme = theme_id.as_str().to_string();
        if let Err(err) = AppConfig::save_theme(theme_id.as_str()) {
            tracing::warn!("failed to persist theme: {err}");
        } else {
            self.refresh_config_stamp();
        }
        self.show_toast(format!("✓ 已切换主题: {}", theme_id.label()), cx);
        cx.notify();
    }

    pub(crate) fn active_tab_pane_ids(&self) -> Vec<PaneId> {
        let Some(ws) = self.active_workspace() else {
            return Vec::new();
        };
        ws.tabs
            .iter()
            .find(|t| t.id == ws.active_tab)
            .map(|t| t.layout.pane_ids())
            .unwrap_or_default()
    }

    pub(crate) fn active_tab_broadcast_panes(&self) -> Vec<PaneId> {
        let Some(ws) = self.active_workspace() else {
            return Vec::new();
        };
        let Some(tab) = ws.tabs.iter().find(|t| t.id == ws.active_tab) else {
            return Vec::new();
        };
        // Never blindly broadcast keystrokes to hidden panes while a pane is zoomed.
        if tab.layout.zoomed_pane.is_some() {
            return Vec::new();
        }
        let active: Vec<PaneId> = tab
            .layout
            .pane_ids()
            .into_iter()
            .filter(|pid| self.broadcast_panes.contains(pid))
            .collect();
        if active.len() >= 2 {
            active
        } else {
            Vec::new()
        }
    }

    pub fn toggle_broadcast_input(&mut self, cx: &mut Context<Self>) {
        let tab_panes = self.active_tab_pane_ids();
        if tab_panes.len() < 2 {
            self.broadcast_panes.clear();
            self.show_toast("当前分屏数少于 2 个，拆分分屏后可开启广播输入", cx);
            return;
        }
        let currently_active = self.active_tab_broadcast_panes().len() >= 2;
        if currently_active {
            for pid in &tab_panes {
                self.broadcast_panes.remove(pid);
            }
            self.show_toast("已关闭多 Pane 广播输入", cx);
        } else {
            for pid in &tab_panes {
                self.broadcast_panes.insert(*pid);
            }
            self.show_toast(
                format!(
                    "📡 已开启广播输入（同步 {} 个分屏，Ctrl+Alt+B 退出）",
                    tab_panes.len()
                ),
                cx,
            );
        }
        cx.notify();
    }

    pub fn toggle_pane_in_broadcast(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        if self.broadcast_panes.contains(&pane_id) {
            self.broadcast_panes.remove(&pane_id);
            if self.active_tab_broadcast_panes().len() < 2 {
                for pid in self.active_tab_pane_ids() {
                    self.broadcast_panes.remove(&pid);
                }
                self.show_toast("已关闭广播输入", cx);
            } else {
                self.show_toast("已将该分屏移出广播输入", cx);
            }
        } else {
            if let Some((_, _, active_pid)) = self.active_tab_and_pane() {
                self.broadcast_panes.insert(active_pid);
            }
            self.broadcast_panes.insert(pane_id);
            let n = self.active_tab_broadcast_panes().len();
            if n >= 2 {
                self.show_toast(format!("📡 已加入广播输入（共 {n} 个分屏）"), cx);
            } else {
                self.show_toast("至少勾选 2 个同分屏组终端才会激活广播输入", cx);
            }
        }
        cx.notify();
    }

    pub fn clear_broadcast_input(&mut self, cx: &mut Context<Self>) {
        if !self.broadcast_panes.is_empty() {
            self.broadcast_panes.clear();
            self.show_toast("已退出广播输入模式", cx);
        }
        cx.notify();
    }

    pub fn open_command_palette(&mut self, cx: &mut Context<Self>) {
        self.context_menu = None;
        self.show_guide = false;
        self.ai.unfocus_input();
        self.search.input_focused = false;
        self.user_path_installed = wmux_cli::user_path::is_user_path_installed(None);
        let entries = self.build_palette_entries();
        self.palette.open_with_entries(entries);
        self.reset_cursor_blink();
        cx.notify();
    }

    pub fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette.close();
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn execute_palette_command(
        &mut self,
        cmd: PaletteCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette.close();
        match cmd {
            PaletteCommand::JumpWorkspace {
                top_tab_id,
                workspace_id,
            } => {
                if let Some(tid) = top_tab_id {
                    self.bridge.send(ClientRequest::FocusTab {
                        workspace_id: Some(workspace_id),
                        tab_id: tid,
                    });
                } else {
                    self.bridge
                        .send(ClientRequest::FocusWorkspace { workspace_id });
                }
            }
            PaletteCommand::PerformAction(action) => {
                self.perform_action(action, cx);
            }
            PaletteCommand::SplitWithShell { axis, shell_id } => {
                if let Some((_, _, pane_id)) = self.active_tab_and_pane() {
                    self.bridge.send(ClientRequest::SplitPane {
                        pane_id,
                        axis,
                        cwd: None,
                        shell_profile_id: Some(shell_id),
                    });
                }
            }
            PaletteCommand::NewTabWithShell { shell_id } => {
                self.bridge.send(ClientRequest::CreateTab {
                    workspace_id: self.active_workspace().map(|w| w.id),
                    title: None,
                    cwd: None,
                    shell_profile_id: Some(shell_id),
                });
            }
            PaletteCommand::TogglePaneBroadcast(pid) => {
                self.toggle_pane_in_broadcast(pid, cx);
            }
            PaletteCommand::ClearBroadcast => {
                self.clear_broadcast_input(cx);
            }
            PaletteCommand::SelectTheme(theme_id) => {
                self.apply_theme(theme_id, cx);
            }
            PaletteCommand::OpenAiSettings => {
                self.open_ai_settings(cx);
            }
            PaletteCommand::SwitchAiProfile(name) => {
                self.switch_ai_profile(name, cx);
            }
            PaletteCommand::RunProjectOrchestration => {
                self.trigger_project_orchestration(None, cx);
            }
            PaletteCommand::OpenNewWorktreeWorkspace => {
                self.open_new_worktree_workspace_dialog(cx);
            }
            PaletteCommand::ToggleUserPath => {
                self.toggle_user_path(cx);
            }
            PaletteCommand::CheckForUpdates => {
                self.check_for_updates_manual(cx);
            }
        }
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn build_palette_entries(&self) -> Vec<PaletteEntry> {
        let mut entries = Vec::new();

        // 1. Workspaces across all top tabs
        for top in &self.state.top_tabs {
            for wid in &top.workspace_ids {
                if let Some(ws) = self.state.workspaces.iter().find(|w| w.id == *wid) {
                    let git_part = ws
                        .git
                        .as_ref()
                        .map(|g| format!(" · {}", g.branch))
                        .unwrap_or_default();
                    let cwd_part = ws.cwd.as_deref().unwrap_or("");
                    entries.push(PaletteEntry {
                        badge: "工作区",
                        title: format!("{} / {}", top.title, ws.name),
                        subtitle: format!("{cwd_part}{git_part}"),
                        shortcut: None,
                        command: PaletteCommand::JumpWorkspace {
                            top_tab_id: Some(top.id),
                            workspace_id: ws.id,
                        },
                    });
                }
            }
        }

        // 2. Built-in quick actions (dynamic shortcut labels from active config)
        let actions: [(&str, &str, AppAction, &str, &str); 16] = [
            ("动作", "全局 Agent 态势看板 (Mission Control)", AppAction::ToggleMissionControl, "toggle_mission_control", "ctrl+shift+m"),
            ("动作", "搜索当前终端历史 (Find in Pane)", AppAction::FindInPane, "find_in_pane", "ctrl+shift+f"),
            ("动作", "向右拆分终端分屏 (Split Right)", AppAction::SplitRight, "split_right", "ctrl+shift+d"),
            ("动作", "向下拆分终端分屏 (Split Down)", AppAction::SplitDown, "split_down", "ctrl+shift+e"),
            ("动作", "切换当前分屏组广播输入 (Broadcast Input)", AppAction::ToggleBroadcastInput, "toggle_broadcast", "ctrl+alt+b"),
            ("动作", "新建独立顶部 Tab (New Tab)", AppAction::NewTab, "new_tab", "ctrl+shift+t"),
            ("动作", "切换到下一个顶部 Tab (Next Tab)", AppAction::NextTab, "next_tab", "ctrl+tab"),
            ("动作", "切换到上一个顶部 Tab (Prev Tab)", AppAction::PrevTab, "prev_tab", "ctrl+shift+tab"),
            ("动作", "新建工作区 (New Workspace)", AppAction::NewWorkspace, "new_workspace", "ctrl+shift+n"),
            ("动作", "缩放/恢复当前分屏 (Toggle Zoom)", AppAction::ToggleZoom, "toggle_zoom", "ctrl+shift+z"),
            ("动作", "打开/聚焦右侧 AI 智能体", AppAction::ToggleAiAgentMode, "toggle_ai_agent", "ctrl+shift+i"),
            ("动作", "折叠/展开左侧工作区栏", AppAction::ToggleSidebar, "toggle_sidebar", "ctrl+shift+b"),
            ("动作", "复制选中文本 (Copy)", AppAction::Copy, "copy", "ctrl+shift+c"),
            ("动作", "粘贴剪贴板 (Paste)", AppAction::Paste, "paste", "ctrl+shift+v"),
            ("动作", "关闭当前分屏 (Close Pane)", AppAction::ClosePane, "close_pane", "ctrl+shift+w"),
            ("动作", "打开使用与快捷键说明", AppAction::ToggleHelp, "toggle_help", "ctrl+shift+h"),
        ];
        for (badge, title, act, cfg_key, default_spec) in actions {
            entries.push(PaletteEntry {
                badge,
                title: title.to_string(),
                subtitle: String::new(),
                shortcut: Some(self.config.shortcut_label(cfg_key, default_spec)),
                command: PaletteCommand::PerformAction(act),
            });
        }
        entries.push(PaletteEntry {
            badge: "编排",
            title: "运行当前目录 .wmux.toml 项目编排 (wmux up)".to_string(),
            subtitle: self
                .active_workspace()
                .and_then(|w| w.cwd.clone())
                .unwrap_or_default(),
            shortcut: None,
            command: PaletteCommand::RunProjectOrchestration,
        });
        entries.push(PaletteEntry {
            badge: "Git",
            title: "新建 Git Worktree 并行工作区".to_string(),
            subtitle: "在同级 <repo>-wt/ 创建隔离分支目录并打开终端".to_string(),
            shortcut: None,
            command: PaletteCommand::OpenNewWorktreeWorkspace,
        });

        // Per-pane broadcast subset selection when current tab has multiple panes
        let tab_panes = self.active_tab_pane_ids();
        if tab_panes.len() >= 2 {
            for (idx, pid) in tab_panes.iter().enumerate() {
                let in_bcast = self.broadcast_panes.contains(pid);
                let pane_title = self
                    .pane_info(*pid)
                    .map(|p| p.title.as_str())
                    .unwrap_or("Pane");
                entries.push(PaletteEntry {
                    badge: "广播",
                    title: if in_bcast {
                        format!("移出广播分屏 #{}: {} ({})", idx + 1, pane_title, pid.short())
                    } else {
                        format!("加入广播分屏 #{}: {} ({})", idx + 1, pane_title, pid.short())
                    },
                    subtitle: if in_bcast {
                        "当前已勾选".to_string()
                    } else {
                        "未勾选".to_string()
                    },
                    shortcut: None,
                    command: PaletteCommand::TogglePaneBroadcast(*pid),
                });
            }
        }

        let active_bcast_count = self.active_tab_broadcast_panes().len();
        if active_bcast_count >= 2 {
            entries.push(PaletteEntry {
                badge: "广播",
                title: "退出广播输入模式 (Clear Broadcast)".to_string(),
                subtitle: format!("当前 {active_bcast_count} 个分屏同步中"),
                shortcut: Some(self.config.shortcut_label("toggle_broadcast", "ctrl+alt+b")),
                command: PaletteCommand::ClearBroadcast,
            });
        }

        entries.push(PaletteEntry {
            badge: "AI",
            title: "配置 AI 模型与接口 (AI Settings)".to_string(),
            subtitle: format!("当前模型: {}", self.config.ai.active_display_label()),
            shortcut: None,
            command: PaletteCommand::OpenAiSettings,
        });
        if !self.config.ai.profiles.is_empty() {
            entries.push(PaletteEntry {
                badge: "AI",
                title: format!("切换 AI 模型: 默认 ({})", self.config.ai.model),
                subtitle: if self.config.ai.active_profile.is_none() {
                    "当前生效".to_string()
                } else {
                    self.config.ai.protocol.label().to_string()
                },
                shortcut: None,
                command: PaletteCommand::SwitchAiProfile(None),
            });
            for prof in &self.config.ai.profiles {
                let active = self
                    .config
                    .ai
                    .active_profile
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(&prof.name));
                entries.push(PaletteEntry {
                    badge: "AI",
                    title: format!("切换 AI 模型: {}", prof.name),
                    subtitle: if active {
                        format!("当前生效 · {}", prof.model)
                    } else {
                        format!("{} · {}", prof.protocol.label(), prof.model)
                    },
                    shortcut: None,
                    command: PaletteCommand::SwitchAiProfile(Some(prof.name.clone())),
                });
            }
        }

        entries.push(PaletteEntry {
            badge: "系统",
            title: if self.user_path_installed {
                "从用户 PATH 移除 wmux (wmux setup-path --uninstall)".to_string()
            } else {
                "将 wmux 添加到用户 PATH (wmux setup-path)".to_string()
            },
            subtitle: if self.user_path_installed {
                "当前已注入 HKCU\\Environment\\Path".to_string()
            } else {
                "免管理员权限，配置后任意终端可直接运行 wmux".to_string()
            },
            shortcut: None,
            command: PaletteCommand::ToggleUserPath,
        });
        entries.push(PaletteEntry {
            badge: "系统",
            title: match &self.available_update {
                Some(info) => format!("一键升级到 {} (wmux update)", info.tag_name),
                None => "检查并升级新版本 (wmux update)".to_string(),
            },
            subtitle: match &self.available_update {
                Some(info) => format!("发现新版本 {}（自动下载、校验 SHA-256 并重启）", info.tag_name),
                None => format!("当前版本 v{}", env!("CARGO_PKG_VERSION")),
            },
            shortcut: None,
            command: PaletteCommand::CheckForUpdates,
        });

        // 3. Themes
        let current_theme = Theme::active();
        for theme_id in ThemeId::ALL {
            entries.push(PaletteEntry {
                badge: "主题",
                title: format!("切换配色主题: {}", theme_id.label()),
                subtitle: if theme_id == current_theme {
                    "当前生效".to_string()
                } else {
                    theme_id.as_str().to_string()
                },
                shortcut: None,
                command: PaletteCommand::SelectTheme(theme_id),
            });
        }

        // 4. Shell Profiles (split right / split down / new tab)
        for shell in &self.shells {
            entries.push(PaletteEntry {
                badge: "Shell",
                title: format!("向右分屏打开 {}", shell.name),
                subtitle: shell.program.clone(),
                shortcut: None,
                command: PaletteCommand::SplitWithShell {
                    axis: SplitAxis::Horizontal,
                    shell_id: shell.id.clone(),
                },
            });
            entries.push(PaletteEntry {
                badge: "Shell",
                title: format!("向下分屏打开 {}", shell.name),
                subtitle: shell.program.clone(),
                shortcut: None,
                command: PaletteCommand::SplitWithShell {
                    axis: SplitAxis::Vertical,
                    shell_id: shell.id.clone(),
                },
            });
            entries.push(PaletteEntry {
                badge: "Shell",
                title: format!("新建 Tab 打开 {}", shell.name),
                subtitle: shell.program.clone(),
                shortcut: None,
                command: PaletteCommand::NewTabWithShell {
                    shell_id: shell.id.clone(),
                },
            });
        }

        entries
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


    pub fn toggle_user_path(&mut self, cx: &mut Context<Self>) {
        if self.user_path_busy {
            return;
        }
        self.user_path_busy = true;
        let removing = self.user_path_installed;
        self.show_toast(
            if removing {
                "正在从用户 PATH 移除 wmux…"
            } else {
                "正在配置用户级 PATH…"
            },
            cx,
        );
        let (tx, rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("wmux-setup-path".to_string())
            .spawn(move || {
                let res = if removing {
                    wmux_cli::user_path::uninstall_user_path(None)
                } else {
                    wmux_cli::user_path::install_user_path(None)
                };
                let _ = tx.send(res);
            })
            .ok();
        cx.spawn(async move |this, cx| {
            let outcome = rx
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("PATH 配置线程中断")));
            let _ = this.update(cx, |app, cx| {
                app.user_path_busy = false;
                match outcome {
                    Ok((dir, changed)) => {
                        app.user_path_installed = !removing;
                        if removing {
                            app.show_toast(format!("已从用户 PATH 移除 {}", dir.display()), cx);
                        } else if changed {
                            app.show_toast(
                                format!("✓ 已将 {} 写入用户 PATH（新开终端生效）", dir.display()),
                                cx,
                            );
                        } else {
                            app.show_toast(format!("{} 已在用户 PATH 中", dir.display()), cx);
                        }
                    }
                    Err(err) => {
                        app.show_toast(
                            format!(
                                "{}用户 PATH 失败: {err:#}",
                                if removing { "移除" } else { "配置" }
                            ),
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    pub fn install_available_update(&mut self, cx: &mut Context<Self>) {
        if self.update_installing {
            return;
        }
        let info = self.available_update.clone();
        let target_label = info
            .as_ref()
            .map(|u| u.tag_name.clone())
            .unwrap_or_else(|| "最新版本".to_string());
        self.update_installing = true;
        self.show_toast(
            format!("⬇ 正在下载并校验 {target_label} 更新包，请稍候…"),
            cx,
        );

        let (tx, rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("wmux-self-update".to_string())
            .spawn(move || {
                let res = perform_self_update(env!("CARGO_PKG_VERSION"), info.as_ref());
                let _ = tx.send(res);
            })
            .ok();

        cx.spawn(async move |this, cx| {
            let outcome = rx
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("更新下载线程中断")));
            let _ = this.update(cx, |app, cx| match outcome {
                Ok(Some(report)) => {
                    win32_window::allow_any_foreground_window();
                    // Persist workspace snapshot and cleanly stop old background daemon before relaunch.
                    shutdown_background_daemon_once(true);
                    match relaunch_updated_gui(&report.installed_exe) {
                        Ok(()) => {
                            cx.quit();
                        }
                        Err(err) => {
                            app.update_installing = false;
                            app.available_update = None;
                            app.show_toast(
                                format!(
                                    "✓ 已升级至 {}，请手动重启 wmux（自动拉起失败: {err:#}）",
                                    report.tag_name
                                ),
                                cx,
                            );
                        }
                    }
                }
                Ok(None) => {
                    app.update_installing = false;
                    app.available_update = None;
                    app.show_toast(
                        format!("✓ 当前已是最新版本 (v{})", env!("CARGO_PKG_VERSION")),
                        cx,
                    );
                }
                Err(err) => {
                    app.update_installing = false;
                    app.show_toast(format!("自动升级失败: {err:#}"), cx);
                }
            });
        })
        .detach();
    }

    pub fn check_for_updates_manual(&mut self, cx: &mut Context<Self>) {
        if self.available_update.is_some() {
            self.install_available_update(cx);
            return;
        }
        if self.update_check_in_flight || self.update_installing {
            return;
        }
        self.update_check_in_flight = true;
        self.show_toast("正在检查 GitHub 最新版本…", cx);
        let (tx, rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("wmux-update-manual".to_string())
            .spawn(move || {
                let res = check_latest_github_release(env!("CARGO_PKG_VERSION"));
                let _ = tx.send(res);
            })
            .ok();
        cx.spawn(async move |this, cx| {
            let outcome = rx
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("版本检查线程中断")));
            let _ = this.update(cx, |app, cx| {
                app.update_check_in_flight = false;
                match outcome {
                    Ok(Some(info)) => {
                        let tag = info.tag_name.clone();
                        app.available_update = Some(info);
                        app.show_toast(
                            format!("发现新版本 {tag}！再次点击顶栏或说明页按钮即可一键升级"),
                            cx,
                        );
                    }
                    Ok(None) => {
                        app.show_toast(
                            format!("✓ 当前已是最新版本 (v{})", env!("CARGO_PKG_VERSION")),
                            cx,
                        );
                    }
                    Err(err) => {
                        app.show_toast(format!("检查更新失败: {err:#}"), cx);
                    }
                }
            });
        })
        .detach();
    }

    pub fn notify_window_focus(&self, focused: bool) {
        self.bridge.send(ClientRequest::SetWindowFocus { focused });
    }

    pub(crate) fn apply_daemon_update(&mut self, update: DaemonUpdate, cx: &mut Context<Self>) {
        match update {
            DaemonUpdate::Connected { state, shells } => {
                if !self.config.keep_daemon_on_close {
                    let daemon_pid = last_connected_daemon_pid();
                    if daemon_pid != 0 {
                        win32_window::bind_pid_to_app_job(daemon_pid);
                    }
                }
                let now = Instant::now();
                for pane in &state.panes {
                    self.pane_status_since
                        .entry(pane.id)
                        .or_insert((pane.agent_status, now));
                }
                self.state = state;
                self.shells = shells;
                self.connection_error = None;
                if let Some(ws_id) = self.state.active_workspace {
                    self.ensure_ai_session_loaded(ws_id);
                }
                self.refresh_active_project_config_probe(cx);
            }
            DaemonUpdate::StateChanged(state) => {
                // Prune closed panes from client-side caches and broadcast set.
                let live_ids: HashSet<PaneId> = state.panes.iter().map(|p| p.id).collect();
                self.screens.retain(|pid, _| live_ids.contains(pid));
                self.metrics.borrow_mut().retain(|pid, _| live_ids.contains(pid));
                self.last_sent_sizes
                    .borrow_mut()
                    .retain(|pid, _| live_ids.contains(pid));
                self.broadcast_panes.retain(|pid| live_ids.contains(pid));
                self.pane_status_since.retain(|pid, _| live_ids.contains(pid));
                let now = Instant::now();
                for pane in &state.panes {
                    match self.pane_status_since.get_mut(&pane.id) {
                        Some((prev_status, since)) if *prev_status != pane.agent_status => {
                            *prev_status = pane.agent_status;
                            *since = now;
                        }
                        None => {
                            self.pane_status_since
                                .insert(pane.id, (pane.agent_status, now));
                        }
                        _ => {}
                    }
                }
                if let Some(spid) = self.search.pane_id
                    && !live_ids.contains(&spid)
                {
                    self.search.close();
                    self.search.pane_id = None;
                }
                // Request screen snapshots for any newly discovered panes we don't have yet.
                for pane in &state.panes {
                    if !self.screens.contains_key(&pane.id) {
                        self.bridge
                            .send(ClientRequest::GetScreen { pane_id: pane.id });
                    }
                }
                self.state = state;
                if let Some(ws_id) = self.state.active_workspace {
                    self.ensure_ai_session_loaded(ws_id);
                }
                self.refresh_active_project_config_probe(cx);
                self.refresh_mission_control_if_open();
            }
            DaemonUpdate::ScreenUpdated(screen) => {
                self.screens.insert(screen.pane_id, Arc::new(screen));
                self.refresh_mission_control_if_open();
            }
            DaemonUpdate::ScreenDelta(delta) => {
                let pid = delta.pane_id;
                let applied = if let Some(existing) = self.screens.get_mut(&pid) {
                    Arc::make_mut(existing).apply_delta(&delta)
                } else if delta.full {
                    if let Some(scr) = TerminalScreen::from_full_delta(&delta) {
                        self.screens.insert(pid, Arc::new(scr));
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !applied {
                    self.bridge.send(ClientRequest::GetScreen { pane_id: pid });
                } else {
                    self.refresh_mission_control_if_open();
                }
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
            DaemonUpdate::SearchResults {
                pane_id,
                matches,
                truncated,
                error,
            } => {
                self.search.apply_results(pane_id, matches, truncated, error);
                if !self.search.matches.is_empty() {
                    self.scroll_to_active_search_match();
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

    pub(crate) fn active_top_tab(&self) -> Option<&TopTabInfo> {
        if let Some(id) = self.state.active_top_tab
            && let Some(found) = self.state.top_tabs.iter().find(|t| t.id == id)
        {
            return Some(found);
        }
        self.state.top_tabs.first()
    }

    pub(crate) fn visible_workspaces(&self) -> Vec<&WorkspaceInfo> {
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

    pub(crate) fn active_workspace(&self) -> Option<&WorkspaceInfo> {
        let id = self
            .active_top_tab()
            .and_then(|t| t.active_workspace)
            .or(self.state.active_workspace)?;
        self.state.workspaces.iter().find(|w| w.id == id)
    }

    pub(crate) fn active_tab_and_pane(&self) -> Option<(WorkspaceId, TabId, PaneId)> {
        let ws = self.active_workspace()?;
        let tab = ws.tabs.iter().find(|t| t.id == ws.active_tab)?;
        Some((ws.id, tab.id, tab.active_pane))
    }

    pub(crate) fn pane_info(&self, pane_id: PaneId) -> Option<&PaneInfo> {
        self.state.panes.iter().find(|p| p.id == pane_id)
    }

    pub(crate) fn current_shell_profile_id(&self) -> Option<String> {
        self.shells
            .get(self.selected_shell_idx)
            .map(|s| s.id.clone())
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
                } else if let Some(drag) = &mut this.reorder_drag {
                    if !drag.dragging {
                        let moved = match drag.kind {
                            ReorderDragKind::TopTab { .. } => {
                                (f32::from(ev.position.x) - f32::from(drag.start_pos.x)).abs()
                            }
                            ReorderDragKind::Workspace { .. } => {
                                (f32::from(ev.position.y) - f32::from(drag.start_pos.y)).abs()
                            }
                        };
                        if moved >= 6.0 {
                            drag.dragging = true;
                            cx.notify();
                        }
                    }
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
                        if let Err(err) = AppConfig::save_ai_config(&this.config.ai) {
                            tracing::warn!("failed to persist [ai] sidebar_width: {err}");
                        } else {
                            this.refresh_config_stamp();
                        }
                    }
                    if let Some(drag) = this.reorder_drag.take()
                        && drag.dragging
                    {
                        this.suppress_next_reorder_click = true;
                        match drag.kind {
                            ReorderDragKind::TopTab { tab_id, origin_idx }
                                if drag.hover_idx != origin_idx =>
                            {
                                this.bridge.send(ClientRequest::ReorderTopTab {
                                    tab_id,
                                    target_index: drag.hover_idx,
                                });
                            }
                            ReorderDragKind::Workspace {
                                top_tab_id,
                                workspace_id,
                                origin_idx,
                            } if drag.hover_idx != origin_idx => {
                                this.bridge.send(ClientRequest::ReorderWorkspace {
                                    top_tab_id,
                                    workspace_id,
                                    target_index: drag.hover_idx,
                                });
                            }
                            _ => {}
                        }
                    }
                    if let Some(ed) = &mut this.editor
                        && ed.is_dragging()
                    {
                        ed.end_drag();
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
                        el.child(render_guide_modal(
                            &self.config,
                            self.user_path_installed,
                            self.explorer_menu_installed,
                            self.available_update.as_ref(),
                            self.update_installing,
                            cx,
                        ))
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
                            self.config.font_size,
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
                    .when(self.palette.open, |el| {
                        el.child(render_command_palette_modal(
                            &self.palette,
                            self.cursor_blink.is_visible(),
                            cx,
                        ))
                    })
                    .when(self.mission_control.open, |el| {
                        let attention = count_attention_panes(&self.state, &self.ai.sessions);
                        el.child(render_mission_control_modal(
                            &self.mission_control,
                            attention,
                            self.state.panes.len(),
                            &self.resolved_font_family,
                            cx,
                        ))
                    })
                    .when_some(self.context_menu.clone(), |el, menu| {
                        el.child(self.render_context_menu(&menu, window, cx))
                    })
                    .when_some(self.config_error_banner.as_ref(), |el, msg| {
                        el.child(
                            div()
                                .id("config-error-banner")
                                .absolute()
                                .bottom(px(12.0))
                                .right(px(16.0))
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .bg(Theme::bg_modal())
                                .border_1()
                                .border_color(Theme::status_error())
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .font_family("Microsoft YaHei UI")
                                .text_xs()
                                .text_color(Theme::status_error())
                                .child(format!("⚠ {msg}"))
                                .child(
                                    div()
                                        .id("btn-dismiss-config-err")
                                        .cursor_pointer()
                                        .text_color(Theme::text_muted())
                                        .child("×")
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.config_error_banner = None;
                                                cx.notify();
                                            }),
                                        ),
                                ),
                        )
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
