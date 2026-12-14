use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc};
use wmux_app::ai::{AiStreamEvent, AssistantTurnOutput, ToolCall};
use wmux_app::ai_runtime::{
    ActionDecision, AgentDisplayItem, AgentRuntime, AgentSessionTarget, ApprovalTarget,
    BoxFuture, ConfigUpdate, DispatchOutcome, HostError, LlmError, LlmProvider, LlmRequest,
    LlmStreamItem, McpDiscoveryReport, McpError, McpRegistry, Nl2CmdStatus, OneShotAssist,
    PendingAgentAction, RunControl, RuntimeConfig, RuntimeEvent, RuntimePorts, TerminalEvent,
    TerminalHost, ToolStepStatus, UserInput, WorkspaceTerminalState, session_path_in_dir,
};
use wmux_app::config::{AiAgentMode, AiConfig, AiModelProfile, AiPermissionMode, AiProtocol, McpServerConfig};
use wmux_app::mcp_client::McpToolSpec;
use wmux_protocol::layout::SplitAxis;
use wmux_protocol::model::{
    AgentStatus, BlockId, BlockLine, BlockSpan, BlockState, CellFlags, CommandBlock,
    CommandBlockSummary, PaneId, PaneInfo, PaneLifecycle, Rgb, ShellProfile, TabId, WorkspaceId,
};

fn plain_block_line(text: impl Into<String>) -> BlockLine {
    BlockLine {
        spans: vec![BlockSpan {
            text: text.into(),
            fg: Rgb::new(255, 255, 255),
            bg: Rgb::new(0, 0, 0),
            flags: CellFlags::default(),
        }],
    }
}

fn make_pane(ws_id: WorkspaceId, pane_id: PaneId, title: &str, cwd: Option<String>) -> PaneInfo {
    PaneInfo {
        id: pane_id,
        workspace_id: ws_id,
        tab_id: TabId::new(),
        title: title.to_string(),
        shell: ShellProfile {
            id: "pwsh".to_string(),
            name: "PowerShell".to_string(),
            program: "pwsh.exe".to_string(),
            args: Vec::new(),
            env: Vec::new(),
        },
        cwd,
        lifecycle: PaneLifecycle::Running,
        agent_status: AgentStatus::Idle,
        status_message: None,
        unread: false,
        cols: 120,
        rows: 30,
        active_block: None,
    }
}

// ---------------------------------------------------------------------------
// Test Adapters at the 3 External Seams
// ---------------------------------------------------------------------------

struct ScriptedLlmProvider {
    turns: Mutex<VecDeque<Result<AssistantTurnOutput, LlmError>>>,
    recorded_requests: Mutex<Vec<LlmRequest>>,
}

impl ScriptedLlmProvider {
    fn new(turns: Vec<AssistantTurnOutput>) -> Self {
        Self {
            turns: Mutex::new(turns.into_iter().map(Ok).collect()),
            recorded_requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<LlmRequest> {
        self.recorded_requests.lock().unwrap().clone()
    }
}

impl LlmProvider for ScriptedLlmProvider {
    fn stream_turn(
        &self,
        request: LlmRequest,
        _cancel: Arc<AtomicBool>,
    ) -> mpsc::UnboundedReceiver<Result<LlmStreamItem, LlmError>> {
        self.recorded_requests.lock().unwrap().push(request);
        let next = self
            .turns
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(text_turn("(no scripted turn remaining)")));
        let (tx, rx) = mpsc::unbounded_channel();
        match next {
            Ok(out) => {
                if !out.content.is_empty() {
                    let _ = tx.send(Ok(LlmStreamItem::Delta(AiStreamEvent::ContentDelta(
                        out.content.clone(),
                    ))));
                }
                let _ = tx.send(Ok(LlmStreamItem::Finished(out)));
            }
            Err(err) => {
                let _ = tx.send(Err(err));
            }
        }
        rx
    }
}

fn text_turn(content: &str) -> AssistantTurnOutput {
    AssistantTurnOutput {
        content: content.to_string(),
        reasoning: String::new(),
        tool_calls: Vec::new(),
        tools_downgraded: false,
    }
}

fn tool_turn(calls: Vec<(&str, &str, serde_json::Value)>) -> AssistantTurnOutput {
    AssistantTurnOutput {
        content: String::new(),
        reasoning: String::new(),
        tool_calls: calls
            .into_iter()
            .map(|(id, name, args)| ToolCall {
                id: id.to_string(),
                name: name.to_string(),
                arguments: args.to_string(),
            })
            .collect(),
        tools_downgraded: false,
    }
}

struct FakeMcpRegistry {
    tools: Vec<McpToolSpec>,
    calls: Mutex<Vec<(String, String, serde_json::Value)>>,
}

impl FakeMcpRegistry {
    fn empty() -> Self {
        Self {
            tools: Vec::new(),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn with_tools(tools: Vec<McpToolSpec>) -> Self {
        Self {
            tools,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn recorded_calls(&self) -> Vec<(String, String, serde_json::Value)> {
        self.calls.lock().unwrap().clone()
    }
}

impl McpRegistry for FakeMcpRegistry {
    fn discover_tools<'a>(
        &'a self,
        _servers: &'a [McpServerConfig],
        _cancel: Arc<AtomicBool>,
    ) -> BoxFuture<'a, McpDiscoveryReport> {
        let tools = self.tools.clone();
        Box::pin(async move {
            McpDiscoveryReport {
                tools,
                warnings: Vec::new(),
            }
        })
    }

    fn call_tool<'a>(
        &'a self,
        server: &'a McpServerConfig,
        tool_name: &'a str,
        arguments: serde_json::Value,
        _cancel: Arc<AtomicBool>,
    ) -> BoxFuture<'a, Result<String, McpError>> {
        self.calls
            .lock()
            .unwrap()
            .push((server.name.clone(), tool_name.to_string(), arguments.clone()));
        let reply = format!("mcp_ok:{}:{}", tool_name, arguments);
        Box::pin(async move { Ok(reply) })
    }
}

struct InMemoryTerminalHost {
    state: Mutex<HashMap<WorkspaceId, WorkspaceTerminalState>>,
    pane_to_ws: Mutex<HashMap<PaneId, WorkspaceId>>,
    sent_inputs: Mutex<Vec<(PaneId, Vec<u8>)>>,
    captured_text: Mutex<HashMap<PaneId, String>>,
    auto_finish_command: Mutex<Option<(i32, String, BlockId)>>,
    events_tx: broadcast::Sender<TerminalEvent>,
}

impl InMemoryTerminalHost {
    fn with_single_pane(ws_id: WorkspaceId, pane_id: PaneId, cwd: &Path) -> Self {
        let (events_tx, _) = broadcast::channel(64);
        let cwd_str = cwd.to_string_lossy().into_owned();
        let pane = make_pane(ws_id, pane_id, "pwsh", Some(cwd_str.clone()));
        let mut ws_state = WorkspaceTerminalState {
            ws_id,
            workspace_cwd: Some(cwd_str),
            panes: vec![pane],
            active_pane: Some(pane_id),
            screens: HashMap::new(),
            blocks: HashMap::new(),
            active_blocks: HashMap::new(),
        };
        ws_state.blocks.insert(pane_id, Vec::new());

        let mut map = HashMap::new();
        map.insert(ws_id, ws_state);
        let mut p2w = HashMap::new();
        p2w.insert(pane_id, ws_id);

        Self {
            state: Mutex::new(map),
            pane_to_ws: Mutex::new(p2w),
            sent_inputs: Mutex::new(Vec::new()),
            captured_text: Mutex::new(HashMap::new()),
            auto_finish_command: Mutex::new(None),
            events_tx,
        }
    }

    fn set_pane_cwd(&self, ws_id: WorkspaceId, pane_id: PaneId, new_cwd: &Path) {
        let mut st = self.state.lock().unwrap();
        if let Some(ws) = st.get_mut(&ws_id)
            && let Some(p) = ws.panes.iter_mut().find(|p| p.id == pane_id)
        {
            p.cwd = Some(new_cwd.to_string_lossy().into_owned());
        }
    }

    fn set_auto_finish(&self, exit_code: i32, output: &str, new_block_id: BlockId) {
        *self.auto_finish_command.lock().unwrap() =
            Some((exit_code, output.to_string(), new_block_id));
    }

    fn sent_inputs(&self) -> Vec<(PaneId, Vec<u8>)> {
        self.sent_inputs.lock().unwrap().clone()
    }
}

impl TerminalHost for InMemoryTerminalHost {
    fn workspace_snapshot(&self, ws_id: WorkspaceId) -> Result<WorkspaceTerminalState, HostError> {
        self.state
            .lock()
            .unwrap()
            .get(&ws_id)
            .cloned()
            .ok_or(HostError::WorkspaceNotFound(ws_id))
    }

    fn workspace_of_pane(&self, pane_id: PaneId) -> Option<WorkspaceId> {
        self.pane_to_ws.lock().unwrap().get(&pane_id).copied()
    }

    fn capture_pane<'a>(
        &'a self,
        pane_id: PaneId,
        _lines: usize,
    ) -> BoxFuture<'a, Result<String, HostError>> {
        let txt = self
            .captured_text
            .lock()
            .unwrap()
            .get(&pane_id)
            .cloned()
            .unwrap_or_default();
        Box::pin(async move { Ok(txt) })
    }

    fn split_pane<'a>(
        &'a self,
        pane_id: PaneId,
        _axis: SplitAxis,
        cwd: Option<String>,
    ) -> BoxFuture<'a, Result<PaneInfo, HostError>> {
        let ws_id = self.workspace_of_pane(pane_id);
        Box::pin(async move {
            let ws_id = ws_id.ok_or(HostError::PaneNotFound(pane_id))?;
            let new_pane = make_pane(ws_id, PaneId::new(), "split", cwd);
            self.pane_to_ws.lock().unwrap().insert(new_pane.id, ws_id);
            if let Some(ws) = self.state.lock().unwrap().get_mut(&ws_id) {
                ws.panes.push(new_pane.clone());
            }
            Ok(new_pane)
        })
    }

    fn send_input<'a>(
        &'a self,
        pane_id: PaneId,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.sent_inputs
            .lock()
            .unwrap()
            .push((pane_id, bytes.clone()));

        if let Some((exit_code, output, new_block_id)) =
            self.auto_finish_command.lock().unwrap().clone()
        {
            self.captured_text
                .lock()
                .unwrap()
                .insert(pane_id, output.clone());
            if let Some(ws_id) = self.workspace_of_pane(pane_id)
                && let Some(ws) = self.state.lock().unwrap().get_mut(&ws_id)
            {
                ws.blocks.entry(pane_id).or_default().push(CommandBlock {
                    summary: CommandBlockSummary {
                        id: new_block_id,
                        pane_id,
                        command: String::from_utf8_lossy(&bytes).trim().to_string(),
                        cwd: ws.workspace_cwd.clone(),
                        git_branch: None,
                        started_at_ms: 1000,
                        finished_at_ms: Some(1050),
                        state: BlockState::Completed {
                            exit_code: Some(exit_code),
                        },
                        total_lines: 1,
                        truncated_head_lines: 0,
                        alt_screen_used: false,
                        process: None,
                    },
                    lines: vec![plain_block_line(output)],
                });
            }
            let _ = self.events_tx.send(TerminalEvent::CommandFinished {
                pane_id,
                exit_code: Some(exit_code),
            });
        }
        Box::pin(async { Ok(()) })
    }

    fn focus_pane<'a>(&'a self, _pane_id: PaneId) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }

    fn stop_pane_process<'a>(
        &'a self,
        _pane_id: PaneId,
        _force: bool,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }

    fn restart_pane_block<'a>(
        &'a self,
        _pane_id: PaneId,
        _block_id: Option<BlockId>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<TerminalEvent> {
        self.events_tx.subscribe()
    }
}

fn test_ai_config(mode: AiAgentMode, perm: AiPermissionMode) -> AiConfig {
    let mut cfg = AiConfig {
        enabled: true,
        protocol: AiProtocol::OpenAiCompatible,
        base_url: "http://127.0.0.1:9/v1".to_string(),
        model: "test-model".to_string(),
        api_key: "sk-test-1234567890".to_string(),
        agent_mode: mode,
        ghost_suggestions: true,
        fast_profile: Some("fast".to_string()),
        profiles: vec![AiModelProfile {
            name: "fast".to_string(),
            protocol: AiProtocol::OpenAiCompatible,
            base_url: "http://127.0.0.1:9/v1".to_string(),
            model: "test-fast".to_string(),
            api_key: "sk-fast-1234567890".to_string(),
        }],
        ..AiConfig::default()
    };
    cfg.set_permission_mode(perm);
    cfg
}

// ---------------------------------------------------------------------------
// Headless Integration Tests across the Real `AgentRuntime` Seam
// ---------------------------------------------------------------------------

#[tokio::test]
async fn edit_file_approval_applies_real_patch_persists_session_and_supports_undo() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    let main_rs = repo_dir.join("main.rs");
    std::fs::write(&main_rs, "fn main() {\n    println!(\"v1\");\n}\n").unwrap();

    let ws_id = WorkspaceId::new();
    let pane_id = PaneId::new();
    let target = AgentSessionTarget::Workspace(ws_id);

    let terminal = Arc::new(InMemoryTerminalHost::with_single_pane(
        ws_id, pane_id, &repo_dir,
    ));
    let llm = Arc::new(ScriptedLlmProvider::new(vec![
        tool_turn(vec![(
            "c1",
            "edit_file",
            json!({ "path": "main.rs", "old_text": "v1", "new_text": "v2" }),
        )]),
        text_turn("已将 main.rs 升级为 v2。"),
    ]));

    let session_dir = tmp.path().join("sessions");
    let (rt, _events) = AgentRuntime::spawn_with_ports(
        RuntimeConfig::for_tests(
            test_ai_config(AiAgentMode::Execute, AiPermissionMode::AutoSafe),
            session_dir.clone(),
        ),
        RuntimePorts {
            terminal,
            llm: llm.clone(),
            mcp: Arc::new(FakeMcpRegistry::empty()),
        },
        tokio::runtime::Handle::current(),
    );

    assert_eq!(
        rt.submit(target, UserInput::sidebar("把 main.rs 的 v1 改成 v2")),
        DispatchOutcome::Accepted
    );

    // 1. Pauses on diff approval card in AutoSafe mode.
    let paused = rt.wait_idle(target).await;
    assert!(matches!(
        paused.pending_action,
        Some(PendingAgentAction::Approval {
            target: ApprovalTarget::WritePatch { .. },
            ..
        })
    ));
    assert!(std::fs::read_to_string(&main_rs).unwrap().contains("v1"));

    // 2. Approving executes the REAL patch on disk and finishes the turn.
    rt.resolve_action(target, ActionDecision::Approve);
    let done = rt.wait_idle(target).await;
    assert!(done.pending_action.is_none());
    assert!(std::fs::read_to_string(&main_rs).unwrap().contains("v2"));
    assert_eq!(done.undo_top.as_ref().map(|(_, n)| *n), Some(1));

    // Session JSON was persisted and scrubbed of API keys.
    let persisted = std::fs::read_to_string(session_path_in_dir(&session_dir, target)).unwrap();
    assert!(!persisted.contains("sk-test-1234567890"));
    assert!(persisted.contains("已将 main.rs 升级为 v2"));

    // 3. Undo restores original file contents on disk.
    rt.control_run(target, RunControl::UndoLastPatch);
    let after_undo = rt.wait_idle(target).await;
    assert!(after_undo.undo_top.is_none());
    assert!(std::fs::read_to_string(&main_rs).unwrap().contains("v1"));

    rt.shutdown().await;
}

#[tokio::test]
async fn plan_mode_blocks_writes_and_approving_plan_switches_to_execute() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    let ws_id = WorkspaceId::new();
    let pane_id = PaneId::new();
    let target = AgentSessionTarget::Workspace(ws_id);

    let terminal = Arc::new(InMemoryTerminalHost::with_single_pane(
        ws_id, pane_id, &repo_dir,
    ));
    let llm = Arc::new(ScriptedLlmProvider::new(vec![
        // Turn 1: model tries to write a file in Plan mode -> Host must physically block it!
        tool_turn(vec![(
            "c1",
            "write_file",
            json!({ "path": "forbidden.txt", "content": "nope" }),
        )]),
        // Turn 2: forced text-only wrap-up produces the Plan for approval.
        text_turn("## 执行计划\n1. 创建 target.txt"),
        // Turn 3: after user approves PlanApproval -> mode becomes Execute -> model writes file!
        tool_turn(vec![(
            "c2",
            "write_file",
            json!({ "path": "target.txt", "content": "approved!" }),
        )]),
        text_turn("计划已落地完成。"),
    ]));

    let (rt, _events) = AgentRuntime::spawn_with_ports(
        RuntimeConfig::for_tests(
            test_ai_config(AiAgentMode::Plan, AiPermissionMode::FullAuto),
            tmp.path().join("sessions"),
        ),
        RuntimePorts {
            terminal,
            llm: llm.clone(),
            mcp: Arc::new(FakeMcpRegistry::empty()),
        },
        tokio::runtime::Handle::current(),
    );

    rt.submit(target, UserInput::sidebar("帮我规划新建文件"));
    let plan_snap = rt.wait_idle(target).await;
    assert!(
        !repo_dir.join("forbidden.txt").exists(),
        "Plan mode must block file writes"
    );
    assert!(matches!(
        plan_snap.pending_action,
        Some(PendingAgentAction::PlanApproval { .. })
    ));

    // Approving the plan switches ONLY this session's agent_mode to Execute while leaving
    // the global default untouched so other concurrent panes are never disrupted.
    rt.resolve_action(target, ActionDecision::Approve);
    let exec_snap = rt.wait_idle(target).await;
    assert_eq!(rt.config().agent_mode, AiAgentMode::Plan);
    assert_eq!(exec_snap.agent_mode, AiAgentMode::Execute);
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("target.txt")).unwrap(),
        "approved!"
    );

    rt.shutdown().await;
}

#[tokio::test]
async fn approval_freshness_fails_closed_when_pane_cwd_drifts() {
    let tmp = tempfile::tempdir().unwrap();
    let dir_a = tmp.path().join("a");
    let dir_b = tmp.path().join("b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();

    let ws_id = WorkspaceId::new();
    let pane_id = PaneId::new();
    let target = AgentSessionTarget::Workspace(ws_id);

    let terminal = Arc::new(InMemoryTerminalHost::with_single_pane(
        ws_id, pane_id, &dir_a,
    ));
    let llm = Arc::new(ScriptedLlmProvider::new(vec![
        tool_turn(vec![(
            "c1",
            "run_command",
            json!({ "command": "cargo test", "target_mode": "pane" }),
        )]),
        text_turn("目录已变化，已中止命令执行。"),
    ]));

    let (rt, _events) = AgentRuntime::spawn_with_ports(
        RuntimeConfig::for_tests(
            test_ai_config(AiAgentMode::Execute, AiPermissionMode::Manual),
            tmp.path().join("sessions"),
        ),
        RuntimePorts {
            terminal: terminal.clone(),
            llm,
            mcp: Arc::new(FakeMcpRegistry::empty()),
        },
        tokio::runtime::Handle::current(),
    );

    rt.submit(target, UserInput::sidebar("运行 cargo test"));
    let paused = rt.wait_idle(target).await;
    assert!(matches!(
        paused.pending_action,
        Some(PendingAgentAction::Approval {
            target: ApprovalTarget::RunCommand { .. },
            ..
        })
    ));

    // Drift CWD before approval -> must fail closed without sending bytes!
    terminal.set_pane_cwd(ws_id, pane_id, &dir_b);
    rt.resolve_action(target, ActionDecision::Approve);
    let done = rt.wait_idle(target).await;

    assert!(
        terminal.sent_inputs().is_empty(),
        "stale approval must never send input to drifted pane"
    );
    assert_eq!(
        done.last_trace
            .as_ref()
            .map(|t| t.approval_freshness_rejects),
        Some(1)
    );

    rt.shutdown().await;
}

#[tokio::test]
async fn reject_stops_loop_and_strips_tools_for_wrap_up() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    let ws_id = WorkspaceId::new();
    let pane_id = PaneId::new();
    let target = AgentSessionTarget::Workspace(ws_id);

    let terminal = Arc::new(InMemoryTerminalHost::with_single_pane(
        ws_id, pane_id, &repo_dir,
    ));
    let llm = Arc::new(ScriptedLlmProvider::new(vec![
        tool_turn(vec![
            (
                "c1",
                "run_command",
                json!({ "command": "rm -rf build", "target_mode": "pane" }),
            ),
            (
                "c2",
                "write_file",
                json!({ "path": "x.txt", "content": "should not run" }),
            ),
        ]),
        text_turn("已停手，你可以手动执行清理。"),
    ]));

    let (rt, _events) = AgentRuntime::spawn_with_ports(
        RuntimeConfig::for_tests(
            test_ai_config(AiAgentMode::Execute, AiPermissionMode::Manual),
            tmp.path().join("sessions"),
        ),
        RuntimePorts {
            terminal,
            llm: llm.clone(),
            mcp: Arc::new(FakeMcpRegistry::empty()),
        },
        tokio::runtime::Handle::current(),
    );

    rt.submit(target, UserInput::sidebar("清理并写入"));
    let paused = rt.wait_idle(target).await;
    assert!(paused.pending_action.is_some());

    rt.resolve_action(target, ActionDecision::Reject);
    let done = rt.wait_idle(target).await;

    assert!(!repo_dir.join("x.txt").exists());
    // Second LLM call must have tools stripped (`tools.is_empty()`).
    let reqs = llm.requests();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1].tools.is_empty());
    assert!(done.display_items.iter().any(|it| matches!(
        it,
        AgentDisplayItem::ToolStep {
            call_id,
            status: ToolStepStatus::Rejected,
            ..
        } if call_id == "c2"
    )));

    rt.shutdown().await;
}

#[tokio::test]
async fn parallel_readonly_batch_includes_search_symbols_and_read_file() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("lib.rs"),
        "pub struct QuantumWidget;\npub fn compute_answer() -> i32 { 42 }\n",
    )
    .unwrap();

    let ws_id = WorkspaceId::new();
    let pane_id = PaneId::new();
    let target = AgentSessionTarget::Workspace(ws_id);

    let terminal = Arc::new(InMemoryTerminalHost::with_single_pane(
        ws_id, pane_id, &repo_dir,
    ));
    let llm = Arc::new(ScriptedLlmProvider::new(vec![
        tool_turn(vec![
            ("c1", "read_file", json!({ "path": "lib.rs" })),
            ("c2", "list_directory", json!({ "path": "." })),
            ("c3", "search_symbols", json!({ "query": "QuantumWidget" })),
        ]),
        text_turn("已并发读取并检索到 QuantumWidget。"),
    ]));

    let (rt, _events) = AgentRuntime::spawn_with_ports(
        RuntimeConfig::for_tests(
            test_ai_config(AiAgentMode::Execute, AiPermissionMode::AutoSafe),
            tmp.path().join("sessions"),
        ),
        RuntimePorts {
            terminal,
            llm: llm.clone(),
            mcp: Arc::new(FakeMcpRegistry::empty()),
        },
        tokio::runtime::Handle::current(),
    );

    rt.submit(target, UserInput::sidebar("查看仓库符号"));
    let done = rt.wait_idle(target).await;

    let trace = done.last_trace.as_ref().expect("trace recorded");
    assert_eq!(trace.parallel_batches, 1);
    assert_eq!(trace.tool_calls_total, 3);
    assert_eq!(trace.tool_errors, 0);

    // Verify second LLM call received all 3 tool outputs in exact order c1, c2, c3.
    let reqs = llm.requests();
    let tool_msgs: Vec<_> = reqs[1]
        .messages
        .iter()
        .filter(|m| m.tool_call_id.is_some())
        .collect();
    assert_eq!(tool_msgs.len(), 3);
    assert_eq!(tool_msgs[0].tool_call_id.as_deref(), Some("c1"));
    assert_eq!(tool_msgs[1].tool_call_id.as_deref(), Some("c2"));
    assert_eq!(tool_msgs[2].tool_call_id.as_deref(), Some("c3"));
    assert!(tool_msgs[2].content.contains("QuantumWidget"));

    rt.shutdown().await;
}

#[tokio::test]
async fn event_driven_pane_command_splits_inline_turn_without_polling() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    let ws_id = WorkspaceId::new();
    let pane_id = PaneId::new();
    let target = AgentSessionTarget::Pane { ws_id, pane_id };

    let terminal = Arc::new(InMemoryTerminalHost::with_single_pane(
        ws_id, pane_id, &repo_dir,
    ));
    terminal.set_auto_finish(0, "ok: 12 tests passed", BlockId(77));

    let llm = Arc::new(ScriptedLlmProvider::new(vec![
        tool_turn(vec![(
            "c1",
            "run_command",
            json!({ "command": "echo hi", "target_mode": "pane" }),
        )]),
        text_turn("命令在分屏中成功完成。"),
    ]));

    let (rt, _events) = AgentRuntime::spawn_with_ports(
        RuntimeConfig::for_tests(
            test_ai_config(AiAgentMode::Execute, AiPermissionMode::FullAuto),
            tmp.path().join("sessions"),
        ),
        RuntimePorts {
            terminal: terminal.clone(),
            llm,
            mcp: Arc::new(FakeMcpRegistry::empty()),
        },
        tokio::runtime::Handle::current(),
    );

    rt.submit(target, UserInput::inline(pane_id, "跑一下测试", Vec::new()));
    let done = rt.wait_idle(target).await;

    assert_eq!(terminal.sent_inputs().len(), 1);
    assert_eq!(done.inline_turns.len(), 2);
    assert_eq!(done.inline_turns[0].linked_blocks, vec![BlockId(77)]);
    assert!(done.inline_turns[1].is_continuation);
    assert_eq!(done.inline_turns[1].after_terminal_block, Some(BlockId(77)));
    assert!(!rt.is_pane_busy(pane_id));

    rt.shutdown().await;
}

#[tokio::test]
async fn loop_guard_circuit_breaks_identical_repeated_tool_calls() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(repo_dir.join("a.txt"), "hello").unwrap();

    let ws_id = WorkspaceId::new();
    let pane_id = PaneId::new();
    let target = AgentSessionTarget::Workspace(ws_id);

    let terminal = Arc::new(InMemoryTerminalHost::with_single_pane(
        ws_id, pane_id, &repo_dir,
    ));
    let llm = Arc::new(ScriptedLlmProvider::new(vec![
        tool_turn(vec![("c1", "read_file", json!({ "path": "a.txt" }))]),
        tool_turn(vec![("c2", "read_file", json!({ "path": "a.txt" }))]),
        tool_turn(vec![("c3", "read_file", json!({ "path": "a.txt" }))]),
        text_turn("已根据文件内容给出最终回答。"),
    ]));

    let (rt, _events) = AgentRuntime::spawn_with_ports(
        RuntimeConfig::for_tests(
            test_ai_config(AiAgentMode::Execute, AiPermissionMode::AutoSafe),
            tmp.path().join("sessions"),
        ),
        RuntimePorts {
            terminal,
            llm: llm.clone(),
            mcp: Arc::new(FakeMcpRegistry::empty()),
        },
        tokio::runtime::Handle::current(),
    );

    rt.submit(target, UserInput::sidebar("读文件"));
    let done = rt.wait_idle(target).await;

    let trace = done.last_trace.as_ref().expect("trace recorded");
    assert_eq!(trace.loop_circuit_breaks, 1);
    // 4th LLM call must have tools stripped due to circuit break.
    assert!(llm.requests()[3].tools.is_empty());

    rt.shutdown().await;
}

#[tokio::test]
async fn slash_rules_mcp_discovery_and_one_shot_assists_work_headlessly() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(repo_dir.join("AGENTS.md"), "# Always run cargo test\n").unwrap();

    let ws_id = WorkspaceId::new();
    let pane_id = PaneId::new();
    let target = AgentSessionTarget::Pane { ws_id, pane_id };

    let terminal = Arc::new(InMemoryTerminalHost::with_single_pane(
        ws_id, pane_id, &repo_dir,
    ));

    let mcp_spec = McpToolSpec {
        server_name: "docs".to_string(),
        tool_name: "lookup".to_string(),
        namespaced_name: "mcp__docs__lookup".to_string(),
        description: "Lookup API docs".to_string(),
        input_schema: json!({ "type": "object", "properties": { "q": { "type": "string" } } }),
    };
    let mcp = Arc::new(FakeMcpRegistry::with_tools(vec![mcp_spec]));

    let mut cfg = test_ai_config(AiAgentMode::Execute, AiPermissionMode::FullAuto);
    cfg.mcp_servers.push(McpServerConfig {
        name: "docs".to_string(),
        command: "fake-mcp".to_string(),
        args: Vec::new(),
        env: HashMap::new(),
        enabled: true,
    });

    let llm = Arc::new(ScriptedLlmProvider::new(vec![
        // 1. MCP tool call turn
        tool_turn(vec![("m1", "mcp__docs__lookup", json!({ "q": "gpui" }))]),
        text_turn("文档查询完成。"),
        // 2. NL2Cmd assist
        text_turn("```powershell\nGet-ChildItem -Recurse\n```"),
        // 3. Ghost suggestion assist
        text_turn("cargo test --workspace"),
        // 4. Quick-fix assist
        text_turn("cargo check --all-targets"),
    ]));

    let (rt, mut events) = AgentRuntime::spawn_with_ports(
        RuntimeConfig::for_tests(cfg, tmp.path().join("sessions")),
        RuntimePorts {
            terminal,
            llm,
            mcp: mcp.clone(),
        },
        tokio::runtime::Handle::current(),
    );

    // 1. `/rules` detects real AGENTS.md in TempDir.
    rt.submit(target, UserInput::universal(pane_id, "/rules", Vec::new()));
    let rules_snap = rt.wait_idle(target).await;
    assert!(rules_snap.display_items.iter().any(|it| matches!(
        it,
        AgentDisplayItem::SystemNotice { text, is_error: false } if text.contains("AGENTS.md")
    )));

    // 2. MCP discovery + invocation through FakeMcpRegistry seam.
    rt.submit(target, UserInput::inline(pane_id, "查 gpui 文档", Vec::new()));
    let _ = rt.wait_idle(target).await;
    assert_eq!(mcp.recorded_calls().len(), 1);
    assert_eq!(mcp.recorded_calls()[0].1, "lookup");

    // 3. One-shot assists: NL2Cmd, GhostSuggestion, FailedBlockQuickFix.
    rt.assist(OneShotAssist::Nl2Cmd {
        pane_id,
        intent: "列出所有文件".to_string(),
    });
    rt.assist(OneShotAssist::GhostSuggestion {
        pane_id,
        prefix: "cargo t".to_string(),
        after_block_finish: false,
    });
    rt.assist(OneShotAssist::FailedBlockQuickFix {
        pane_id,
        block: CommandBlock {
            summary: CommandBlockSummary {
                id: BlockId(9),
                pane_id,
                command: "cargo build".to_string(),
                cwd: None,
                git_branch: None,
                started_at_ms: 1,
                finished_at_ms: Some(2),
                state: BlockState::Completed {
                    exit_code: Some(101),
                },
                total_lines: 1,
                truncated_head_lines: 0,
                alt_screen_used: false,
                process: None,
            },
            lines: vec![plain_block_line("error: missing target")],
        },
    });

    let mut saw_nl2cmd = false;
    let mut saw_ghost = false;
    let mut saw_quickfix = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while !(saw_nl2cmd && saw_ghost && saw_quickfix) {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("assist events should arrive promptly")
            .expect("channel open");
        match ev {
            RuntimeEvent::Nl2CmdUpdated {
                status: Nl2CmdStatus::Generated { command, .. },
                ..
            } => {
                assert_eq!(command, "Get-ChildItem -Recurse");
                saw_nl2cmd = true;
            }
            RuntimeEvent::GhostSuggestionReady { suggestion, .. } => {
                assert_eq!(suggestion, "cargo test --workspace");
                saw_ghost = true;
            }
            RuntimeEvent::QuickFixReady {
                block_id, command, ..
            } => {
                assert_eq!(block_id, BlockId(9));
                assert_eq!(command, "cargo check --all-targets");
                saw_quickfix = true;
            }
            _ => {}
        }
    }
    assert_eq!(
        rt.quick_fix(pane_id, BlockId(9)).as_deref(),
        Some("cargo check --all-targets")
    );

    // 4. ConfigUpdate::SetAgentMode updates shared config cleanly.
    rt.configure(ConfigUpdate::SetAgentMode(AiAgentMode::Diagnose));
    let _ = rt.wait_idle(target).await;
    assert_eq!(rt.config().agent_mode, AiAgentMode::Diagnose);

    rt.shutdown().await;
}

#[tokio::test]
async fn per_pane_agent_mode_isolation_prevents_cross_pane_interference() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    let ws_id = WorkspaceId::new();
    let pane_a = PaneId::new();
    let pane_b = PaneId::new();
    let target_a = AgentSessionTarget::Pane {
        ws_id,
        pane_id: pane_a,
    };
    let target_b = AgentSessionTarget::Pane {
        ws_id,
        pane_id: pane_b,
    };

    let terminal = Arc::new(InMemoryTerminalHost::with_single_pane(
        ws_id, pane_a, &repo_dir,
    ));
    {
        let mut st = terminal.state.lock().unwrap();
        st.get_mut(&ws_id).unwrap().panes.push(make_pane(
            ws_id,
            pane_b,
            "pane-b",
            Some(repo_dir.to_string_lossy().into_owned()),
        ));
    }

    let llm = Arc::new(ScriptedLlmProvider::new(vec![
        // Pane A in Plan mode produces a plan for approval.
        text_turn("## 计划\n1. 修改 lib.rs"),
        // Pane B in Execute mode writes a file immediately (FullAuto).
        tool_turn(vec![(
            "b1",
            "write_file",
            json!({ "path": "pane_b.txt", "content": "from-pane-b" }),
        )]),
        text_turn("Pane B 完成写入。"),
    ]));

    let (rt, _events) = AgentRuntime::spawn_with_ports(
        RuntimeConfig::for_tests(
            test_ai_config(AiAgentMode::Diagnose, AiPermissionMode::FullAuto),
            tmp.path().join("sessions"),
        ),
        RuntimePorts {
            terminal,
            llm: llm.clone(),
            mcp: Arc::new(FakeMcpRegistry::empty()),
        },
        tokio::runtime::Handle::current(),
    );

    // Switch Pane A to Plan via slash command; Pane B to Execute via RunControl.
    rt.submit(target_a, UserInput::inline(pane_a, "/plan 规划重构", vec![]));
    let snap_a = rt.wait_idle(target_a).await;
    assert_eq!(snap_a.agent_mode, AiAgentMode::Plan);
    assert!(matches!(
        snap_a.pending_action,
        Some(PendingAgentAction::PlanApproval { .. })
    ));
    // Global default must remain Diagnose!
    assert_eq!(rt.config().agent_mode, AiAgentMode::Diagnose);

    rt.control_run(target_b, RunControl::SetAgentMode(AiAgentMode::Execute));
    rt.submit(target_b, UserInput::inline(pane_b, "创建 pane_b.txt", vec![]));
    let snap_b = rt.wait_idle(target_b).await;
    assert_eq!(snap_b.agent_mode, AiAgentMode::Execute);
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("pane_b.txt")).unwrap(),
        "from-pane-b"
    );

    // Pane A must STILL be in Plan mode with its PlanApproval intact!
    let snap_a_after = rt.session_snapshot(target_a).unwrap();
    assert_eq!(snap_a_after.agent_mode, AiAgentMode::Plan);
    assert!(matches!(
        snap_a_after.pending_action,
        Some(PendingAgentAction::PlanApproval { .. })
    ));

    rt.shutdown().await;
}

#[tokio::test]
async fn write_patch_approval_freshness_rejects_external_disk_drift_and_records_trace() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    let target_file = repo_dir.join("app.rs");
    std::fs::write(&target_file, "fn version() -> &'static str { \"v1\" }\n").unwrap();

    let ws_id = WorkspaceId::new();
    let pane_id = PaneId::new();
    let target = AgentSessionTarget::Workspace(ws_id);

    let terminal = Arc::new(InMemoryTerminalHost::with_single_pane(
        ws_id, pane_id, &repo_dir,
    ));
    let llm = Arc::new(ScriptedLlmProvider::new(vec![
        tool_turn(vec![(
            "edit1",
            "edit_file",
            json!({
                "path": "app.rs",
                "old_text": "v1",
                "new_text": "v2"
            }),
        )]),
        text_turn("检测到文件已被外部改动，已中止写入。"),
    ]));

    let (rt, _events) = AgentRuntime::spawn_with_ports(
        RuntimeConfig::for_tests(
            test_ai_config(AiAgentMode::Execute, AiPermissionMode::AutoSafe),
            tmp.path().join("sessions"),
        ),
        RuntimePorts {
            terminal,
            llm,
            mcp: Arc::new(FakeMcpRegistry::empty()),
        },
        tokio::runtime::Handle::current(),
    );

    rt.submit(target, UserInput::sidebar("把 app.rs 改成 v2"));
    let paused = rt.wait_idle(target).await;
    assert!(matches!(
        paused.pending_action,
        Some(PendingAgentAction::Approval {
            target: ApprovalTarget::WritePatch { .. },
            ..
        })
    ));

    // Simulate external disk modification while user is reviewing the diff card!
    std::fs::write(&target_file, "fn version() -> &'static str { \"external-v99\" }\n").unwrap();

    rt.resolve_action(target, ActionDecision::Approve);
    let settled = rt.wait_idle(target).await;

    // External content must NOT be overwritten, and trace must record freshness rejection!
    assert_eq!(
        std::fs::read_to_string(&target_file).unwrap(),
        "fn version() -> &'static str { \"external-v99\" }\n"
    );
    let trace = settled.last_trace.as_ref().expect("trace recorded");
    assert_eq!(trace.approval_freshness_rejects, 1);
    assert_eq!(trace.llm_steps, 2);
    assert!(trace.prompt_bytes_total > 0);
    assert_eq!(trace.model_used, "test-model");
    assert_eq!(trace.agent_mode, AiAgentMode::Execute);

    rt.shutdown().await;
}

#[tokio::test]
async fn prompt_step_budget_matches_config_and_one_shot_assists_carry_max_tokens() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    let ws_id = WorkspaceId::new();
    let pane_id = PaneId::new();
    let target = AgentSessionTarget::Pane { ws_id, pane_id };

    let terminal = Arc::new(InMemoryTerminalHost::with_single_pane(
        ws_id, pane_id, &repo_dir,
    ));
    let llm = Arc::new(ScriptedLlmProvider::new(vec![
        text_turn("已收到"),
        text_turn("git status"),
        text_turn("cargo check"),
        text_turn("cargo test"),
    ]));

    let mut cfg = test_ai_config(AiAgentMode::Execute, AiPermissionMode::AutoSafe);
    cfg.max_execute_steps = Some(11);
    cfg.ghost_suggestions = true;
    cfg.fast_profile = Some("fast".to_string());
    cfg.profiles.push(AiModelProfile {
        name: "fast".to_string(),
        protocol: AiProtocol::OpenAiCompatible,
        base_url: "https://mock.local/v1".to_string(),
        model: "mock-fast".to_string(),
        api_key: "sk-fast-0000".to_string(),
    });

    let (rt, mut events) = AgentRuntime::spawn_with_ports(
        RuntimeConfig::for_tests(cfg, tmp.path().join("sessions")),
        RuntimePorts {
            terminal,
            llm: llm.clone(),
            mcp: Arc::new(FakeMcpRegistry::empty()),
        },
        tokio::runtime::Handle::current(),
    );

    // 1. Main AgentTurn must advertise the configured 11-step budget, not hardcoded 6.
    rt.submit(target, UserInput::inline(pane_id, "检查状态", vec![]));
    let _ = rt.wait_idle(target).await;

    // 2. One-shot assists must carry bounded max_tokens & low temperature.
    rt.assist(OneShotAssist::Nl2Cmd {
        pane_id,
        intent: "看 git 状态".to_string(),
    });
    rt.assist(OneShotAssist::GhostSuggestion {
        pane_id,
        prefix: "cargo ".to_string(),
        after_block_finish: false,
    });
    rt.assist(OneShotAssist::FailedBlockQuickFix {
        pane_id,
        block: CommandBlock {
            summary: CommandBlockSummary {
                id: BlockId(42),
                pane_id,
                command: "cargo tst".to_string(),
                cwd: Some(repo_dir.to_string_lossy().into_owned()),
                git_branch: None,
                started_at_ms: 1,
                finished_at_ms: Some(2),
                state: BlockState::Completed { exit_code: Some(1) },
                total_lines: 1,
                truncated_head_lines: 0,
                alt_screen_used: false,
                process: None,
            },
            lines: vec![plain_block_line("error: no such command: `tst`")],
        },
    });

    let mut seen = 0usize;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while seen < 3 {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("assist event timeout")
            .expect("channel open");
        if matches!(
            ev,
            RuntimeEvent::Nl2CmdUpdated {
                status: Nl2CmdStatus::Generated { .. },
                ..
            } | RuntimeEvent::GhostSuggestionReady { .. }
                | RuntimeEvent::QuickFixReady { .. }
        ) {
            seen += 1;
        }
    }

    let reqs = llm.requests();
    assert_eq!(reqs.len(), 4);
    assert!(
        reqs[0].system_prompt.contains("单轮硬上限 11 步"),
        "system prompt must match configured max_execute_steps: {}",
        reqs[0].system_prompt
    );
    assert_eq!(reqs[0].max_tokens, None);
    let assist_max_tokens: Vec<Option<u32>> = reqs[1..].iter().map(|r| r.max_tokens).collect();
    assert!(assist_max_tokens.contains(&Some(96)));
    assert_eq!(
        assist_max_tokens.iter().filter(|m| **m == Some(160)).count(),
        2
    );

    rt.shutdown().await;
}
