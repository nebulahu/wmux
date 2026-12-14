//! Headless Tokio actor implementing `AgentRuntime`.
//!
//! Owns all mutable `WorkspaceAgentSession` state, publishes wait-free
//! `Arc<SessionSnapshot>` projections, and coordinates its internal submodules
//! (`turn`, `tool_exec`, `approval`, `assists`).

use crate::ai::{AiStreamEvent, AssistantTurnOutput, MAX_DIAGNOSE_AGENT_STEPS};
use crate::ai_runtime::ports::{
    LlmError, McpDiscoveryReport, StdioMcpRegistry, TerminalHost, WinHttpLlmProvider,
    WorkspaceTerminalState,
};
use crate::ai_runtime::session::{
    ActivePhaseSnapshot, ActiveRunPhase, AgentDisplayItem, AgentSessionTarget,
    CommandInterruptKind, ContextAttachment, ToolExecutionQueue, ToolStepStatus,
    WorkspaceAgentSession, delete_workspace_session_at, repair_dangling_tool_calls,
    session_path_in_dir,
};
use crate::ai_runtime::{
    ActionDecision, ConfigUpdate, DispatchOutcome, IgnoreReason, OneShotAssist, RunControl,
    RuntimeConfig, RuntimeEvent, RuntimePorts, SessionSnapshot, UserInput,
};
use crate::ai_tools::undo_file_patch;
use crate::config::{AiAgentMode, AiConfig, AiPermissionMode};
use crate::mcp_client::McpToolSpec;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};
use wmux_protocol::model::{BlockId, PaneId};

// ---------------------------------------------------------------------------
// Public Handle
// ---------------------------------------------------------------------------

pub(super) struct SharedReadState {
    pub(super) snapshots: RwLock<HashMap<AgentSessionTarget, Arc<SessionSnapshot>>>,
    pub(super) busy_panes: RwLock<HashSet<PaneId>>,
    pub(super) quick_fixes: RwLock<HashMap<(PaneId, BlockId), String>>,
    pub(super) ai_config: RwLock<AiConfig>,
}

/// Cloneable, GPUI-free handle to the headless AI Agent Runtime module.
#[derive(Clone)]
pub struct AgentRuntime {
    cmd_tx: mpsc::UnboundedSender<ActorCmd>,
    pub(super) shared: Arc<SharedReadState>,
}

impl AgentRuntime {
    /// Production convenience constructor: wires `WinHttpLlmProvider` + `StdioMcpRegistry`
    /// automatically; callers only supply the daemon-backed `TerminalHost`.
    pub fn spawn_default(
        config: RuntimeConfig,
        terminal: Arc<dyn TerminalHost>,
        tokio_handle: tokio::runtime::Handle,
    ) -> (Self, mpsc::UnboundedReceiver<RuntimeEvent>) {
        let ports = RuntimePorts {
            terminal,
            llm: Arc::new(WinHttpLlmProvider::new()),
            mcp: Arc::new(StdioMcpRegistry::new()),
        };
        Self::spawn_with_ports(config, ports, tokio_handle)
    }

    /// Full constructor injecting all 3 external ports (used by headless tests and custom hosts).
    pub fn spawn_with_ports(
        config: RuntimeConfig,
        ports: RuntimePorts,
        tokio_handle: tokio::runtime::Handle,
    ) -> (Self, mpsc::UnboundedReceiver<RuntimeEvent>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();

        let shared = Arc::new(SharedReadState {
            snapshots: RwLock::new(HashMap::new()),
            busy_panes: RwLock::new(HashSet::new()),
            quick_fixes: RwLock::new(HashMap::new()),
            ai_config: RwLock::new(config.ai.clone()),
        });

        let actor = AgentActor {
            config,
            ports,
            shared: shared.clone(),
            event_tx,
            internal_tx,
            sessions: HashMap::new(),
            loaded_targets: HashSet::new(),
            revisions: HashMap::new(),
            last_stream_emit: HashMap::new(),
            idle_waiters: HashMap::new(),
            run_seq: 0,
            mcp_tools_cache: Vec::new(),
            mcp_tools_loaded: false,
            ghost_seq: HashMap::new(),
            ghost_cancel: HashMap::new(),
        };

        tokio_handle.spawn(actor.run(cmd_rx, internal_rx));

        (Self { cmd_tx, shared }, event_rx)
    }

    /// Ensures a target's persisted session JSON is lazily hydrated and published.
    pub fn load_session(&self, target: AgentSessionTarget) {
        let _ = self.cmd_tx.send(ActorCmd::LoadSession { target });
    }

    /// Submits a user prompt, inline turn, slash command, diagnose request, or selection question.
    /// Always non-blocking O(1) on the caller thread.
    pub fn submit(&self, target: AgentSessionTarget, input: UserInput) -> DispatchOutcome {
        if input.text.trim().is_empty() && input.attachments.is_empty() {
            return DispatchOutcome::Ignored(IgnoreReason::EmptyInput);
        }
        if self
            .cmd_tx
            .send(ActorCmd::Submit { target, input })
            .is_ok()
        {
            DispatchOutcome::Accepted
        } else {
            DispatchOutcome::Ignored(IgnoreReason::RuntimeStopped)
        }
    }

    /// Resolves a pending approval, plan approval, fill-to-terminal, or step-limit pause.
    /// Idempotent against stale or repeated UI clicks.
    pub fn resolve_action(
        &self,
        target: AgentSessionTarget,
        decision: ActionDecision,
    ) -> DispatchOutcome {
        if self
            .cmd_tx
            .send(ActorCmd::ResolveAction { target, decision })
            .is_ok()
        {
            DispatchOutcome::Accepted
        } else {
            DispatchOutcome::Ignored(IgnoreReason::RuntimeStopped)
        }
    }

    /// Controls an active run or session lifecycle (stop, interrupt, undo, clear, attach screen).
    pub fn control_run(&self, target: AgentSessionTarget, control: RunControl) -> DispatchOutcome {
        if self
            .cmd_tx
            .send(ActorCmd::ControlRun { target, control })
            .is_ok()
        {
            DispatchOutcome::Accepted
        } else {
            DispatchOutcome::Ignored(IgnoreReason::RuntimeStopped)
        }
    }

    /// Fires a lightweight non-session assist (NL2Cmd, debounced ghost suggestion, quick-fix).
    pub fn assist(&self, request: OneShotAssist) -> DispatchOutcome {
        if self.cmd_tx.send(ActorCmd::Assist { request }).is_ok() {
            DispatchOutcome::Accepted
        } else {
            DispatchOutcome::Ignored(IgnoreReason::RuntimeStopped)
        }
    }

    /// Updates runtime AI configuration, active profile, permission mode, or agent mode.
    pub fn configure(&self, update: ConfigUpdate) {
        let _ = self.cmd_tx.send(ActorCmd::Configure { update });
    }

    /// Wait-free synchronous read of the latest published `SessionSnapshot` for `target`.
    pub fn session_snapshot(&self, target: AgentSessionTarget) -> Option<Arc<SessionSnapshot>> {
        self.shared
            .snapshots
            .read()
            .ok()
            .and_then(|map| map.get(&target).cloned())
    }

    /// Returns whether `pane_id` currently has an interactive command running under the agent.
    pub fn is_pane_busy(&self, pane_id: PaneId) -> bool {
        self.shared
            .busy_panes
            .read()
            .ok()
            .is_some_and(|set| set.contains(&pane_id))
    }

    /// Returns a cached one-click quick-fix command for `(pane_id, block_id)`, if generated.
    pub fn quick_fix(&self, pane_id: PaneId, block_id: BlockId) -> Option<String> {
        self.shared
            .quick_fixes
            .read()
            .ok()
            .and_then(|map| map.get(&(pane_id, block_id)).cloned())
    }

    /// Returns the current effective `AiConfig`.
    pub fn config(&self) -> AiConfig {
        self.shared
            .ai_config
            .read()
            .map(|c| c.clone())
            .unwrap_or_default()
    }

    /// Barrier synchronization: waits until all prior commands for `target` have been processed
    /// and `target` reaches an idle/resting state (completed, paused on `PendingAgentAction`,
    /// cancelled, or errored), then returns the settled `Arc<SessionSnapshot>`.
    pub async fn wait_idle(&self, target: AgentSessionTarget) -> Arc<SessionSnapshot> {
        let (tx, rx) = oneshot::channel();
        let _ = self.cmd_tx.send(ActorCmd::WaitIdle { target, tx });
        rx.await.unwrap_or_else(|_| {
            self.session_snapshot(target)
                .unwrap_or_else(|| Arc::new(empty_snapshot(target, self.config().agent_mode)))
        })
    }

    /// Cancels all active runs, flushes dirty sessions, and exits the runtime actor cleanly.
    pub async fn shutdown(self) {
        let (tx, rx) = oneshot::channel();
        if self.cmd_tx.send(ActorCmd::Shutdown { ack: tx }).is_ok() {
            let _ = rx.await;
        }
    }
}

fn empty_snapshot(target: AgentSessionTarget, agent_mode: AiAgentMode) -> SessionSnapshot {
    SessionSnapshot {
        target,
        revision: 0,
        agent_mode,
        display_items: Arc::from(Vec::new()),
        inline_turns: Arc::from(Vec::new()),
        pending_action: None,
        active_phase: None,
        undo_top: None,
        attach_screen: false,
        last_trace: None,
    }
}

// ---------------------------------------------------------------------------
// Internal Actor Commands & Events
// ---------------------------------------------------------------------------

enum ActorCmd {
    LoadSession {
        target: AgentSessionTarget,
    },
    Submit {
        target: AgentSessionTarget,
        input: UserInput,
    },
    ResolveAction {
        target: AgentSessionTarget,
        decision: ActionDecision,
    },
    ControlRun {
        target: AgentSessionTarget,
        control: RunControl,
    },
    Assist {
        request: OneShotAssist,
    },
    Configure {
        update: ConfigUpdate,
    },
    WaitIdle {
        target: AgentSessionTarget,
        tx: oneshot::Sender<Arc<SessionSnapshot>>,
    },
    Shutdown {
        ack: oneshot::Sender<()>,
    },
}

pub(super) enum InternalEvent {
    PromptHydrated {
        target: AgentSessionTarget,
        run_id: u64,
        trimmed_prompt: String,
        wire_prompt: String,
        attached_screen: bool,
        attachments: Vec<ContextAttachment>,
        after_block: Option<BlockId>,
        mode_label: Option<String>,
        is_inline: bool,
    },
    McpDiscovered {
        target: AgentSessionTarget,
        run_id: u64,
        report: McpDiscoveryReport,
    },
    LlmDelta {
        target: AgentSessionTarget,
        run_id: u64,
        bubble_id: u64,
        event: AiStreamEvent,
    },
    LlmDone {
        target: AgentSessionTarget,
        run_id: u64,
        bubble_id: u64,
        auto_steps_used: usize,
        tools_downgraded: bool,
        agent_mode: AiAgentMode,
        result: Result<AssistantTurnOutput, LlmError>,
    },
    SingleToolDone {
        target: AgentSessionTarget,
        run_id: u64,
        call_id: String,
        call_name: String,
        output: String,
        status: ToolStepStatus,
        queue: ToolExecutionQueue,
        clear_busy_pane: Option<PaneId>,
        split_inline_after_block: Option<BlockId>,
        activated_mcp_tools: Vec<String>,
    },
    ParallelBatchDone {
        target: AgentSessionTarget,
        run_id: u64,
        results: Vec<(String, String, String, ToolStepStatus, bool, Vec<String>)>,
        queue: ToolExecutionQueue,
    },
    GhostComputed {
        pane_id: PaneId,
        seq: u64,
        prefix: String,
        suggestion: Option<String>,
    },
    QuickFixComputed {
        pane_id: PaneId,
        block_id: BlockId,
        command: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// Actor Implementation
// ---------------------------------------------------------------------------

pub(super) struct AgentActor {
    pub(super) config: RuntimeConfig,
    pub(super) ports: RuntimePorts,
    pub(super) shared: Arc<SharedReadState>,
    pub(super) event_tx: mpsc::UnboundedSender<RuntimeEvent>,
    pub(super) internal_tx: mpsc::UnboundedSender<InternalEvent>,
    pub(super) sessions: HashMap<AgentSessionTarget, WorkspaceAgentSession>,
    pub(super) loaded_targets: HashSet<AgentSessionTarget>,
    pub(super) revisions: HashMap<AgentSessionTarget, u64>,
    pub(super) last_stream_emit: HashMap<AgentSessionTarget, Instant>,
    pub(super) idle_waiters: HashMap<AgentSessionTarget, Vec<oneshot::Sender<Arc<SessionSnapshot>>>>,
    pub(super) run_seq: u64,
    pub(super) mcp_tools_cache: Vec<McpToolSpec>,
    pub(super) mcp_tools_loaded: bool,
    pub(super) ghost_seq: HashMap<PaneId, u64>,
    pub(super) ghost_cancel: HashMap<PaneId, Arc<AtomicBool>>,
}

impl AgentActor {
    async fn run(
        mut self,
        mut cmd_rx: mpsc::UnboundedReceiver<ActorCmd>,
        mut internal_rx: mpsc::UnboundedReceiver<InternalEvent>,
    ) {
        loop {
            tokio::select! {
                maybe_cmd = cmd_rx.recv() => {
                    match maybe_cmd {
                        Some(ActorCmd::Shutdown { ack }) => {
                            self.handle_shutdown();
                            let _ = ack.send(());
                            break;
                        }
                        Some(cmd) => self.handle_cmd(cmd).await,
                        None => {
                            self.handle_shutdown();
                            break;
                        }
                    }
                }
                maybe_ev = internal_rx.recv() => {
                    if let Some(ev) = maybe_ev {
                        self.handle_internal(ev).await;
                    }
                }
            }
        }
    }

    fn handle_shutdown(&mut self) {
        for cancel in self.ghost_cancel.values() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.ghost_cancel.clear();

        let targets: Vec<AgentSessionTarget> = self.sessions.keys().copied().collect();
        for target in targets {
            if let Some(sess) = self.sessions.get_mut(&target)
                && sess.cancel_active_run()
            {
                repair_dangling_tool_calls(&mut sess.messages, "运行时关闭，取消未完成调用");
            }
            self.persist_session(target);
            self.publish_snapshot(target, false, true);
        }
    }

    pub(super) fn next_run_id(&mut self) -> u64 {
        self.run_seq = self.run_seq.wrapping_add(1);
        self.run_seq
    }

    pub(super) fn effective_agent_mode(&self, target: AgentSessionTarget) -> AiAgentMode {
        self.sessions
            .get(&target)
            .and_then(|s| s.agent_mode)
            .unwrap_or(self.config.ai.agent_mode)
    }

    pub(super) fn max_auto_steps_for_mode(&self, mode: AiAgentMode) -> usize {
        match mode {
            AiAgentMode::Diagnose => MAX_DIAGNOSE_AGENT_STEPS,
            AiAgentMode::Plan => 8,
            AiAgentMode::Execute => self.config.ai.effective_max_execute_steps(),
        }
    }

    pub(super) fn set_session_agent_mode(
        &mut self,
        target: AgentSessionTarget,
        mode: AiAgentMode,
        emit_toast: bool,
    ) {
        self.ensure_session_loaded(target);
        let prev = self.effective_agent_mode(target);
        let sess = self.sessions.entry(target).or_default();
        sess.agent_mode = Some(mode);
        self.persist_session(target);
        self.publish_snapshot(target, false, false);
        if emit_toast && prev != mode {
            let msg = match mode {
                AiAgentMode::Diagnose => {
                    "🔍 当前会话已切换为「诊断 / 问答」模式（最多 2 步只读，绝不自动运行命令）"
                }
                AiAgentMode::Plan => {
                    "📐 当前会话已切换为「规划 / 方案」模式（只读调研输出可审批计划，批准后再执行）"
                }
                AiAgentMode::Execute => {
                    "⚡ 当前会话已切换为「动手执行」模式（受控执行与改码，拒绝即停）"
                }
            };
            let _ = self.event_tx.send(RuntimeEvent::Toast {
                message: msg.to_string(),
            });
        }
    }

    pub(super) fn ensure_session_loaded(&mut self, target: AgentSessionTarget) {
        if !self.loaded_targets.insert(target) {
            return;
        }
        if self.sessions.contains_key(&target) {
            return;
        }
        let path = session_path_in_dir(&self.config.session_dir, target);
        if let Some(loaded) = WorkspaceAgentSession::load_from_path(&path) {
            self.sessions.insert(target, loaded);
            self.publish_snapshot(target, false, false);
        }
    }

    pub(super) fn persist_session(&self, target: AgentSessionTarget) {
        let Some(sess) = self.sessions.get(&target) else {
            return;
        };
        let path = session_path_in_dir(&self.config.session_dir, target);
        if sess.messages.is_empty() && sess.display_items.is_empty() {
            delete_workspace_session_at(&path);
        } else {
            let extra_secrets = self.config.ai.all_known_api_keys();
            if let Err(err) =
                sess.save_to_path_with_secrets(target.ws_id(), &path, &extra_secrets)
            {
                tracing::warn!("failed to persist AI session for {target:?}: {err}");
            }
        }
    }

    fn build_snapshot(&mut self, target: AgentSessionTarget) -> Arc<SessionSnapshot> {
        let rev = self.revisions.entry(target).or_insert(0);
        *rev = rev.wrapping_add(1);
        let revision = *rev;
        let agent_mode = self.effective_agent_mode(target);

        let snap = if let Some(sess) = self.sessions.get(&target) {
            let undo_top = sess
                .undo_stack
                .last()
                .map(|u| (u.label.clone(), sess.undo_stack.len()));
            SessionSnapshot {
                target,
                revision,
                agent_mode,
                display_items: Arc::from(sess.display_items.clone()),
                inline_turns: Arc::from(sess.inline_turns.clone()),
                pending_action: sess.pending_action.clone(),
                active_phase: sess
                    .active_run
                    .as_ref()
                    .map(ActivePhaseSnapshot::from_active_run),
                undo_top,
                attach_screen: sess.attach_screen,
                last_trace: sess.recent_traces.last().cloned(),
            }
        } else {
            let mut s = empty_snapshot(target, agent_mode);
            s.revision = revision;
            s
        };
        let arc = Arc::new(snap);
        if let Ok(mut map) = self.shared.snapshots.write() {
            map.insert(target, arc.clone());
        }
        arc
    }

    pub(super) fn publish_snapshot(
        &mut self,
        target: AgentSessionTarget,
        scroll_to_bottom: bool,
        notify_idle_if_settled: bool,
    ) -> Arc<SessionSnapshot> {
        let snap = self.build_snapshot(target);
        let _ = self.event_tx.send(RuntimeEvent::SessionUpdated {
            target,
            revision: snap.revision,
            scroll_to_bottom,
        });
        if notify_idle_if_settled && !snap.is_running() {
            self.resolve_idle_waiters(target, &snap);
        }
        snap
    }

    fn resolve_idle_waiters(&mut self, target: AgentSessionTarget, snap: &Arc<SessionSnapshot>) {
        if let Some(waiters) = self.idle_waiters.remove(&target) {
            for tx in waiters {
                let _ = tx.send(snap.clone());
            }
        }
    }

    pub(super) fn mark_pane_busy(&self, pane_id: PaneId, busy: bool) {
        if let Ok(mut set) = self.shared.busy_panes.write() {
            if busy {
                set.insert(pane_id);
            } else {
                set.remove(&pane_id);
            }
        }
    }

    pub(super) fn busy_panes_snapshot(&self) -> HashSet<PaneId> {
        self.shared
            .busy_panes
            .read()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub(super) fn resolve_target_pane(
        &self,
        target: AgentSessionTarget,
        ws_state: &WorkspaceTerminalState,
    ) -> Option<PaneId> {
        if let Some(pid) = target.pane_id() {
            return Some(pid);
        }
        if let Some(pinned) = self.sessions.get(&target).and_then(|s| s.preferred_pane)
            && ws_state.pane(pinned).is_some()
        {
            return Some(pinned);
        }
        ws_state
            .active_pane
            .or_else(|| ws_state.panes.first().map(|p| p.id))
    }

    async fn handle_cmd(&mut self, cmd: ActorCmd) {
        match cmd {
            ActorCmd::LoadSession { target } => {
                self.ensure_session_loaded(target);
            }
            ActorCmd::Submit { target, input } => {
                self.handle_submit(target, input).await;
            }
            ActorCmd::ResolveAction { target, decision } => {
                self.handle_resolve_action(target, decision).await;
            }
            ActorCmd::ControlRun { target, control } => {
                self.handle_control_run(target, control).await;
            }
            ActorCmd::Assist { request } => {
                self.handle_assist(request).await;
            }
            ActorCmd::Configure { update } => {
                self.handle_configure(update);
            }
            ActorCmd::WaitIdle { target, tx } => {
                let is_running = self
                    .sessions
                    .get(&target)
                    .is_some_and(WorkspaceAgentSession::is_running);
                if !is_running {
                    let snap = self
                        .shared
                        .snapshots
                        .read()
                        .ok()
                        .and_then(|m| m.get(&target).cloned())
                        .unwrap_or_else(|| self.build_snapshot(target));
                    let _ = tx.send(snap);
                } else {
                    self.idle_waiters.entry(target).or_default().push(tx);
                }
            }
            ActorCmd::Shutdown { .. } => {}
        }
    }


    pub(super) async fn handle_control_run(&mut self, target: AgentSessionTarget, control: RunControl) {
        match control {
            RunControl::Stop => {
                let stopped = {
                    let sess = self.sessions.entry(target).or_default();
                    if sess.cancel_active_run() {
                        repair_dangling_tool_calls(&mut sess.messages, "用户已手动停止当前轮次");
                        sess.display_items.push(AgentDisplayItem::SystemNotice {
                            text: "已停止当前智能体执行。".to_string(),
                            is_error: false,
                        });
                        true
                    } else {
                        false
                    }
                };
                if stopped {
                    self.persist_session(target);
                    self.publish_snapshot(target, true, true);
                }
            }

            RunControl::InterruptCommand(kind) => {
                let mut ctrl_c_pane: Option<PaneId> = None;
                if let Some(sess) = self.sessions.get_mut(&target)
                    && let Some(run) = &mut sess.active_run
                    && let ActiveRunPhase::WaitingCommand {
                        pane_id,
                        is_direct,
                        interrupt_tx,
                        ..
                    } = &mut run.phase
                {
                    if kind == CommandInterruptKind::SendCtrlC && !*is_direct {
                        ctrl_c_pane = Some(*pane_id);
                    }
                    if let Some(tx) = interrupt_tx.take() {
                        let _ = tx.send(kind);
                    }
                }
                if let Some(pid) = ctrl_c_pane {
                    self.mark_pane_busy(pid, false);
                }
            }

            RunControl::UndoLastPatch => {
                let entry = self
                    .sessions
                    .get_mut(&target)
                    .and_then(|s| s.undo_stack.pop());
                let Some(entry) = entry else {
                    return;
                };
                let path_disp = entry.path.display().to_string();
                let res = tokio::task::spawn_blocking(move || undo_file_patch(&entry))
                    .await
                    .unwrap_or_else(|e| Err(format!("undo worker failed: {e}")));
                match res {
                    Ok(summary) => {
                        if let Some(sess) = self.sessions.get_mut(&target) {
                            sess.display_items.push(AgentDisplayItem::SystemNotice {
                                text: format!("↶ {summary}"),
                                is_error: false,
                            });
                        }
                        self.persist_session(target);
                        let _ = self.event_tx.send(RuntimeEvent::Toast {
                            message: format!("↶ 已撤回修改: {path_disp}"),
                        });
                    }
                    Err(err) => {
                        if let Some(sess) = self.sessions.get_mut(&target) {
                            sess.display_items.push(AgentDisplayItem::SystemNotice {
                                text: format!("撤回失败 ({path_disp}): {err}"),
                                is_error: true,
                            });
                        }
                        let _ = self.event_tx.send(RuntimeEvent::Toast {
                            message: "撤回文件修改失败".to_string(),
                        });
                    }
                }
                self.publish_snapshot(target, true, true);
            }

            RunControl::ClearSession => {
                self.sessions.entry(target).or_default().reset_conversation();
                let path = session_path_in_dir(&self.config.session_dir, target);
                delete_workspace_session_at(&path);
                self.publish_snapshot(target, false, true);
                let _ = self.event_tx.send(RuntimeEvent::SessionCleared { target });
            }

            RunControl::ToggleAttachScreen => {
                let sess = self.sessions.entry(target).or_default();
                sess.attach_screen = !sess.attach_screen;
                self.publish_snapshot(target, false, false);
            }

            RunControl::SetAgentMode(mode) => {
                self.set_session_agent_mode(target, mode, true);
            }
        }
    }


    fn handle_configure(&mut self, update: ConfigUpdate) {
        let mut toast: Option<String> = None;
        let mut changed = false;

        match update {
            ConfigUpdate::ReplaceConfig(next) => {
                if self.config.ai.mcp_servers != next.mcp_servers {
                    self.mcp_tools_cache.clear();
                    self.mcp_tools_loaded = false;
                }
                self.config.ai = next;
                changed = true;
            }
            ConfigUpdate::SwitchProfile(name) => {
                if self.config.ai.switch_profile(name.as_deref()) {
                    let eff = self.config.ai.effective_config();
                    let label = self.config.ai.active_display_label();
                    toast = Some(format!(
                        "✦ 已切换 AI 模型: {label} ({})",
                        eff.protocol.label()
                    ));
                    changed = true;
                }
            }
            ConfigUpdate::SetPermissionMode(next) => {
                self.config.ai.set_permission_mode(next);
                toast = Some(match next {
                    AiPermissionMode::Manual => {
                        "已切换为全手动（所有命令与文件操作均需逐条确认）".to_string()
                    }
                    AiPermissionMode::AutoSafe => {
                        "✓ 已切换为只读自动（只读探测自动放行，修改与命令需确认）".to_string()
                    }
                    AiPermissionMode::FullAuto => {
                        "⚡ 已切换为目录内全自动（目录内读写与常规命令自动执行，高危操作仍拦截）"
                            .to_string()
                    }
                });
                changed = true;
            }
            ConfigUpdate::SetAgentMode(next) => {
                if self.config.ai.agent_mode != next {
                    self.config.ai.agent_mode = next;
                    toast = Some(match next {
                        AiAgentMode::Diagnose => {
                            "🔍 已切换为「诊断 / 问答」模式（最多 2 步只读，绝不自动运行命令）"
                                .to_string()
                        }
                        AiAgentMode::Plan => {
                            "📐 已切换为「规划 / 方案」模式（只读调研输出可审批计划，批准后再执行）"
                                .to_string()
                        }
                        AiAgentMode::Execute => {
                            "⚡ 已切换为「动手执行」模式（受控执行与改码，拒绝即停）".to_string()
                        }
                    });
                    changed = true;
                }
            }
            ConfigUpdate::InvalidateMcpCache => {
                self.mcp_tools_cache.clear();
                self.mcp_tools_loaded = false;
            }
        }

        if changed {
            if let Ok(mut cfg) = self.shared.ai_config.write() {
                *cfg = self.config.ai.clone();
            }
            let _ = self.event_tx.send(RuntimeEvent::ConfigChanged {
                config: self.config.ai.clone(),
                toast,
            });
        }
    }
}
