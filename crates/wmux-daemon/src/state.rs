use crate::blocks::{
    BlockStore, DEFAULT_MAX_BLOCKS_PER_PANE, DEFAULT_MAX_LINES_PER_BLOCK,
    DEFAULT_MAX_TOTAL_LINES_PER_PANE, now_epoch_ms,
};
use crate::git::probe_git_info;
use crate::notify::Notifier;
use crate::process_probe::{kill_child_processes_only, probe_pane_processes};
use crate::pty::{PtyBackend, PtyEvent, PtyHandle, PtySpawnRequest};
use crate::terminal::{TerminalEngine, TerminalSignal};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{Mutex, mpsc};
use wmux_protocol::ipc::{
    ClientKind, ClientRequest, DEFAULT_MAX_FRAME_SIZE, DaemonStateSnapshot, DaemonStatusInfo,
    PROTOCOL_VERSION, ServerEvent, ServerResponse, fit_block_upserted_event_to_budget,
    fit_pane_blocks_response_to_budget,
};
use wmux_protocol::layout::{SplitAxis, SplitTree};
use wmux_protocol::model::{
    AgentStatus, GitInfo, NotificationRecord, PaneId, PaneInfo, PaneLifecycle, ShellProfile, TabId,
    TabInfo, TopTabInfo, WorkspaceId, WorkspaceInfo,
};
use wmux_protocol::snapshot::{
    PaneSnapshot, SNAPSHOT_SCHEMA_VERSION, TabSnapshot, TopTabSnapshot, WorkspaceRecordSnapshot,
    WorkspaceSnapshot,
};

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub pipe_name: String,
    pub snapshot_path: PathBuf,
    pub shells: Vec<ShellProfile>,
}

/// Centralized per-pane BlockStore retention limits, process-probe timing, and IPC frame budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonBlockSettings {
    pub max_blocks_per_pane: usize,
    pub max_lines_per_pane: usize,
    pub max_lines_per_block: usize,
    pub process_probe_delay_ms: u64,
    pub process_probe_interval_ms: u64,
    pub restart_graceful_timeout_ms: u64,
    pub max_ipc_frame_bytes: usize,
}

impl Default for DaemonBlockSettings {
    fn default() -> Self {
        Self {
            max_blocks_per_pane: DEFAULT_MAX_BLOCKS_PER_PANE,
            max_lines_per_pane: DEFAULT_MAX_TOTAL_LINES_PER_PANE,
            max_lines_per_block: DEFAULT_MAX_LINES_PER_BLOCK,
            process_probe_delay_ms: 2_000,
            process_probe_interval_ms: 2_500,
            restart_graceful_timeout_ms: 1_500,
            max_ipc_frame_bytes: DEFAULT_MAX_FRAME_SIZE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClientId(pub u64);

struct ConnectedClient {
    kind: ClientKind,
    window_focused: bool,
    events_tx: Option<mpsc::UnboundedSender<ServerEvent>>,
}

struct LivePane {
    id: PaneId,
    tab_id: TabId,
    workspace_id: WorkspaceId,
    title: String,
    shell: ShellProfile,
    lifecycle: PaneLifecycle,
    agent_status: AgentStatus,
    status_message: Option<String>,
    unread: bool,
    coalesce_scheduled: bool,
    terminal: TerminalEngine,
    blocks: BlockStore,
    pty: Option<Box<dyn PtyHandle>>,
}

impl LivePane {
    fn info(&self) -> PaneInfo {
        let title = if !self.terminal.title().is_empty() {
            self.terminal.title().to_string()
        } else {
            self.title.clone()
        };
        PaneInfo {
            id: self.id,
            tab_id: self.tab_id,
            workspace_id: self.workspace_id,
            title,
            cwd: self.terminal.cwd().map(|s| s.to_string()),
            shell: self.shell.clone(),
            lifecycle: self.lifecycle,
            agent_status: self.agent_status,
            status_message: self.status_message.clone(),
            unread: self.unread,
            cols: self.terminal.cols(),
            rows: self.terminal.rows(),
            active_block: self.blocks.active_summary(),
        }
    }
}

struct LiveTab {
    id: TabId,
    workspace_id: WorkspaceId,
    title: String,
    active_pane: PaneId,
    layout: SplitTree,
}

impl LiveTab {
    fn info(&self) -> TabInfo {
        TabInfo {
            id: self.id,
            workspace_id: self.workspace_id,
            title: self.title.clone(),
            active_pane: self.active_pane,
            layout: self.layout.clone(),
        }
    }
}

struct LiveTopTab {
    id: TabId,
    title: String,
    active_workspace: Option<WorkspaceId>,
    workspace_order: Vec<WorkspaceId>,
}

impl LiveTopTab {
    fn info(&self) -> TopTabInfo {
        TopTabInfo {
            id: self.id,
            title: self.title.clone(),
            active_workspace: self.active_workspace,
            workspace_ids: self.workspace_order.clone(),
        }
    }
}

struct LiveWorkspace {
    id: WorkspaceId,
    name: String,
    active_tab: TabId,
    tab_order: Vec<TabId>,
    git: Option<GitInfo>,
}

struct InnerState {
    next_client_id: u64,
    default_pane_size: (u16, u16),
    top_tab_order: Vec<TabId>,
    active_top_tab: Option<TabId>,
    top_tabs: HashMap<TabId, LiveTopTab>,
    workspace_order: Vec<WorkspaceId>,
    active_workspace: Option<WorkspaceId>,
    workspaces: HashMap<WorkspaceId, LiveWorkspace>,
    git_probe_gen: HashMap<WorkspaceId, u64>,
    tabs: HashMap<TabId, LiveTab>,
    panes: HashMap<PaneId, LivePane>,
    clients: HashMap<ClientId, ConnectedClient>,
    shutdown_requested: bool,
}

impl InnerState {
    fn new() -> Self {
        Self {
            next_client_id: 1,
            default_pane_size: (120, 36),
            top_tab_order: Vec::new(),
            active_top_tab: None,
            top_tabs: HashMap::new(),
            workspace_order: Vec::new(),
            active_workspace: None,
            workspaces: HashMap::new(),
            git_probe_gen: HashMap::new(),
            tabs: HashMap::new(),
            panes: HashMap::new(),
            clients: HashMap::new(),
            shutdown_requested: false,
        }
    }

    fn find_top_tab_for_workspace(&self, ws_id: WorkspaceId) -> Option<TabId> {
        self.top_tab_order.iter().copied().find(|tid| {
            self.top_tabs
                .get(tid)
                .is_some_and(|tt| tt.workspace_order.contains(&ws_id))
        })
    }

    fn sync_focus_to_workspace(&mut self, ws_id: WorkspaceId) {
        self.active_workspace = Some(ws_id);
        if let Some(top_id) = self.find_top_tab_for_workspace(ws_id) {
            self.active_top_tab = Some(top_id);
            if let Some(tt) = self.top_tabs.get_mut(&top_id) {
                tt.active_workspace = Some(ws_id);
            }
        }
    }

    fn next_auto_top_tab_title(&self) -> String {
        if self.top_tab_order.is_empty() {
            return "main".to_string();
        }
        let mut n = self.top_tab_order.len() + 1;
        loop {
            let candidate = format!("tab-{n}");
            if !self.top_tabs.values().any(|t| t.title == candidate) {
                return candidate;
            }
            n += 1;
        }
    }

    fn unique_top_tab_title(&self, preferred: &str) -> String {
        let base = preferred.trim();
        if base.is_empty() {
            return self.next_auto_top_tab_title();
        }
        if !self.top_tabs.values().any(|t| t.title == base) {
            return base.to_string();
        }
        let mut n = 2usize;
        loop {
            let candidate = format!("{base}-{n}");
            if !self.top_tabs.values().any(|t| t.title == candidate) {
                return candidate;
            }
            n += 1;
        }
    }

    fn unique_workspace_name_in_tab(&self, top_tab_id: Option<TabId>, base: &str) -> String {
        let Some(tid) = top_tab_id else {
            return base.to_string();
        };
        let Some(tt) = self.top_tabs.get(&tid) else {
            return base.to_string();
        };
        let exists = |candidate: &str| {
            tt.workspace_order.iter().any(|wid| {
                self.workspaces
                    .get(wid)
                    .is_some_and(|w| w.name == candidate)
            })
        };
        if !exists(base) {
            return base.to_string();
        }
        let mut n = 2usize;
        loop {
            let candidate = format!("{base}-{n}");
            if !exists(&candidate) {
                return candidate;
            }
            n += 1;
        }
    }

    fn detach_workspace_from_top_tabs(&mut self, ws_id: WorkspaceId) {
        let Some(top_id) = self.find_top_tab_for_workspace(ws_id) else {
            if self.active_workspace == Some(ws_id) {
                self.active_workspace = self.workspace_order.first().copied();
            }
            return;
        };

        let mut remove_top_tab = false;
        let mut fallback_ws = None;
        if let Some(tt) = self.top_tabs.get_mut(&top_id) {
            let old_idx = tt.workspace_order.iter().position(|id| *id == ws_id);
            tt.workspace_order.retain(|id| *id != ws_id);
            if tt.workspace_order.is_empty() {
                remove_top_tab = true;
            } else {
                if tt.active_workspace == Some(ws_id) {
                    let pick = old_idx
                        .map(|i| i.saturating_sub(1).min(tt.workspace_order.len() - 1))
                        .unwrap_or(0);
                    tt.active_workspace = tt.workspace_order.get(pick).copied();
                }
                fallback_ws = tt.active_workspace;
            }
        }

        if remove_top_tab {
            let old_idx = self.top_tab_order.iter().position(|id| *id == top_id);
            self.top_tabs.remove(&top_id);
            self.top_tab_order.retain(|id| *id != top_id);
            if self.active_top_tab == Some(top_id) {
                let next_top = if self.top_tab_order.is_empty() {
                    None
                } else {
                    let pick = old_idx
                        .map(|i| i.saturating_sub(1).min(self.top_tab_order.len() - 1))
                        .unwrap_or(0);
                    self.top_tab_order.get(pick).copied()
                };
                self.active_top_tab = next_top;
                self.active_workspace = next_top.and_then(|tid| {
                    self.top_tabs
                        .get(&tid)
                        .and_then(|tt| tt.active_workspace.or_else(|| tt.workspace_order.first().copied()))
                });
            } else if self.active_workspace == Some(ws_id) {
                self.active_workspace = self.active_top_tab.and_then(|tid| {
                    self.top_tabs
                        .get(&tid)
                        .and_then(|tt| tt.active_workspace.or_else(|| tt.workspace_order.first().copied()))
                });
            }
        } else if self.active_workspace == Some(ws_id) {
            self.active_workspace = fallback_ws;
        }
    }

    fn build_workspace_info(&self, ws_id: WorkspaceId) -> Option<WorkspaceInfo> {
        let ws = self.workspaces.get(&ws_id)?;
        let tabs: Vec<TabInfo> = ws
            .tab_order
            .iter()
            .filter_map(|tid| self.tabs.get(tid).map(LiveTab::info))
            .collect();

        let active_pane_id = self
            .tabs
            .get(&ws.active_tab)
            .map(|t| t.active_pane);
        let cwd = active_pane_id
            .and_then(|pid| self.panes.get(&pid))
            .and_then(|p| p.terminal.cwd().map(|s| s.to_string()));

        let mut unread_count = 0usize;
        let mut best_status = AgentStatus::Idle;
        let mut status_message = None;
        let mut all_dormant = true;

        for tab in &tabs {
            for pid in tab.layout.pane_ids() {
                if let Some(p) = self.panes.get(&pid) {
                    if p.unread {
                        unread_count += 1;
                    }
                    if p.lifecycle != PaneLifecycle::Dormant {
                        all_dormant = false;
                    }
                    if status_priority(p.agent_status) > status_priority(best_status) {
                        best_status = p.agent_status;
                        status_message = p.status_message.clone();
                    }
                }
            }
        }

        Some(WorkspaceInfo {
            id: ws.id,
            name: ws.name.clone(),
            active_tab: ws.active_tab,
            tabs,
            cwd,
            git: ws.git.clone(),
            agent_status: best_status,
            status_message,
            unread_count,
            dormant: all_dormant,
        })
    }

    fn state_snapshot(&self) -> DaemonStateSnapshot {
        let top_tabs = self
            .top_tab_order
            .iter()
            .filter_map(|id| self.top_tabs.get(id).map(LiveTopTab::info))
            .collect();
        let workspaces = self
            .workspace_order
            .iter()
            .filter_map(|id| self.build_workspace_info(*id))
            .collect();
        let panes = self.panes.values().map(LivePane::info).collect();
        DaemonStateSnapshot {
            active_top_tab: self.active_top_tab,
            top_tabs,
            active_workspace: self.active_workspace,
            workspaces,
            panes,
        }
    }

    fn build_persist_snapshot(&self) -> WorkspaceSnapshot {
        let top_tabs = self
            .top_tab_order
            .iter()
            .filter_map(|tid| {
                let tt = self.top_tabs.get(tid)?;
                Some(TopTabSnapshot {
                    id: tt.id,
                    title: tt.title.clone(),
                    active_workspace: tt.active_workspace,
                    workspace_ids: tt.workspace_order.clone(),
                })
            })
            .collect();
        let workspaces = self
            .workspace_order
            .iter()
            .filter_map(|ws_id| {
                let ws = self.workspaces.get(ws_id)?;
                let tabs = ws
                    .tab_order
                    .iter()
                    .filter_map(|tid| {
                        let tab = self.tabs.get(tid)?;
                        let panes = tab
                            .layout
                            .pane_ids()
                            .into_iter()
                            .filter_map(|pid| {
                                let p = self.panes.get(&pid)?;
                                Some(PaneSnapshot {
                                    id: p.id,
                                    title: p.title.clone(),
                                    cwd: p.terminal.cwd().map(|s| s.to_string()),
                                    shell: p.shell.clone(),
                                })
                            })
                            .collect();
                        Some(TabSnapshot {
                            id: tab.id,
                            title: tab.title.clone(),
                            active_pane: tab.active_pane,
                            layout: tab.layout.clone(),
                            panes,
                        })
                    })
                    .collect();
                Some(WorkspaceRecordSnapshot {
                    id: ws.id,
                    name: ws.name.clone(),
                    active_tab: ws.active_tab,
                    tabs,
                })
            })
            .collect();
        WorkspaceSnapshot {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            active_top_tab: self.active_top_tab,
            top_tabs,
            active_workspace: self.active_workspace,
            workspaces,
        }
    }

    fn is_pane_actively_viewed(&self, pane_id: PaneId) -> bool {
        let has_focused_gui = self
            .clients
            .values()
            .any(|c| c.kind == ClientKind::Gui && c.window_focused);
        if !has_focused_gui {
            return false;
        }
        let Some(active_ws) = self.active_workspace else {
            return false;
        };
        let Some(ws) = self.workspaces.get(&active_ws) else {
            return false;
        };
        let Some(tab) = self.tabs.get(&ws.active_tab) else {
            return false;
        };
        tab.active_pane == pane_id
    }

    fn has_event_subscribers(&self) -> bool {
        self.clients.values().any(|c| c.events_tx.is_some())
    }

    fn is_pane_in_visible_tab(&self, pane_id: PaneId) -> bool {
        let Some(active_ws) = self.active_workspace else {
            return false;
        };
        let Some(ws) = self.workspaces.get(&active_ws) else {
            return false;
        };
        let Some(tab) = self.tabs.get(&ws.active_tab) else {
            return false;
        };
        tab.layout.pane_ids().contains(&pane_id)
    }

    fn emit_active_tab_deltas(&mut self) {
        if !self.has_event_subscribers() {
            return;
        }
        let Some(ws_id) = self.active_workspace else {
            return;
        };
        let Some(active_tab) = self.workspaces.get(&ws_id).map(|w| w.active_tab) else {
            return;
        };
        let pane_ids = self
            .tabs
            .get(&active_tab)
            .map(|t| t.layout.pane_ids())
            .unwrap_or_default();
        let mut deltas = Vec::new();
        for pid in pane_ids {
            if let Some(pane) = self.panes.get_mut(&pid)
                && let Some(delta) = pane.terminal.take_screen_delta(false)
            {
                deltas.push(delta);
            }
        }
        for delta in deltas {
            self.broadcast(ServerEvent::ScreenDelta(delta));
        }
    }

    fn broadcast(&self, event: ServerEvent) {
        for client in self.clients.values() {
            if let Some(tx) = &client.events_tx {
                let _ = tx.send(event.clone());
            }
        }
    }
}

fn status_priority(status: AgentStatus) -> u8 {
    match status {
        AgentStatus::Idle => 0,
        AgentStatus::Running => 1,
        AgentStatus::Completed => 2,
        AgentStatus::WaitingInput => 3,
        AgentStatus::Error => 4,
    }
}

#[derive(Clone)]
pub struct DaemonService {
    config: Arc<DaemonConfig>,
    block_settings: DaemonBlockSettings,
    pty_backend: Arc<dyn PtyBackend>,
    notifier: Arc<dyn Notifier>,
    inner: Arc<Mutex<InnerState>>,
    snapshot_lock: Arc<Mutex<()>>,
    snapshot_seq: Arc<AtomicU64>,
    shutdown_notify: Arc<tokio::sync::Notify>,
}

impl DaemonService {
    pub fn new(
        config: DaemonConfig,
        pty_backend: Arc<dyn PtyBackend>,
        notifier: Arc<dyn Notifier>,
    ) -> Self {
        Self::new_with_block_settings(
            config,
            DaemonBlockSettings::default(),
            pty_backend,
            notifier,
        )
    }

    pub fn new_with_block_settings(
        config: DaemonConfig,
        block_settings: DaemonBlockSettings,
        pty_backend: Arc<dyn PtyBackend>,
        notifier: Arc<dyn Notifier>,
    ) -> Self {
        let svc = Self {
            config: Arc::new(config),
            block_settings,
            pty_backend,
            notifier,
            inner: Arc::new(Mutex::new(InnerState::new())),
            snapshot_lock: Arc::new(Mutex::new(())),
            snapshot_seq: Arc::new(AtomicU64::new(0)),
            shutdown_notify: Arc::new(tokio::sync::Notify::new()),
        };
        svc.spawn_process_probe_loop();
        svc
    }

    fn new_block_store(&self, pane_id: PaneId, shell_id: &str) -> BlockStore {
        BlockStore::with_limits(
            pane_id,
            shell_id,
            self.block_settings.max_blocks_per_pane,
            self.block_settings.max_lines_per_pane,
            self.block_settings.max_lines_per_block,
        )
    }

    fn spawn_process_probe_loop(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak_inner = Arc::downgrade(&self.inner);
        let shutdown = Arc::clone(&self.shutdown_notify);
        let probe_interval_ms = self.block_settings.process_probe_interval_ms.max(10);
        let probe_delay_ms = self.block_settings.process_probe_delay_ms;
        handle.spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown.notified() => break,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(probe_interval_ms)) => {}
                }
                let Some(inner) = weak_inner.upgrade() else {
                    break;
                };
                let now_ms = now_epoch_ms();
                let targets: Vec<(PaneId, u32)> = {
                    let guard = inner.lock().await;
                    if guard.shutdown_requested {
                        break;
                    }
                    guard
                        .panes
                        .values()
                        .filter_map(|pane| {
                            if pane.lifecycle != PaneLifecycle::Running {
                                return None;
                            }
                            let started_at = pane.blocks.active_started_at_ms()?;
                            if now_ms.saturating_sub(started_at) < probe_delay_ms {
                                return None;
                            }
                            let shell_pid = pane.pty.as_ref()?.shell_pid()?;
                            Some((pane.id, shell_pid))
                        })
                        .collect()
                };
                if targets.is_empty() {
                    continue;
                }
                let pids: Vec<u32> = targets.iter().map(|(_, pid)| *pid).collect();
                let probed = match tokio::task::spawn_blocking(move || probe_pane_processes(&pids))
                    .await
                {
                    Ok(map) => map,
                    Err(err) => {
                        tracing::warn!("process probe blocking task failed: {err}");
                        continue;
                    }
                };

                let mut guard = inner.lock().await;
                for (pane_id, shell_pid) in targets {
                    let telemetry = probed.get(&shell_pid).cloned();
                    let update = guard
                        .panes
                        .get_mut(&pane_id)
                        .and_then(|pane| pane.blocks.update_active_telemetry(telemetry));
                    if let Some((block_id, new_telemetry)) = update {
                        // `pane.blocks.update_active_telemetry` keeps `LivePane::info().active_block`
                        // up to date in place; broadcast only the lightweight telemetry delta event
                        // instead of a redundant full `StateChanged` snapshot.
                        guard.broadcast(ServerEvent::ProcessTelemetryUpdated {
                            pane_id,
                            block_id,
                            telemetry: new_telemetry,
                        });
                    }
                }
            }
        });
    }

    pub fn shutdown_signal(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.shutdown_notify)
    }

    pub async fn terminate_all_ptys(&self) {
        let mut guard = self.inner.lock().await;
        for pane in guard.panes.values_mut() {
            if let Some(pty) = pane.pty.take() {
                let _ = pty.kill();
            }
        }
    }

    pub async fn register_client(
        &self,
        kind: ClientKind,
        subscribe_events: bool,
    ) -> (ClientId, Option<mpsc::UnboundedReceiver<ServerEvent>>) {
        let mut guard = self.inner.lock().await;
        let id = ClientId(guard.next_client_id);
        guard.next_client_id += 1;
        let (tx, rx) = if subscribe_events {
            let (tx, rx) = mpsc::unbounded_channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        guard.clients.insert(
            id,
            ConnectedClient {
                kind,
                window_focused: kind == ClientKind::Gui,
                events_tx: tx,
            },
        );
        (id, rx)
    }

    pub async fn unregister_client(&self, client_id: ClientId) {
        let mut guard = self.inner.lock().await;
        guard.clients.remove(&client_id);
    }

    pub async fn save_snapshot(&self) -> Result<()> {
        let _io_guard = self.snapshot_lock.lock().await;
        let snapshot = {
            let guard = self.inner.lock().await;
            guard.build_persist_snapshot()
        };
        let json = snapshot.to_json_pretty()?;
        if let Some(parent) = self.config.snapshot_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let seq = self.snapshot_seq.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .config
            .snapshot_path
            .with_extension(format!("json.{}.{seq}.tmp", std::process::id()));
        tokio::fs::write(&tmp, json)
            .await
            .context("failed to write temp snapshot")?;
        if let Err(err) = tokio::fs::rename(&tmp, &self.config.snapshot_path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(err).context("failed to atomically replace snapshot");
        }
        Ok(())
    }

    pub async fn restore_snapshot_if_present(&self) -> Result<bool> {
        if !self.config.snapshot_path.exists() {
            return Ok(false);
        }
        let raw = tokio::fs::read_to_string(&self.config.snapshot_path).await?;
        let snapshot = WorkspaceSnapshot::from_json(&raw)?;

        let mut guard = self.inner.lock().await;
        guard.top_tab_order.clear();
        guard.top_tabs.clear();
        guard.active_top_tab = None;
        guard.workspace_order.clear();
        guard.workspaces.clear();
        guard.tabs.clear();
        guard.panes.clear();
        guard.active_workspace = snapshot.active_workspace;

        for ws_snap in snapshot.workspaces {
            let mut tab_order = Vec::new();
            for tab_snap in ws_snap.tabs {
                tab_order.push(tab_snap.id);
                for pane_snap in tab_snap.panes {
                    let mut term = TerminalEngine::new(pane_snap.id, 120, 36);
                    term.set_initial_cwd(pane_snap.cwd.clone());
                    // Refresh built-in shell profiles from the current daemon's detected shells so
                    // upgrading wmux seamlessly upgrades persisted panes' shell integration hooks
                    // (e.g. OSC 133;A/B/C/D & ZDOTDIR) instead of staying stuck on old snapshot args.
                    let shell = self
                        .config
                        .shells
                        .iter()
                        .find(|s| s.id == pane_snap.shell.id)
                        .cloned()
                        .unwrap_or(pane_snap.shell);
                    let blocks = self.new_block_store(pane_snap.id, &shell.id);
                    guard.panes.insert(
                        pane_snap.id,
                        LivePane {
                            id: pane_snap.id,
                            tab_id: tab_snap.id,
                            workspace_id: ws_snap.id,
                            title: pane_snap.title,
                            shell,
                            lifecycle: PaneLifecycle::Dormant,
                            agent_status: AgentStatus::Idle,
                            status_message: None,
                            unread: false,
                            coalesce_scheduled: false,
                            terminal: term,
                            blocks,
                            pty: None,
                        },
                    );
                }
                guard.tabs.insert(
                    tab_snap.id,
                    LiveTab {
                        id: tab_snap.id,
                        workspace_id: ws_snap.id,
                        title: tab_snap.title,
                        active_pane: tab_snap.active_pane,
                        layout: tab_snap.layout,
                    },
                );
            }
            guard.workspace_order.push(ws_snap.id);
            guard.workspaces.insert(
                ws_snap.id,
                LiveWorkspace {
                    id: ws_snap.id,
                    name: ws_snap.name,
                    active_tab: ws_snap.active_tab,
                    tab_order,
                    git: None,
                },
            );
        }

        // Restore independent top-level tabs, or migrate legacy snapshots without `top_tabs`.
        let mut assigned_ws = std::collections::HashSet::new();
        for tt_snap in snapshot.top_tabs {
            let valid_ws: Vec<WorkspaceId> = tt_snap
                .workspace_ids
                .into_iter()
                .filter(|wid| guard.workspaces.contains_key(wid) && assigned_ws.insert(*wid))
                .collect();
            if valid_ws.is_empty() {
                continue;
            }
            let active_ws = tt_snap
                .active_workspace
                .filter(|wid| valid_ws.contains(wid))
                .or_else(|| valid_ws.first().copied());
            guard.top_tab_order.push(tt_snap.id);
            guard.top_tabs.insert(
                tt_snap.id,
                LiveTopTab {
                    id: tt_snap.id,
                    title: tt_snap.title,
                    active_workspace: active_ws,
                    workspace_order: valid_ws,
                },
            );
        }

        // Attach any workspaces not referenced by `top_tabs` (including legacy snapshots).
        let orphans: Vec<WorkspaceId> = guard
            .workspace_order
            .iter()
            .copied()
            .filter(|wid| !assigned_ws.contains(wid))
            .collect();
        if !orphans.is_empty() {
            if let Some(&first_top_id) = guard.top_tab_order.first() {
                if let Some(tt) = guard.top_tabs.get_mut(&first_top_id) {
                    tt.workspace_order.extend(orphans);
                }
            } else {
                let top_id = TabId::new();
                let active_ws = snapshot
                    .active_workspace
                    .filter(|wid| orphans.contains(wid))
                    .or_else(|| orphans.first().copied());
                guard.top_tab_order.push(top_id);
                guard.top_tabs.insert(
                    top_id,
                    LiveTopTab {
                        id: top_id,
                        title: "main".to_string(),
                        active_workspace: active_ws,
                        workspace_order: orphans,
                    },
                );
            }
        }

        if let Some(top_id) = snapshot
            .active_top_tab
            .filter(|tid| guard.top_tabs.contains_key(tid))
        {
            guard.active_top_tab = Some(top_id);
        } else if let Some(active_ws) = guard.active_workspace {
            guard.active_top_tab = guard
                .find_top_tab_for_workspace(active_ws)
                .or_else(|| guard.top_tab_order.first().copied());
        } else {
            guard.active_top_tab = guard.top_tab_order.first().copied();
        }

        if let Some(top_id) = guard.active_top_tab
            && let Some(tt) = guard.top_tabs.get(&top_id)
        {
            let active_ws = guard
                .active_workspace
                .filter(|wid| tt.workspace_order.contains(wid))
                .or(tt.active_workspace)
                .or_else(|| tt.workspace_order.first().copied());
            guard.active_workspace = active_ws;
            if let Some(tt_mut) = guard.top_tabs.get_mut(&top_id) {
                tt_mut.active_workspace = active_ws;
            }
        }
        Ok(true)
    }

    pub async fn focus_pane_from_toast(
        &self,
        workspace_id: WorkspaceId,
        tab_id: TabId,
        pane_id: PaneId,
    ) {
        let mut guard = self.inner.lock().await;
        if let Some(ws) = guard.workspaces.get_mut(&workspace_id) {
            if ws.tab_order.contains(&tab_id) {
                ws.active_tab = tab_id;
            }
            guard.sync_focus_to_workspace(workspace_id);
        }
        if let Some(tab) = guard.tabs.get_mut(&tab_id) {
            tab.active_pane = pane_id;
        }
        if let Some(pane) = guard.panes.get_mut(&pane_id) {
            pane.unread = false;
        }
        let state = guard.state_snapshot();
        guard.broadcast(ServerEvent::StateChanged(state));
        guard.emit_active_tab_deltas();
        guard.broadcast(ServerEvent::ActivatePane {
            workspace_id,
            tab_id,
            pane_id,
        });
    }

    fn resolve_shell(&self, profile_id: Option<&str>) -> ShellProfile {
        if let Some(id) = profile_id
            && let Some(found) = self.config.shells.iter().find(|s| s.id == id)
        {
            return found.clone();
        }
        self.config
            .shells
            .first()
            .cloned()
            .unwrap_or_else(ShellProfile::default_windows)
    }

    fn spawn_pty_into_pane(&self, pane: &mut LivePane) -> Result<()> {
        let req = PtySpawnRequest {
            workspace_id: pane.workspace_id,
            tab_id: pane.tab_id,
            pane_id: pane.id,
            pipe_name: self.config.pipe_name.clone(),
            shell: pane.shell.clone(),
            cwd: pane.terminal.cwd().map(|s| s.to_string()),
            cols: pane.terminal.cols(),
            rows: pane.terminal.rows(),
        };
        let (handle, mut rx) = self.pty_backend.spawn(req)?;
        pane.pty = Some(handle);
        pane.lifecycle = PaneLifecycle::Running;

        let pane_id = pane.id;
        let service = self.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                match ev {
                    PtyEvent::Output(bytes) => {
                        service.handle_pty_output(pane_id, &bytes).await;
                    }
                    PtyEvent::Exited(code) => {
                        service.handle_pty_exited(pane_id, code).await;
                        break;
                    }
                }
            }
        });
        Ok(())
    }

    async fn ensure_workspace_awake(&self, workspace_id: WorkspaceId) {
        let mut to_probe = Vec::new();
        {
            let mut guard = self.inner.lock().await;
            let Some(ws) = guard.workspaces.get(&workspace_id) else {
                return;
            };
            let active_tab = ws.active_tab;
            let pane_ids = guard
                .tabs
                .get(&active_tab)
                .map(|t| t.layout.pane_ids())
                .unwrap_or_default();
            for pid in pane_ids {
                if let Some(pane) = guard.panes.get_mut(&pid)
                    && pane.lifecycle == PaneLifecycle::Dormant
                {
                    if let Err(err) = self.spawn_pty_into_pane(pane) {
                        tracing::error!("failed to wake dormant pane {}: {err:#}", pid);
                    } else if let Some(cwd) = pane.terminal.cwd().map(|s| s.to_string()) {
                        to_probe.push((workspace_id, cwd));
                    }
                }
            }
        }
        for (ws_id, cwd) in to_probe {
            self.spawn_git_probe(ws_id, cwd);
        }
    }

    async fn ensure_pane_awake(&self, pane_id: PaneId) {
        let mut guard = self.inner.lock().await;
        if let Some(pane) = guard.panes.get_mut(&pane_id)
            && pane.lifecycle == PaneLifecycle::Dormant
        {
            let _ = self.spawn_pty_into_pane(pane);
        }
    }

    fn spawn_git_probe(&self, workspace_id: WorkspaceId, cwd: String) {
        let service = self.clone();
        tokio::spawn(async move {
            let (my_gen, should_debounce) = {
                let mut guard = service.inner.lock().await;
                let has_prev = guard
                    .workspaces
                    .get(&workspace_id)
                    .is_some_and(|w| w.git.is_some());
                let entry = guard.git_probe_gen.entry(workspace_id).or_insert(0);
                *entry = entry.wrapping_add(1);
                (*entry, has_prev)
            };
            // Coalesce bursts of OSC 7 / CommandFinished signals (e.g. rapid commands or git checkout)
            // so we never spawn overlapping git subprocesses against the same repository.
            if should_debounce {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                let guard = service.inner.lock().await;
                if guard.git_probe_gen.get(&workspace_id).copied() != Some(my_gen) {
                    return;
                }
            }
            let git = probe_git_info(&cwd).await;
            let mut guard = service.inner.lock().await;
            if guard.git_probe_gen.get(&workspace_id).copied() != Some(my_gen) {
                return;
            }
            if let Some(ws) = guard.workspaces.get_mut(&workspace_id)
                && ws.git != git
            {
                ws.git = git;
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state));
            }
        });
    }

    async fn handle_pty_output(&self, pane_id: PaneId, bytes: &[u8]) {
        let mut git_probe_target: Option<(WorkspaceId, String)> = None;
        let mut cwd_actually_changed = false;
        let mut toast_to_send: Option<NotificationRecord> = None;
        let mut schedule_coalesce = false;

        {
            let mut guard = self.inner.lock().await;
            let actively_viewed = guard.is_pane_actively_viewed(pane_id);
            let (ws_id, tab_id, prev_cwd, signals, block_mutations) = {
                let Some(ws_id) = guard.panes.get(&pane_id).map(|p| p.workspace_id) else {
                    return;
                };
                let git_branch = guard
                    .workspaces
                    .get(&ws_id)
                    .and_then(|w| w.git.as_ref().map(|g| g.branch.clone()));
                let Some(pane) = guard.panes.get_mut(&pane_id) else {
                    return;
                };
                let prev_cwd = pane.terminal.cwd().map(|s| s.to_string());
                let mut block_mutations = Vec::new();
                let blocks = &mut pane.blocks;
                let signals = pane.terminal.feed_with_hook(bytes, |term, sig| {
                    block_mutations.extend(blocks.on_signal(term, sig, git_branch.as_deref()));
                });
                blocks.observe_alt_screen(&pane.terminal);
                let active_row = blocks.compute_active_start_row(&pane.terminal);
                pane.terminal.set_active_start_row(active_row);
                (
                    pane.workspace_id,
                    pane.tab_id,
                    prev_cwd,
                    signals,
                    block_mutations,
                )
            };

            let mut state_dirty = !block_mutations.is_empty();
            for block in block_mutations {
                let ev = fit_block_upserted_event_to_budget(
                    pane_id,
                    block,
                    self.block_settings.max_ipc_frame_bytes,
                );
                guard.broadcast(ev);
            }
            for signal in signals {
                match signal {
                    TerminalSignal::TitleChanged(_) => {
                        state_dirty = true;
                    }
                    TerminalSignal::CwdChanged(cwd) => {
                        if prev_cwd.as_deref() != Some(cwd.as_str()) {
                            cwd_actually_changed = true;
                            state_dirty = true;
                        }
                        git_probe_target = Some((ws_id, cwd));
                    }
                    TerminalSignal::PromptStarted | TerminalSignal::CommandInputStarted => {}
                    TerminalSignal::CommandStarted { .. } => {
                        if let Some(pane) = guard.panes.get_mut(&pane_id) {
                            pane.agent_status = AgentStatus::Running;
                            state_dirty = true;
                        }
                    }
                    TerminalSignal::CommandFinished { exit_code } => {
                        let pane_cwd = if let Some(pane) = guard.panes.get_mut(&pane_id) {
                            pane.agent_status = match exit_code {
                                Some(0) | None => AgentStatus::Completed,
                                Some(_) => AgentStatus::Error,
                            };
                            if !actively_viewed {
                                pane.unread = true;
                            }
                            state_dirty = true;
                            pane.terminal.cwd().map(|s| s.to_string())
                        } else {
                            None
                        };
                        if git_probe_target.is_none()
                            && let Some(cwd) = pane_cwd
                        {
                            git_probe_target = Some((ws_id, cwd));
                        }
                        guard.broadcast(ServerEvent::PaneCommandFinished { pane_id, exit_code });
                    }
                    TerminalSignal::Notification { title, body } => {
                        let ws_name = guard
                            .workspaces
                            .get(&ws_id)
                            .map(|w| w.name.clone())
                            .unwrap_or_else(|| "wmux".to_string());
                        if let Some(pane) = guard.panes.get_mut(&pane_id) {
                            if !actively_viewed {
                                pane.unread = true;
                            }
                            pane.status_message = Some(body.clone());
                            state_dirty = true;
                        }
                        let record = NotificationRecord {
                            workspace_id: ws_id,
                            tab_id,
                            pane_id,
                            title: title.unwrap_or(ws_name),
                            body,
                            status: None,
                        };
                        guard.broadcast(ServerEvent::Notification(record.clone()));
                        if !actively_viewed {
                            toast_to_send = Some(record);
                        }
                    }
                    TerminalSignal::Bell => {
                        if !actively_viewed
                            && let Some(pane) = guard.panes.get_mut(&pane_id)
                        {
                            pane.unread = true;
                            state_dirty = true;
                        }
                    }
                    TerminalSignal::PtyWrite(reply) => {
                        if let Some(pane) = guard.panes.get(&pane_id)
                            && let Some(pty) = &pane.pty
                            && let Err(err) = pty.write(reply.as_bytes())
                        {
                            tracing::warn!(
                                "failed to write terminal reply to PTY for pane {pane_id}: {err:#}"
                            );
                        }
                    }
                }
            }

            if guard.is_pane_in_visible_tab(pane_id)
                && guard.has_event_subscribers()
                && let Some(pane) = guard.panes.get_mut(&pane_id)
                && !pane.coalesce_scheduled
            {
                pane.coalesce_scheduled = true;
                schedule_coalesce = true;
            }

            if state_dirty {
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state));
            }
        }

        if schedule_coalesce {
            let service = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                service.flush_coalesced_screen(pane_id).await;
            });
        }

        if let Some((ws_id, cwd)) = git_probe_target {
            self.spawn_git_probe(ws_id, cwd);
        }
        if cwd_actually_changed {
            let _ = self.save_snapshot().await;
        }
        if let Some(record) = toast_to_send {
            self.notifier.notify(&record);
        }
    }

    async fn flush_coalesced_screen(&self, pane_id: PaneId) {
        let mut guard = self.inner.lock().await;
        let visible = guard.is_pane_in_visible_tab(pane_id) && guard.has_event_subscribers();
        let delta = if let Some(pane) = guard.panes.get_mut(&pane_id) {
            pane.coalesce_scheduled = false;
            if visible {
                pane.terminal.take_screen_delta(false)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(delta) = delta {
            guard.broadcast(ServerEvent::ScreenDelta(delta));
        }
    }

    async fn handle_pty_exited(&self, pane_id: PaneId, code: Option<i32>) {
        let mut guard = self.inner.lock().await;
        let visible = guard.is_pane_in_visible_tab(pane_id) && guard.has_event_subscribers();
        let mut exit_delta = None;
        if let Some(pane) = guard.panes.get_mut(&pane_id) {
            pane.lifecycle = PaneLifecycle::Exited { code };
            pane.pty = None;
            pane.coalesce_scheduled = false;
            if visible {
                exit_delta = pane.terminal.take_screen_delta(false);
            }
        }
        if let Some(delta) = exit_delta {
            guard.broadcast(ServerEvent::ScreenDelta(delta));
        }
        if guard.panes.contains_key(&pane_id) {
            let state = guard.state_snapshot();
            guard.broadcast(ServerEvent::StateChanged(state));
        }
    }

    pub async fn handle_request(
        &self,
        client_id: ClientId,
        request: ClientRequest,
    ) -> ServerResponse {
        let mut persist_needed = false;
        let mut git_probe: Option<(WorkspaceId, String)> = None;
        let mut toast: Option<NotificationRecord> = None;

        let response = match request {
            ClientRequest::Hello {
                client_kind,
                subscribe_events: _,
            } => {
                let mut guard = self.inner.lock().await;
                if let Some(client) = guard.clients.get_mut(&client_id) {
                    client.kind = client_kind;
                    client.window_focused = client_kind == ClientKind::Gui;
                }
                ServerResponse::State(guard.state_snapshot())
            }
            ClientRequest::Ping => ServerResponse::Pong,
            ClientRequest::GetState => {
                let guard = self.inner.lock().await;
                ServerResponse::State(guard.state_snapshot())
            }
            ClientRequest::ListShellProfiles => ServerResponse::ShellProfiles {
                profiles: self.config.shells.clone(),
            },
            ClientRequest::CreateWorkspace {
                name,
                cwd,
                shell_profile_id,
            } => {
                let shell = self.resolve_shell(shell_profile_id.as_deref());
                let explicit_cwd = cwd
                    .map(|c| c.trim().to_string())
                    .filter(|c| !c.is_empty());
                let ws_id = WorkspaceId::new();
                let tab_id = TabId::new();
                let pane_id = PaneId::new();

                let mut guard = self.inner.lock().await;
                let inherited_cwd = guard
                    .active_workspace
                    .and_then(|id| guard.build_workspace_info(id))
                    .and_then(|w| w.cwd)
                    .or_else(|| {
                        guard
                            .workspace_order
                            .first()
                            .copied()
                            .and_then(|id| guard.build_workspace_info(id))
                            .and_then(|w| w.cwd)
                    });
                let resolved_cwd = explicit_cwd
                    .or(inherited_cwd)
                    .or_else(|| {
                        dirs::home_dir().map(|p| p.to_string_lossy().into_owned())
                    })
                    .or_else(|| {
                        std::env::current_dir()
                            .ok()
                            .map(|p| p.to_string_lossy().into_owned())
                    });
                let explicit_name = name
                    .map(|n| n.trim().to_string())
                    .filter(|n| !n.is_empty());
                let target_top_id = guard
                    .active_top_tab
                    .filter(|tid| guard.top_tabs.contains_key(tid));
                let ws_name = explicit_name.unwrap_or_else(|| {
                    let base = folder_display_name(
                        resolved_cwd.as_deref(),
                        format!("workspace-{}", guard.workspace_order.len() + 1),
                    );
                    guard.unique_workspace_name_in_tab(target_top_id, &base)
                });

                let (init_cols, init_rows) = guard.default_pane_size;
                let mut term = TerminalEngine::new(pane_id, init_cols, init_rows);
                term.set_initial_cwd(resolved_cwd.clone());
                let blocks = self.new_block_store(pane_id, &shell.id);
                let mut pane = LivePane {
                    id: pane_id,
                    tab_id,
                    workspace_id: ws_id,
                    title: shell.name.clone(),
                    shell,
                    lifecycle: PaneLifecycle::Dormant,
                    agent_status: AgentStatus::Idle,
                    status_message: None,
                    unread: false,
                    coalesce_scheduled: false,
                    terminal: term,
                    blocks,
                    pty: None,
                };
                if let Err(err) = self.spawn_pty_into_pane(&mut pane) {
                    return ServerResponse::Error {
                        code: "spawn_failed".to_string(),
                        message: format!("{err:#}"),
                    };
                }
                let pane_info = pane.info();
                guard.panes.insert(pane_id, pane);
                guard.tabs.insert(
                    tab_id,
                    LiveTab {
                        id: tab_id,
                        workspace_id: ws_id,
                        title: "main".to_string(),
                        active_pane: pane_id,
                        layout: SplitTree::single(pane_id),
                    },
                );
                guard.workspace_order.push(ws_id);
                guard.workspaces.insert(
                    ws_id,
                    LiveWorkspace {
                        id: ws_id,
                        name: ws_name,
                        active_tab: tab_id,
                        tab_order: vec![tab_id],
                        git: None,
                    },
                );
                if let Some(top_id) = guard
                    .active_top_tab
                    .filter(|tid| guard.top_tabs.contains_key(tid))
                {
                    if let Some(tt) = guard.top_tabs.get_mut(&top_id) {
                        tt.workspace_order.push(ws_id);
                        tt.active_workspace = Some(ws_id);
                    }
                } else {
                    let top_id = TabId::new();
                    let top_title = guard.next_auto_top_tab_title();
                    guard.top_tab_order.push(top_id);
                    guard.top_tabs.insert(
                        top_id,
                        LiveTopTab {
                            id: top_id,
                            title: top_title,
                            active_workspace: Some(ws_id),
                            workspace_order: vec![ws_id],
                        },
                    );
                    guard.active_top_tab = Some(top_id);
                }
                guard.active_workspace = Some(ws_id);
                let ws_info = guard.build_workspace_info(ws_id).unwrap();
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state));
                persist_needed = true;
                if let Some(c) = resolved_cwd {
                    git_probe = Some((ws_id, c));
                }
                ServerResponse::WorkspaceCreated {
                    workspace: ws_info,
                    pane: pane_info,
                }
            }
            ClientRequest::RenameWorkspace { workspace_id, name } => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return ServerResponse::Error {
                        code: "invalid_name".to_string(),
                        message: "workspace name cannot be empty".to_string(),
                    };
                }
                let mut guard = self.inner.lock().await;
                if let Some(ws) = guard.workspaces.get_mut(&workspace_id) {
                    ws.name = trimmed.to_string();
                    let state = guard.state_snapshot();
                    guard.broadcast(ServerEvent::StateChanged(state));
                    persist_needed = true;
                    ServerResponse::Ack
                } else {
                    err_not_found("workspace")
                }
            }
            ClientRequest::FocusWorkspace { workspace_id } => {
                let found = {
                    let mut guard = self.inner.lock().await;
                    if guard.workspaces.contains_key(&workspace_id) {
                        guard.sync_focus_to_workspace(workspace_id);
                        if let Some(active_pane) = guard
                            .workspaces
                            .get(&workspace_id)
                            .and_then(|w| guard.tabs.get(&w.active_tab))
                            .map(|t| t.active_pane)
                            && let Some(p) = guard.panes.get_mut(&active_pane)
                        {
                            p.unread = false;
                        }
                        true
                    } else {
                        false
                    }
                };
                if !found {
                    return err_not_found("workspace");
                }
                self.ensure_workspace_awake(workspace_id).await;
                let mut guard = self.inner.lock().await;
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state.clone()));
                guard.emit_active_tab_deltas();
                persist_needed = true;
                ServerResponse::State(state)
            }
            ClientRequest::CloseWorkspace { workspace_id } => {
                let next_active_ws = {
                    let mut guard = self.inner.lock().await;
                    let Some(ws) = guard.workspaces.remove(&workspace_id) else {
                        return err_not_found("workspace");
                    };
                    guard.git_probe_gen.remove(&workspace_id);
                    guard.workspace_order.retain(|id| *id != workspace_id);
                    for tid in ws.tab_order {
                        if let Some(tab) = guard.tabs.remove(&tid) {
                            for pid in tab.layout.pane_ids() {
                                if let Some(pane) = guard.panes.remove(&pid)
                                    && let Some(pty) = pane.pty
                                {
                                    let _ = pty.kill();
                                }
                            }
                        }
                    }
                    guard.detach_workspace_from_top_tabs(workspace_id);
                    guard.active_workspace
                };
                if let Some(ws_id) = next_active_ws {
                    self.ensure_workspace_awake(ws_id).await;
                }
                let mut guard = self.inner.lock().await;
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state));
                guard.emit_active_tab_deltas();
                persist_needed = true;
                ServerResponse::Ack
            }
            ClientRequest::ReorderTopTab {
                tab_id,
                target_index,
            } => {
                let mut guard = self.inner.lock().await;
                let Some(cur_pos) = guard.top_tab_order.iter().position(|id| *id == tab_id) else {
                    return err_not_found("tab");
                };
                let item = guard.top_tab_order.remove(cur_pos);
                let dst = target_index.min(guard.top_tab_order.len());
                guard.top_tab_order.insert(dst, item);
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state.clone()));
                persist_needed = true;
                ServerResponse::State(state)
            }
            ClientRequest::ReorderWorkspace {
                top_tab_id,
                workspace_id,
                target_index,
            } => {
                let mut guard = self.inner.lock().await;
                if !guard.workspaces.contains_key(&workspace_id) {
                    return err_not_found("workspace");
                }
                let resolved_top = top_tab_id
                    .filter(|tid| {
                        guard
                            .top_tabs
                            .get(tid)
                            .is_some_and(|tt| tt.workspace_order.contains(&workspace_id))
                    })
                    .or_else(|| guard.find_top_tab_for_workspace(workspace_id));
                if let Some(tid) = resolved_top
                    && let Some(tt) = guard.top_tabs.get_mut(&tid)
                    && let Some(cur_pos) = tt.workspace_order.iter().position(|id| *id == workspace_id)
                {
                    let item = tt.workspace_order.remove(cur_pos);
                    let dst = target_index.min(tt.workspace_order.len());
                    tt.workspace_order.insert(dst, item);
                } else if let Some(cur_pos) = guard
                    .workspace_order
                    .iter()
                    .position(|id| *id == workspace_id)
                {
                    let item = guard.workspace_order.remove(cur_pos);
                    let dst = target_index.min(guard.workspace_order.len());
                    guard.workspace_order.insert(dst, item);
                }
                // Sync global workspace_order with top_tabs order for clean snapshot serialization.
                let mut synced = Vec::with_capacity(guard.workspace_order.len());
                for tid in &guard.top_tab_order {
                    if let Some(tt) = guard.top_tabs.get(tid) {
                        for wid in &tt.workspace_order {
                            if !synced.contains(wid) {
                                synced.push(*wid);
                            }
                        }
                    }
                }
                for wid in &guard.workspace_order {
                    if !synced.contains(wid) {
                        synced.push(*wid);
                    }
                }
                guard.workspace_order = synced;

                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state.clone()));
                persist_needed = true;
                ServerResponse::State(state)
            }
            ClientRequest::CreateTab {
                workspace_id,
                title,
                cwd,
                shell_profile_id,
            } => {
                let shell = self.resolve_shell(shell_profile_id.as_deref());
                let explicit_cwd = cwd
                    .map(|c| c.trim().to_string())
                    .filter(|c| !c.is_empty());
                let explicit_title = title
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty());

                let mut guard = self.inner.lock().await;
                if let Some(source_ws) = workspace_id
                    && !guard.workspaces.contains_key(&source_ws)
                {
                    return err_not_found("workspace");
                }
                let inherited_cwd = workspace_id
                    .or(guard.active_workspace)
                    .and_then(|wid| guard.build_workspace_info(wid))
                    .and_then(|w| w.cwd)
                    .or_else(|| {
                        guard
                            .workspace_order
                            .first()
                            .copied()
                            .and_then(|wid| guard.build_workspace_info(wid))
                            .and_then(|w| w.cwd)
                    });
                let resolved_cwd = explicit_cwd
                    .or(inherited_cwd)
                    .or_else(|| {
                        dirs::home_dir().map(|p| p.to_string_lossy().into_owned())
                    })
                    .or_else(|| {
                        std::env::current_dir()
                            .ok()
                            .map(|p| p.to_string_lossy().into_owned())
                    });

                let top_tab_id = TabId::new();
                let ws_id = WorkspaceId::new();
                let inner_tab_id = TabId::new();
                let pane_id = PaneId::new();

                let top_tab_title = explicit_title.unwrap_or_else(|| guard.next_auto_top_tab_title());
                let ws_name = folder_display_name(
                    resolved_cwd.as_deref(),
                    format!("workspace-{}", guard.workspace_order.len() + 1),
                );

                let (init_cols, init_rows) = guard.default_pane_size;
                let mut term = TerminalEngine::new(pane_id, init_cols, init_rows);
                term.set_initial_cwd(resolved_cwd.clone());
                let blocks = self.new_block_store(pane_id, &shell.id);
                let mut pane = LivePane {
                    id: pane_id,
                    tab_id: inner_tab_id,
                    workspace_id: ws_id,
                    title: shell.name.clone(),
                    shell,
                    lifecycle: PaneLifecycle::Dormant,
                    agent_status: AgentStatus::Idle,
                    status_message: None,
                    unread: false,
                    coalesce_scheduled: false,
                    terminal: term,
                    blocks,
                    pty: None,
                };
                if let Err(err) = self.spawn_pty_into_pane(&mut pane) {
                    return ServerResponse::Error {
                        code: "spawn_failed".to_string(),
                        message: format!("{err:#}"),
                    };
                }
                let pane_info = pane.info();
                guard.panes.insert(pane_id, pane);
                guard.tabs.insert(
                    inner_tab_id,
                    LiveTab {
                        id: inner_tab_id,
                        workspace_id: ws_id,
                        title: top_tab_title.clone(),
                        active_pane: pane_id,
                        layout: SplitTree::single(pane_id),
                    },
                );
                guard.workspace_order.push(ws_id);
                guard.workspaces.insert(
                    ws_id,
                    LiveWorkspace {
                        id: ws_id,
                        name: ws_name,
                        active_tab: inner_tab_id,
                        tab_order: vec![inner_tab_id],
                        git: None,
                    },
                );
                guard.top_tab_order.push(top_tab_id);
                guard.top_tabs.insert(
                    top_tab_id,
                    LiveTopTab {
                        id: top_tab_id,
                        title: top_tab_title.clone(),
                        active_workspace: Some(ws_id),
                        workspace_order: vec![ws_id],
                    },
                );
                guard.active_top_tab = Some(top_tab_id);
                guard.active_workspace = Some(ws_id);

                let tab_info = TabInfo {
                    id: top_tab_id,
                    workspace_id: ws_id,
                    title: top_tab_title,
                    active_pane: pane_id,
                    layout: SplitTree::single(pane_id),
                };
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state));
                persist_needed = true;
                if let Some(c) = resolved_cwd {
                    git_probe = Some((ws_id, c));
                }
                ServerResponse::TabCreated {
                    tab: tab_info,
                    pane: pane_info,
                }
            }
            ClientRequest::RenameTab { tab_id, title } => {
                let trimmed = title.trim();
                if trimmed.is_empty() {
                    return ServerResponse::Error {
                        code: "invalid_name".to_string(),
                        message: "tab title cannot be empty".to_string(),
                    };
                }
                let mut guard = self.inner.lock().await;
                if let Some(top_tab) = guard.top_tabs.get_mut(&tab_id) {
                    top_tab.title = trimmed.to_string();
                    let state = guard.state_snapshot();
                    guard.broadcast(ServerEvent::StateChanged(state));
                    persist_needed = true;
                    ServerResponse::Ack
                } else if let Some(tab) = guard.tabs.get_mut(&tab_id) {
                    tab.title = trimmed.to_string();
                    let state = guard.state_snapshot();
                    guard.broadcast(ServerEvent::StateChanged(state));
                    persist_needed = true;
                    ServerResponse::Ack
                } else {
                    err_not_found("tab")
                }
            }
            ClientRequest::FocusTab {
                workspace_id,
                tab_id,
            } => {
                let target_ws_to_wake = {
                    let mut guard = self.inner.lock().await;
                    if guard.top_tabs.contains_key(&tab_id) {
                        let target_ws = guard
                            .top_tabs
                            .get(&tab_id)
                            .and_then(|tt| {
                                tt.active_workspace
                                    .filter(|wid| guard.workspaces.contains_key(wid))
                                    .or_else(|| tt.workspace_order.first().copied())
                            });
                        guard.active_top_tab = Some(tab_id);
                        guard.active_workspace = target_ws;
                        if let Some(tt) = guard.top_tabs.get_mut(&tab_id) {
                            tt.active_workspace = target_ws;
                        }
                        if let Some(ws_id) = target_ws
                            && let Some(active_pane) = guard
                                .workspaces
                                .get(&ws_id)
                                .and_then(|w| guard.tabs.get(&w.active_tab))
                                .map(|t| t.active_pane)
                            && let Some(p) = guard.panes.get_mut(&active_pane)
                        {
                            p.unread = false;
                        }
                        Some(target_ws)
                    } else if let Some(ws_id) = workspace_id
                        && let Some(ws) = guard.workspaces.get_mut(&ws_id)
                        && ws.tab_order.contains(&tab_id)
                    {
                        ws.active_tab = tab_id;
                        guard.sync_focus_to_workspace(ws_id);
                        if let Some(active_pane) = guard.tabs.get(&tab_id).map(|t| t.active_pane)
                            && let Some(p) = guard.panes.get_mut(&active_pane)
                        {
                            p.unread = false;
                        }
                        Some(Some(ws_id))
                    } else {
                        None
                    }
                };
                let Some(maybe_ws_id) = target_ws_to_wake else {
                    return err_not_found("tab");
                };
                if let Some(ws_id) = maybe_ws_id {
                    self.ensure_workspace_awake(ws_id).await;
                }
                let mut guard = self.inner.lock().await;
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state.clone()));
                guard.emit_active_tab_deltas();
                persist_needed = true;
                ServerResponse::State(state)
            }
            ClientRequest::CloseTab { tab_id } => {
                let next_active_ws = {
                    let mut guard = self.inner.lock().await;
                    if let Some(top_tab) = guard.top_tabs.remove(&tab_id) {
                        let old_idx = guard.top_tab_order.iter().position(|id| *id == tab_id);
                        guard.top_tab_order.retain(|id| *id != tab_id);
                        for ws_id in top_tab.workspace_order {
                            guard.workspace_order.retain(|id| *id != ws_id);
                            if let Some(ws) = guard.workspaces.remove(&ws_id) {
                                for tid in ws.tab_order {
                                    if let Some(tab) = guard.tabs.remove(&tid) {
                                        for pid in tab.layout.pane_ids() {
                                            if let Some(pane) = guard.panes.remove(&pid)
                                                && let Some(pty) = pane.pty
                                            {
                                                let _ = pty.kill();
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if guard.active_top_tab == Some(tab_id) {
                            let next_top = if guard.top_tab_order.is_empty() {
                                None
                            } else {
                                let pick = old_idx
                                    .map(|i| i.saturating_sub(1).min(guard.top_tab_order.len() - 1))
                                    .unwrap_or(0);
                                guard.top_tab_order.get(pick).copied()
                            };
                            guard.active_top_tab = next_top;
                            guard.active_workspace = next_top.and_then(|tid| {
                                guard.top_tabs.get(&tid).and_then(|tt| {
                                    tt.active_workspace
                                        .or_else(|| tt.workspace_order.first().copied())
                                })
                            });
                        }
                        guard.active_workspace
                    } else if let Some(tab) = guard.tabs.remove(&tab_id) {
                        for pid in tab.layout.pane_ids() {
                            if let Some(pane) = guard.panes.remove(&pid)
                                && let Some(pty) = pane.pty
                            {
                                let _ = pty.kill();
                            }
                        }
                        let mut empty_ws = false;
                        if let Some(ws) = guard.workspaces.get_mut(&tab.workspace_id) {
                            ws.tab_order.retain(|id| *id != tab_id);
                            if let Some(&first) = ws.tab_order.first() {
                                if ws.active_tab == tab_id {
                                    ws.active_tab = first;
                                }
                            } else {
                                empty_ws = true;
                            }
                        }
                        if empty_ws {
                            guard.workspaces.remove(&tab.workspace_id);
                            guard.workspace_order.retain(|id| *id != tab.workspace_id);
                            guard.detach_workspace_from_top_tabs(tab.workspace_id);
                        }
                        guard.active_workspace
                    } else {
                        return err_not_found("tab");
                    }
                };
                if let Some(ws_id) = next_active_ws {
                    self.ensure_workspace_awake(ws_id).await;
                }
                let mut guard = self.inner.lock().await;
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state));
                guard.emit_active_tab_deltas();
                persist_needed = true;
                ServerResponse::Ack
            }
            ClientRequest::SplitPane {
                pane_id,
                axis,
                cwd,
                shell_profile_id,
            } => {
                let mut guard = self.inner.lock().await;
                let Some((ws_id, tab_id, inherited_cwd, inherited_shell, parent_cols, parent_rows)) =
                    guard.panes.get(&pane_id).map(|p| {
                        (
                            p.workspace_id,
                            p.tab_id,
                            p.terminal.cwd().map(|s| s.to_string()),
                            p.shell.clone(),
                            p.terminal.cols(),
                            p.terminal.rows(),
                        )
                    })
                else {
                    return err_not_found("pane");
                };

                let shell = match shell_profile_id.as_deref() {
                    Some(id) => self.resolve_shell(Some(id)),
                    None => inherited_shell,
                };
                let (split_cols, split_rows) = match axis {
                    SplitAxis::Horizontal => ((parent_cols / 2).max(4), parent_rows.max(2)),
                    SplitAxis::Vertical => (parent_cols.max(4), (parent_rows / 2).max(2)),
                };
                let new_pane_id = PaneId::new();
                let mut term = TerminalEngine::new(new_pane_id, split_cols, split_rows);
                term.set_initial_cwd(cwd.or(inherited_cwd));
                let blocks = self.new_block_store(new_pane_id, &shell.id);
                let mut new_pane = LivePane {
                    id: new_pane_id,
                    tab_id,
                    workspace_id: ws_id,
                    title: shell.name.clone(),
                    shell,
                    lifecycle: PaneLifecycle::Dormant,
                    agent_status: AgentStatus::Idle,
                    status_message: None,
                    unread: false,
                    coalesce_scheduled: false,
                    terminal: term,
                    blocks,
                    pty: None,
                };
                if let Err(err) = self.spawn_pty_into_pane(&mut new_pane) {
                    return ServerResponse::Error {
                        code: "spawn_failed".to_string(),
                        message: format!("{err:#}"),
                    };
                }
                if let Some(tab) = guard.tabs.get_mut(&tab_id) {
                    if let Err(err) = tab.layout.split(pane_id, axis, new_pane_id) {
                        return ServerResponse::Error {
                            code: "layout_error".to_string(),
                            message: err.to_string(),
                        };
                    }
                    tab.active_pane = new_pane_id;
                }
                let pane_info = new_pane.info();
                guard.panes.insert(new_pane_id, new_pane);
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state));
                persist_needed = true;
                ServerResponse::PaneCreated { pane: pane_info }
            }
            ClientRequest::ClosePane { pane_id } => {
                let next_active_ws = {
                    let mut guard = self.inner.lock().await;
                    let Some((ws_id, tab_id)) = guard
                        .panes
                        .get(&pane_id)
                        .map(|p| (p.workspace_id, p.tab_id))
                    else {
                        return err_not_found("pane");
                    };
                    if let Some(pane) = guard.panes.remove(&pane_id)
                        && let Some(pty) = pane.pty
                    {
                        let _ = pty.kill();
                    }
                    let mut close_tab = false;
                    if let Some(tab) = guard.tabs.get_mut(&tab_id) {
                        match tab.layout.close(pane_id) {
                            Ok(next_focus) => {
                                if tab.active_pane == pane_id {
                                    tab.active_pane = next_focus;
                                }
                            }
                            Err(_) => {
                                close_tab = true;
                            }
                        }
                    }
                    if close_tab {
                        guard.tabs.remove(&tab_id);
                        let mut close_ws = false;
                        if let Some(ws) = guard.workspaces.get_mut(&ws_id) {
                            ws.tab_order.retain(|id| *id != tab_id);
                            if let Some(&first) = ws.tab_order.first() {
                                if ws.active_tab == tab_id {
                                    ws.active_tab = first;
                                }
                            } else {
                                close_ws = true;
                            }
                        }
                        if close_ws {
                            guard.workspaces.remove(&ws_id);
                            guard.workspace_order.retain(|id| *id != ws_id);
                            guard.detach_workspace_from_top_tabs(ws_id);
                        }
                    }
                    guard.active_workspace
                };
                if let Some(ws_id) = next_active_ws {
                    self.ensure_workspace_awake(ws_id).await;
                }
                let mut guard = self.inner.lock().await;
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state));
                guard.emit_active_tab_deltas();
                persist_needed = true;
                ServerResponse::Ack
            }
            ClientRequest::FocusPane { pane_id } => {
                let ws_id = {
                    let mut guard = self.inner.lock().await;
                    let Some((ws_id, tab_id)) = guard
                        .panes
                        .get(&pane_id)
                        .map(|p| (p.workspace_id, p.tab_id))
                    else {
                        return err_not_found("pane");
                    };
                    guard.sync_focus_to_workspace(ws_id);
                    if let Some(ws) = guard.workspaces.get_mut(&ws_id) {
                        ws.active_tab = tab_id;
                    }
                    if let Some(tab) = guard.tabs.get_mut(&tab_id) {
                        tab.active_pane = pane_id;
                        if tab.layout.zoomed_pane.is_some_and(|z| z != pane_id) {
                            tab.layout.zoomed_pane = None;
                        }
                    }
                    if let Some(p) = guard.panes.get_mut(&pane_id) {
                        p.unread = false;
                    }
                    ws_id
                };
                self.ensure_workspace_awake(ws_id).await;
                let mut guard = self.inner.lock().await;
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state.clone()));
                guard.emit_active_tab_deltas();
                ServerResponse::State(state)
            }
            ClientRequest::SetPaneTitle { pane_id, title } => {
                let cleaned = title.trim().to_string();
                let mut guard = self.inner.lock().await;
                let Some(pane) = guard.panes.get_mut(&pane_id) else {
                    return err_not_found("pane");
                };
                if !cleaned.is_empty() {
                    pane.title = cleaned;
                }
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state));
                ServerResponse::Ack
            }
            ClientRequest::FocusDirection { tab_id, direction } => {
                let mut guard = self.inner.lock().await;
                let Some(tab) = guard.tabs.get_mut(&tab_id) else {
                    return err_not_found("tab");
                };
                if let Some(next) = tab.layout.focus_direction(tab.active_pane, direction) {
                    tab.active_pane = next;
                    if let Some(p) = guard.panes.get_mut(&next) {
                        p.unread = false;
                    }
                    let state = guard.state_snapshot();
                    guard.broadcast(ServerEvent::StateChanged(state));
                }
                ServerResponse::Ack
            }
            ClientRequest::ResizeSplit {
                tab_id,
                path,
                ratio,
            } => {
                let mut guard = self.inner.lock().await;
                let Some(tab) = guard.tabs.get_mut(&tab_id) else {
                    return err_not_found("tab");
                };
                match tab.layout.resize_split(&path, ratio) {
                    Ok(()) => {
                        let state = guard.state_snapshot();
                        guard.broadcast(ServerEvent::StateChanged(state));
                        persist_needed = true;
                        ServerResponse::Ack
                    }
                    Err(err) => ServerResponse::Error {
                        code: "layout_error".to_string(),
                        message: err.to_string(),
                    },
                }
            }
            ClientRequest::ToggleZoom { tab_id, pane_id } => {
                let mut guard = self.inner.lock().await;
                let Some(tab) = guard.tabs.get_mut(&tab_id) else {
                    return err_not_found("tab");
                };
                match tab.layout.toggle_zoom(pane_id) {
                    Ok(_) => {
                        let state = guard.state_snapshot();
                        guard.broadcast(ServerEvent::StateChanged(state));
                        ServerResponse::Ack
                    }
                    Err(err) => ServerResponse::Error {
                        code: "layout_error".to_string(),
                        message: err.to_string(),
                    },
                }
            }
            ClientRequest::ResizePane {
                pane_id,
                cols,
                rows,
            } => {
                let mut guard = self.inner.lock().await;
                let Some(tab_id) = guard.panes.get(&pane_id).map(|p| p.tab_id) else {
                    return err_not_found("pane");
                };
                let is_full_viewport = guard.tabs.get(&tab_id).is_some_and(|t| {
                    t.layout.zoomed_pane == Some(pane_id) || t.layout.pane_ids().len() == 1
                });
                if is_full_viewport && cols >= 20 && rows >= 5 {
                    guard.default_pane_size = (cols, rows);
                }
                let Some(pane) = guard.panes.get_mut(&pane_id) else {
                    return err_not_found("pane");
                };
                pane.terminal.resize(cols, rows);
                if let Some(pty) = &pane.pty {
                    let _ = pty.resize(cols, rows);
                }
                if let Some(delta) = pane.terminal.take_screen_delta(false) {
                    guard.broadcast(ServerEvent::ScreenDelta(delta));
                }
                ServerResponse::Ack
            }
            ClientRequest::SendInput { pane_id, data } => {
                self.ensure_pane_awake(pane_id).await;
                let mut guard = self.inner.lock().await;
                let mut snapped_delta = None;
                let input_mutations;
                {
                    let Some(ws_id) = guard.panes.get(&pane_id).map(|p| p.workspace_id) else {
                        return err_not_found("pane");
                    };
                    let git_branch = guard
                        .workspaces
                        .get(&ws_id)
                        .and_then(|w| w.git.as_ref().map(|g| g.branch.clone()));
                    let Some(pane) = guard.panes.get_mut(&pane_id) else {
                        return err_not_found("pane");
                    };
                    input_mutations =
                        pane.blocks
                            .on_user_input(&pane.terminal, &data, git_branch.as_deref());
                    if !input_mutations.is_empty() {
                        pane.agent_status = AgentStatus::Running;
                        let active_row = pane.blocks.compute_active_start_row(&pane.terminal);
                        pane.terminal.set_active_start_row(active_row);
                    }
                    if pane.terminal.display_offset() > 0 {
                        pane.terminal.scroll_to_bottom();
                        snapped_delta = pane.terminal.take_screen_delta(false);
                    }
                    if let Some(pty) = &pane.pty
                        && let Err(err) = pty.write(&data)
                    {
                        return ServerResponse::Error {
                            code: "pty_write_failed".to_string(),
                            message: format!("{err:#}"),
                        };
                    }
                }
                if !input_mutations.is_empty() {
                    for block in input_mutations {
                        let ev = fit_block_upserted_event_to_budget(
                            pane_id,
                            block,
                            self.block_settings.max_ipc_frame_bytes,
                        );
                        guard.broadcast(ev);
                    }
                    let state = guard.state_snapshot();
                    guard.broadcast(ServerEvent::StateChanged(state));
                }
                if let Some(delta) = snapped_delta {
                    guard.broadcast(ServerEvent::ScreenDelta(delta));
                }
                ServerResponse::Ack
            }
            ClientRequest::ScrollPane {
                pane_id,
                delta_lines,
            } => {
                let mut guard = self.inner.lock().await;
                let Some(pane) = guard.panes.get_mut(&pane_id) else {
                    return err_not_found("pane");
                };
                pane.terminal.scroll(delta_lines);
                let delta = pane.terminal.take_screen_delta(false);
                let screen = pane.terminal.snapshot_screen();
                if let Some(delta) = delta {
                    guard.broadcast(ServerEvent::ScreenDelta(delta));
                }
                ServerResponse::Screen(screen)
            }
            ClientRequest::SetScrollOffset {
                pane_id,
                display_offset,
            } => {
                let mut guard = self.inner.lock().await;
                let Some(pane) = guard.panes.get_mut(&pane_id) else {
                    return err_not_found("pane");
                };
                pane.terminal.set_display_offset(display_offset);
                let delta = pane.terminal.take_screen_delta(false);
                let screen = pane.terminal.snapshot_screen();
                if let Some(delta) = delta {
                    guard.broadcast(ServerEvent::ScreenDelta(delta));
                }
                ServerResponse::Screen(screen)
            }
            ClientRequest::SearchPane {
                pane_id,
                query,
                case_sensitive,
                use_regex,
            } => {
                let guard = self.inner.lock().await;
                let Some(pane) = guard.panes.get(&pane_id) else {
                    return err_not_found("pane");
                };
                match pane.terminal.search(&query, case_sensitive, use_regex, 2000) {
                    Ok((matches, truncated)) => ServerResponse::SearchResults {
                        pane_id,
                        matches,
                        truncated,
                        error: None,
                    },
                    Err(err) => ServerResponse::SearchResults {
                        pane_id,
                        matches: Vec::new(),
                        truncated: false,
                        error: Some(err),
                    },
                }
            }
            ClientRequest::GetScreen { pane_id } => {
                let mut guard = self.inner.lock().await;
                let Some(pane) = guard.panes.get_mut(&pane_id) else {
                    return err_not_found("pane");
                };
                ServerResponse::Screen(pane.terminal.snapshot_screen_and_sync())
            }
            ClientRequest::CapturePane { pane_id, lines } => {
                let guard = self.inner.lock().await;
                let Some(pane) = guard.panes.get(&pane_id) else {
                    return err_not_found("pane");
                };
                ServerResponse::CapturedText {
                    pane_id,
                    text: pane.terminal.capture_text(lines),
                }
            }
            ClientRequest::SetAgentStatus {
                pane_id,
                status,
                message,
            } => {
                let mut guard = self.inner.lock().await;
                let actively_viewed = guard.is_pane_actively_viewed(pane_id);
                let Some(pane) = guard.panes.get_mut(&pane_id) else {
                    return err_not_found("pane");
                };
                pane.agent_status = status;
                pane.status_message = message.clone();
                let should_alert = matches!(
                    status,
                    AgentStatus::WaitingInput | AgentStatus::Completed | AgentStatus::Error
                );
                if should_alert && !actively_viewed {
                    pane.unread = true;
                    let ws_id = pane.workspace_id;
                    let tab_id = pane.tab_id;
                    let ws_name = guard
                        .workspaces
                        .get(&ws_id)
                        .map(|w| w.name.clone())
                        .unwrap_or_else(|| "wmux".to_string());
                    let record = NotificationRecord {
                        workspace_id: ws_id,
                        tab_id,
                        pane_id,
                        title: ws_name,
                        body: message.unwrap_or_else(|| format!("Status: {status:?}")),
                        status: Some(status),
                    };
                    guard.broadcast(ServerEvent::Notification(record.clone()));
                    toast = Some(record);
                }
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state));
                ServerResponse::Ack
            }
            ClientRequest::Notify {
                pane_id,
                title,
                body,
                status,
            } => {
                let mut guard = self.inner.lock().await;
                let resolved_pane = pane_id.or_else(|| {
                    guard
                        .active_workspace
                        .and_then(|ws_id| guard.workspaces.get(&ws_id))
                        .and_then(|w| guard.tabs.get(&w.active_tab))
                        .map(|t| t.active_pane)
                });
                let Some(pid) = resolved_pane else {
                    return err_not_found("pane");
                };
                let actively_viewed = guard.is_pane_actively_viewed(pid);
                let Some(pane) = guard.panes.get_mut(&pid) else {
                    return err_not_found("pane");
                };
                if let Some(st) = status {
                    pane.agent_status = st;
                }
                pane.status_message = Some(body.clone());
                if !actively_viewed {
                    pane.unread = true;
                }
                let record = NotificationRecord {
                    workspace_id: pane.workspace_id,
                    tab_id: pane.tab_id,
                    pane_id: pid,
                    title,
                    body,
                    status,
                };
                guard.broadcast(ServerEvent::Notification(record.clone()));
                if !actively_viewed {
                    toast = Some(record);
                }
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state));
                ServerResponse::Ack
            }
            ClientRequest::SetWindowFocus { focused } => {
                let mut guard = self.inner.lock().await;
                if let Some(client) = guard.clients.get_mut(&client_id) {
                    client.window_focused = focused;
                }
                if focused
                    && let Some(active_pane) = guard
                        .active_workspace
                        .and_then(|w| guard.workspaces.get(&w))
                        .and_then(|w| guard.tabs.get(&w.active_tab))
                        .map(|t| t.active_pane)
                    && let Some(p) = guard.panes.get_mut(&active_pane)
                    && p.unread
                {
                    p.unread = false;
                    let state = guard.state_snapshot();
                    guard.broadcast(ServerEvent::StateChanged(state));
                }
                ServerResponse::Ack
            }
            ClientRequest::OpenEditor {
                pane_id,
                path,
                line,
            } => {
                let trimmed = path.trim();
                if trimmed.is_empty() {
                    return ServerResponse::Error {
                        code: "invalid_path".to_string(),
                        message: "editor path cannot be empty".to_string(),
                    };
                }
                let guard = self.inner.lock().await;
                guard.broadcast(ServerEvent::OpenEditor {
                    pane_id,
                    path: trimmed.to_string(),
                    line,
                });
                ServerResponse::Ack
            }
            ClientRequest::OpenDirectory {
                cwd,
                shell_profile_id,
            } => {
                let resolved_cwd = normalize_directory_path(&cwd);
                if resolved_cwd.is_empty() {
                    return ServerResponse::Error {
                        code: "invalid_path".to_string(),
                        message: "directory path cannot be empty".to_string(),
                    };
                }

                let shell = self.resolve_shell(shell_profile_id.as_deref());
                let mut guard = self.inner.lock().await;
                let gui_already_open = guard
                    .clients
                    .values()
                    .any(|c| c.kind == ClientKind::Gui);

                let top_tab_id = TabId::new();
                let ws_id = WorkspaceId::new();
                let inner_tab_id = TabId::new();
                let pane_id = PaneId::new();

                let base_name = folder_display_name(
                    Some(&resolved_cwd),
                    guard.next_auto_top_tab_title(),
                );
                let top_tab_title = guard.unique_top_tab_title(&base_name);
                let ws_name = base_name;

                let (init_cols, init_rows) = guard.default_pane_size;
                let mut term = TerminalEngine::new(pane_id, init_cols, init_rows);
                term.set_initial_cwd(Some(resolved_cwd.clone()));
                let blocks = self.new_block_store(pane_id, &shell.id);
                let mut pane = LivePane {
                    id: pane_id,
                    tab_id: inner_tab_id,
                    workspace_id: ws_id,
                    title: shell.name.clone(),
                    shell,
                    lifecycle: PaneLifecycle::Dormant,
                    agent_status: AgentStatus::Idle,
                    status_message: None,
                    unread: false,
                    coalesce_scheduled: false,
                    terminal: term,
                    blocks,
                    pty: None,
                };
                if let Err(err) = self.spawn_pty_into_pane(&mut pane) {
                    return ServerResponse::Error {
                        code: "spawn_failed".to_string(),
                        message: format!("{err:#}"),
                    };
                }
                let pane_info = pane.info();
                guard.panes.insert(pane_id, pane);
                guard.tabs.insert(
                    inner_tab_id,
                    LiveTab {
                        id: inner_tab_id,
                        workspace_id: ws_id,
                        title: top_tab_title.clone(),
                        active_pane: pane_id,
                        layout: SplitTree::single(pane_id),
                    },
                );
                guard.workspace_order.push(ws_id);
                guard.workspaces.insert(
                    ws_id,
                    LiveWorkspace {
                        id: ws_id,
                        name: ws_name,
                        active_tab: inner_tab_id,
                        tab_order: vec![inner_tab_id],
                        git: None,
                    },
                );
                guard.top_tab_order.push(top_tab_id);
                guard.top_tabs.insert(
                    top_tab_id,
                    LiveTopTab {
                        id: top_tab_id,
                        title: top_tab_title.clone(),
                        active_workspace: Some(ws_id),
                        workspace_order: vec![ws_id],
                    },
                );
                guard.active_top_tab = Some(top_tab_id);
                guard.active_workspace = Some(ws_id);

                let tab_info = TabInfo {
                    id: top_tab_id,
                    workspace_id: ws_id,
                    title: top_tab_title,
                    active_pane: pane_id,
                    layout: SplitTree::single(pane_id),
                };
                let ws_info = guard.build_workspace_info(ws_id).unwrap();
                let state = guard.state_snapshot();
                guard.broadcast(ServerEvent::StateChanged(state));
                guard.broadcast(ServerEvent::ActivatePane {
                    workspace_id: ws_id,
                    tab_id: inner_tab_id,
                    pane_id,
                });
                persist_needed = true;
                git_probe = Some((ws_id, resolved_cwd));
                ServerResponse::DirectoryOpened {
                    tab: tab_info,
                    workspace: ws_info,
                    pane: pane_info,
                    gui_already_open,
                }
            }
            ClientRequest::GetPaneBlocks { pane_id } => {
                let guard = self.inner.lock().await;
                let Some(pane) = guard.panes.get(&pane_id) else {
                    return err_not_found("pane");
                };
                fit_pane_blocks_response_to_budget(
                    pane_id,
                    pane.blocks.all_blocks(),
                    pane.blocks.active_summary(),
                    self.block_settings.max_ipc_frame_bytes,
                )
            }
            ClientRequest::DeleteBlock { pane_id, block_id } => {
                let mut guard = self.inner.lock().await;
                let Some(pane) = guard.panes.get_mut(&pane_id) else {
                    return err_not_found("pane");
                };
                if pane.blocks.delete_block(block_id) {
                    guard.broadcast(ServerEvent::BlockDeleted { pane_id, block_id });
                    ServerResponse::Ack
                } else {
                    err_not_found("block")
                }
            }
            ClientRequest::StopPaneProcess { pane_id, force } => {
                let shell_pid = {
                    let guard = self.inner.lock().await;
                    let Some(pane) = guard.panes.get(&pane_id) else {
                        return err_not_found("pane");
                    };
                    let Some(pty) = &pane.pty else {
                        return ServerResponse::Error {
                            code: "pane_not_running".to_string(),
                            message: "pane has no active PTY".to_string(),
                        };
                    };
                    if !force {
                        if let Err(err) = pty.write(&[0x03]) {
                            return ServerResponse::Error {
                                code: "pty_write_failed".to_string(),
                                message: format!("{err:#}"),
                            };
                        }
                        return ServerResponse::Ack;
                    }
                    pty.shell_pid()
                };

                let killed = if let Some(pid) = shell_pid {
                    match tokio::task::spawn_blocking(move || kill_child_processes_only(pid)).await
                    {
                        Ok(n) => n,
                        Err(err) => {
                            tracing::error!(
                                "force-stop blocking task failed for pane {pane_id}: {err}"
                            );
                            return ServerResponse::Error {
                                code: "stop_failed".to_string(),
                                message: format!("failed to terminate child processes: {err}"),
                            };
                        }
                    }
                } else {
                    0
                };

                let mut guard = self.inner.lock().await;
                let cancelled = {
                    let Some(pane) = guard.panes.get_mut(&pane_id) else {
                        return err_not_found("pane");
                    };
                    if killed == 0 {
                        let Some(pty) = &pane.pty else {
                            return ServerResponse::Error {
                                code: "pane_not_running".to_string(),
                                message: "pane has no active PTY".to_string(),
                            };
                        };
                        if let Err(err) = pty.write(&[0x03]) {
                            return ServerResponse::Error {
                                code: "pty_write_failed".to_string(),
                                message: format!("{err:#}"),
                            };
                        }
                    }
                    let cancelled = pane.blocks.mark_active_cancelled(&pane.terminal);
                    if cancelled.is_some() {
                        pane.agent_status = AgentStatus::Idle;
                        let active_row = pane.blocks.compute_active_start_row(&pane.terminal);
                        pane.terminal.set_active_start_row(active_row);
                    }
                    cancelled
                };
                if let Some(block) = cancelled {
                    let ev = fit_block_upserted_event_to_budget(
                        pane_id,
                        block,
                        self.block_settings.max_ipc_frame_bytes,
                    );
                    guard.broadcast(ev);
                    let state = guard.state_snapshot();
                    guard.broadcast(ServerEvent::StateChanged(state));
                }
                ServerResponse::Ack
            }
            ClientRequest::RestartPaneBlock { pane_id, block_id } => {
                self.ensure_pane_awake(pane_id).await;
                let (cmd, was_running, shell_pid) = {
                    let guard = self.inner.lock().await;
                    let Some(pane) = guard.panes.get(&pane_id) else {
                        return err_not_found("pane");
                    };
                    let Some(cmd) = pane.blocks.command_for_restart(block_id) else {
                        return err_not_found("block");
                    };
                    let Some(pty) = &pane.pty else {
                        return ServerResponse::Error {
                            code: "pane_not_running".to_string(),
                            message: "pane has no active PTY".to_string(),
                        };
                    };
                    let is_running = pane.blocks.active_summary().is_some();
                    let shell_pid = pty.shell_pid();
                    if is_running && let Err(err) = pty.write(&[0x03]) {
                        return ServerResponse::Error {
                            code: "pty_write_failed".to_string(),
                            message: format!("{err:#}"),
                        };
                    }
                    (cmd, is_running, shell_pid)
                };
                if was_running {
                    let graceful_timeout = std::time::Duration::from_millis(
                        self.block_settings.restart_graceful_timeout_ms,
                    );
                    let deadline = tokio::time::Instant::now() + graceful_timeout;
                    let mut stopped = false;
                    loop {
                        let now = tokio::time::Instant::now();
                        if now >= deadline {
                            break;
                        }
                        let step = std::time::Duration::from_millis(50).min(deadline - now);
                        tokio::time::sleep(step).await;
                        let guard = self.inner.lock().await;
                        let Some(pane) = guard.panes.get(&pane_id) else {
                            return err_not_found("pane");
                        };
                        if pane.blocks.active_summary().is_none() {
                            stopped = true;
                            break;
                        }
                    }
                    if !stopped {
                        if let Some(pid) = shell_pid {
                            if let Err(err) =
                                tokio::task::spawn_blocking(move || kill_child_processes_only(pid))
                                    .await
                            {
                                tracing::error!(
                                    "restart force-kill blocking task failed for pane {pane_id}: {err}"
                                );
                                return ServerResponse::Error {
                                    code: "stop_failed".to_string(),
                                    message: format!(
                                        "failed to force-kill running process before restart: {err}"
                                    ),
                                };
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                        }
                        let mut guard = self.inner.lock().await;
                        let cancelled = {
                            let Some(pane) = guard.panes.get_mut(&pane_id) else {
                                return err_not_found("pane");
                            };
                            let cancelled = pane.blocks.mark_active_cancelled(&pane.terminal);
                            if cancelled.is_some() {
                                pane.agent_status = AgentStatus::Idle;
                                let active_row =
                                    pane.blocks.compute_active_start_row(&pane.terminal);
                                pane.terminal.set_active_start_row(active_row);
                            }
                            cancelled
                        };
                        if let Some(block) = cancelled {
                            let ev = fit_block_upserted_event_to_budget(
                                pane_id,
                                block,
                                self.block_settings.max_ipc_frame_bytes,
                            );
                            guard.broadcast(ev);
                            let state = guard.state_snapshot();
                            guard.broadcast(ServerEvent::StateChanged(state));
                        }
                    }
                }
                let guard = self.inner.lock().await;
                let Some(pane) = guard.panes.get(&pane_id) else {
                    return err_not_found("pane");
                };
                let Some(pty) = &pane.pty else {
                    return ServerResponse::Error {
                        code: "pane_not_running".to_string(),
                        message: "pane has no active PTY".to_string(),
                    };
                };
                let payload = format!("{cmd}\r");
                if let Err(err) = pty.write(payload.as_bytes()) {
                    return ServerResponse::Error {
                        code: "pty_write_failed".to_string(),
                        message: format!("{err:#}"),
                    };
                }
                ServerResponse::Ack
            }
            ClientRequest::DaemonStatus => {
                let guard = self.inner.lock().await;
                let running_pane_count = guard
                    .panes
                    .values()
                    .filter(|p| p.lifecycle == PaneLifecycle::Running)
                    .count();
                let dormant_pane_count = guard
                    .panes
                    .values()
                    .filter(|p| p.lifecycle == PaneLifecycle::Dormant)
                    .count();
                ServerResponse::Status(DaemonStatusInfo {
                    pid: std::process::id(),
                    pipe_name: self.config.pipe_name.clone(),
                    workspace_count: guard.workspaces.len(),
                    running_pane_count,
                    dormant_pane_count,
                    connected_clients: guard.clients.len(),
                    protocol_version: PROTOCOL_VERSION,
                })
            }
            ClientRequest::ShutdownDaemon => {
                let _ = self.save_snapshot().await;
                let mut guard = self.inner.lock().await;
                guard.shutdown_requested = true;
                for pane in guard.panes.values_mut() {
                    if let Some(pty) = pane.pty.take() {
                        let _ = pty.kill();
                    }
                }
                let notify = Arc::clone(&self.shutdown_notify);
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    notify.notify_waiters();
                });
                ServerResponse::Ack
            }
        };

        if persist_needed {
            let _ = self.save_snapshot().await;
        }
        if let Some((ws_id, cwd)) = git_probe {
            self.spawn_git_probe(ws_id, cwd);
        }
        if let Some(record) = toast {
            self.notifier.notify(&record);
        }

        response
    }
}

fn err_not_found(kind: &str) -> ServerResponse {
    ServerResponse::Error {
        code: "not_found".to_string(),
        message: format!("{kind} not found"),
    }
}

/// Cleans up Explorer / CLI directory arguments (including `D:\"`, `D:\.`, `\\?\E:\repo`, etc.)
/// into a canonical Windows/POSIX path without extended-length `\\?\` prefixes that break `cmd.exe`.
pub fn normalize_directory_path(raw: &str) -> String {
    let mut s = raw.trim().trim_matches('"').trim().to_string();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        s = stripped.to_string();
    }
    while s.ends_with(r"\.") || s.ends_with("/.") {
        s.truncate(s.len() - 2);
    }
    // Preserve Windows drive root `D:\`, strip trailing slash on normal subdirectories `D:\foo\`.
    if s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':' {
        s.push('\\');
    } else if s.len() > 3 {
        s = s.trim_end_matches(['\\', '/']).to_string();
    }
    if s.is_empty() {
        return String::new();
    }
    let path = std::path::Path::new(&s);
    let resolved = if path.is_relative()
        && let Ok(cwd) = std::env::current_dir()
    {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    if let Ok(canon) = std::fs::canonicalize(&resolved) {
        let canon_str = canon.to_string_lossy();
        return canon_str
            .strip_prefix(r"\\?\")
            .unwrap_or(&canon_str)
            .to_string();
    }
    resolved.to_string_lossy().into_owned()
}

pub fn folder_display_name(cwd: Option<&str>, fallback: String) -> String {
    let Some(raw) = cwd else {
        return fallback;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return fallback;
    }
    if let Some(name) = std::path::Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    // Handle Windows drive roots such as `D:\` -> `D:`
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return format!("{}:", bytes[0] as char);
    }
    fallback
}
