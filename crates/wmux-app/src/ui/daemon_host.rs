//! Production `TerminalHost` adapter bridging `DaemonBridge` + mirrored daemon state
//! into the headless `ai_runtime` module.

use crate::ai_runtime::{
    BoxFuture, HostError, TerminalEvent, TerminalHost, WorkspaceTerminalState,
};
use crate::ui::bridge::DaemonBridge;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{broadcast, oneshot};
use wmux_protocol::ipc::{ClientRequest, DaemonStateSnapshot};
use wmux_protocol::layout::SplitAxis;
use wmux_protocol::model::{
    BlockId, BlockState, CommandBlock, CommandBlockSummary, PaneId, PaneInfo, ProcessTelemetry,
    TerminalScreen, WorkspaceId,
};

#[derive(Default)]
struct DaemonMirror {
    state: Option<DaemonStateSnapshot>,
    screens: HashMap<PaneId, Arc<TerminalScreen>>,
    blocks: HashMap<PaneId, Vec<CommandBlock>>,
    active_blocks: HashMap<PaneId, CommandBlockSummary>,
}

pub(crate) struct DaemonTerminalHost {
    bridge: DaemonBridge,
    mirror: RwLock<DaemonMirror>,
    capture_waiters: Mutex<Vec<(PaneId, oneshot::Sender<String>)>>,
    split_waiters: Mutex<Vec<oneshot::Sender<PaneInfo>>>,
    events_tx: broadcast::Sender<TerminalEvent>,
}

impl DaemonTerminalHost {
    pub(crate) fn new(bridge: DaemonBridge) -> Self {
        let (events_tx, _) = broadcast::channel(256);
        Self {
            bridge,
            mirror: RwLock::new(DaemonMirror::default()),
            capture_waiters: Mutex::new(Vec::new()),
            split_waiters: Mutex::new(Vec::new()),
            events_tx,
        }
    }

    pub(crate) fn sync_state(&self, state: &DaemonStateSnapshot) {
        let live_ids: HashSet<PaneId> = state.panes.iter().map(|p| p.id).collect();
        let mut closed_panes = Vec::new();
        if let Ok(mut m) = self.mirror.write() {
            if let Some(prev) = &m.state {
                for p in &prev.panes {
                    if !live_ids.contains(&p.id) {
                        closed_panes.push(p.id);
                    }
                }
            }
            m.screens.retain(|pid, _| live_ids.contains(pid));
            m.blocks.retain(|pid, _| live_ids.contains(pid));
            m.active_blocks.retain(|pid, _| live_ids.contains(pid));
            for pane in &state.panes {
                match &pane.active_block {
                    Some(active) => {
                        let already_completed = m
                            .blocks
                            .get(&pane.id)
                            .is_some_and(|blks| blks.iter().any(|b| b.summary.id == active.id));
                        if !already_completed {
                            m.active_blocks.insert(pane.id, active.clone());
                        }
                    }
                    None => {
                        m.active_blocks.remove(&pane.id);
                    }
                }
            }
            m.state = Some(state.clone());
        }
        for pane_id in closed_panes {
            let _ = self.events_tx.send(TerminalEvent::PaneClosed { pane_id });
        }
    }

    pub(crate) fn sync_screen(&self, pane_id: PaneId, screen: Arc<TerminalScreen>) {
        if let Ok(mut m) = self.mirror.write() {
            m.screens.insert(pane_id, screen);
        }
        let _ = self
            .events_tx
            .send(TerminalEvent::ScreenUpdated { pane_id });
    }

    pub(crate) fn sync_pane_blocks(
        &self,
        pane_id: PaneId,
        blocks: Vec<CommandBlock>,
        active_block: Option<CommandBlockSummary>,
    ) {
        if let Ok(mut m) = self.mirror.write() {
            m.blocks.insert(pane_id, blocks);
            if let Some(active) = active_block {
                m.active_blocks.insert(pane_id, active);
            } else {
                m.active_blocks.remove(&pane_id);
            }
        }
    }

    pub(crate) fn sync_block_upserted(
        &self,
        pane_id: PaneId,
        block: CommandBlock,
        max_blocks: usize,
    ) {
        let block_id = block.summary.id;
        if let Ok(mut m) = self.mirror.write() {
            match block.summary.state {
                BlockState::Running => {
                    m.active_blocks.insert(pane_id, block.summary.clone());
                }
                BlockState::Completed { .. } | BlockState::Cancelled => {
                    if m.active_blocks
                        .get(&pane_id)
                        .is_some_and(|a| a.id == block_id)
                    {
                        m.active_blocks.remove(&pane_id);
                    }
                }
            }
            let list = m.blocks.entry(pane_id).or_default();
            if let Some(pos) = list.iter().position(|b| b.summary.id == block_id) {
                list[pos] = block;
            } else {
                list.push(block);
                if max_blocks > 0 && list.len() > max_blocks {
                    let drop_n = list.len() - max_blocks;
                    list.drain(..drop_n);
                }
            }
        }
        let _ = self
            .events_tx
            .send(TerminalEvent::BlockUpserted { pane_id, block_id });
    }

    pub(crate) fn sync_block_deleted(&self, pane_id: PaneId, block_id: BlockId) {
        if let Ok(mut m) = self.mirror.write()
            && let Some(list) = m.blocks.get_mut(&pane_id)
        {
            list.retain(|b| b.summary.id != block_id);
        }
    }

    pub(crate) fn sync_telemetry(
        &self,
        pane_id: PaneId,
        block_id: BlockId,
        telemetry: Option<ProcessTelemetry>,
    ) {
        if let Ok(mut m) = self.mirror.write()
            && let Some(active) = m.active_blocks.get_mut(&pane_id)
            && active.id == block_id
        {
            active.process = telemetry;
        }
    }

    pub(crate) fn on_pane_created(&self, pane: PaneInfo) {
        if let Ok(mut waiters) = self.split_waiters.lock()
            && !waiters.is_empty()
        {
            let tx = waiters.remove(0);
            let _ = tx.send(pane);
        }
    }

    pub(crate) fn on_captured_pane(&self, pane_id: PaneId, text: String) {
        if let Ok(mut waiters) = self.capture_waiters.lock()
            && let Some(pos) = waiters.iter().position(|(pid, _)| *pid == pane_id)
        {
            let (_, tx) = waiters.remove(pos);
            let _ = tx.send(text);
        }
    }

    pub(crate) fn on_command_finished(&self, pane_id: PaneId, exit_code: Option<i32>) {
        let _ = self.events_tx.send(TerminalEvent::CommandFinished {
            pane_id,
            exit_code,
        });
    }
}

impl TerminalHost for DaemonTerminalHost {
    fn workspace_snapshot(&self, ws_id: WorkspaceId) -> Result<WorkspaceTerminalState, HostError> {
        let m = self
            .mirror
            .read()
            .map_err(|_| HostError::Other("daemon mirror lock poisoned".to_string()))?;
        let Some(state) = m.state.as_ref() else {
            return Err(HostError::WorkspaceNotFound(ws_id));
        };
        let ws = state
            .workspaces
            .iter()
            .find(|w| w.id == ws_id)
            .ok_or(HostError::WorkspaceNotFound(ws_id))?;

        let active_pane = ws
            .tabs
            .iter()
            .find(|t| t.id == ws.active_tab)
            .map(|t| t.active_pane);
        let panes: Vec<PaneInfo> = state
            .panes
            .iter()
            .filter(|p| p.workspace_id == ws_id)
            .cloned()
            .collect();

        let mut screens = HashMap::new();
        let mut blocks = HashMap::new();
        let mut active_blocks = HashMap::new();
        for pane in &panes {
            if let Some(scr) = m.screens.get(&pane.id) {
                screens.insert(pane.id, scr.clone());
            }
            if let Some(blks) = m.blocks.get(&pane.id) {
                blocks.insert(pane.id, blks.clone());
            }
            if let Some(act) = m.active_blocks.get(&pane.id) {
                active_blocks.insert(pane.id, act.clone());
            }
        }

        Ok(WorkspaceTerminalState {
            ws_id,
            workspace_cwd: ws.cwd.clone(),
            panes,
            active_pane,
            screens,
            blocks,
            active_blocks,
        })
    }

    fn workspace_of_pane(&self, pane_id: PaneId) -> Option<WorkspaceId> {
        self.mirror.read().ok().and_then(|m| {
            m.state
                .as_ref()?
                .panes
                .iter()
                .find(|p| p.id == pane_id)
                .map(|p| p.workspace_id)
        })
    }

    fn capture_pane<'a>(
        &'a self,
        pane_id: PaneId,
        lines: usize,
    ) -> BoxFuture<'a, Result<String, HostError>> {
        let (tx, rx) = oneshot::channel();
        if let Ok(mut waiters) = self.capture_waiters.lock() {
            waiters.push((pane_id, tx));
        }
        self.bridge.send(ClientRequest::CapturePane {
            pane_id,
            lines: Some(lines),
        });
        Box::pin(async move {
            rx.await
                .map_err(|_| HostError::Disconnected("capture_pane channel closed".to_string()))
        })
    }

    fn split_pane<'a>(
        &'a self,
        pane_id: PaneId,
        axis: SplitAxis,
        cwd: Option<String>,
    ) -> BoxFuture<'a, Result<PaneInfo, HostError>> {
        let (tx, rx) = oneshot::channel();
        if let Ok(mut waiters) = self.split_waiters.lock() {
            waiters.push(tx);
        }
        self.bridge.send(ClientRequest::SplitPane {
            pane_id,
            axis,
            cwd,
            shell_profile_id: None,
        });
        Box::pin(async move {
            rx.await
                .map_err(|_| HostError::Disconnected("split_pane channel closed".to_string()))
        })
    }

    fn send_input<'a>(
        &'a self,
        pane_id: PaneId,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.bridge
            .send(ClientRequest::SendInput { pane_id, data: bytes });
        Box::pin(async { Ok(()) })
    }

    fn focus_pane<'a>(&'a self, pane_id: PaneId) -> BoxFuture<'a, Result<(), HostError>> {
        self.bridge.send(ClientRequest::FocusPane { pane_id });
        Box::pin(async { Ok(()) })
    }

    fn stop_pane_process<'a>(
        &'a self,
        pane_id: PaneId,
        force: bool,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.bridge
            .send(ClientRequest::StopPaneProcess { pane_id, force });
        Box::pin(async { Ok(()) })
    }

    fn restart_pane_block<'a>(
        &'a self,
        pane_id: PaneId,
        block_id: Option<BlockId>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.bridge
            .send(ClientRequest::RestartPaneBlock { pane_id, block_id });
        Box::pin(async { Ok(()) })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<TerminalEvent> {
        self.events_tx.subscribe()
    }
}
