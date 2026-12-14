use crate::ai::{ChatMessage, RiskLevel, ToolCall, redact_secret, redact_sensitive_tokens};
use crate::ai_tools::{FileUndoEntry, PreparedFilePatch, check_write_patch_freshness};
use crate::config::AiAgentMode;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::oneshot;
use wmux_protocol::model::{BlockId, PaneId, PaneInfo, TerminalScreen, WorkspaceId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandWaitMode {
    Completion,
    Startup,
}

impl CommandWaitMode {
    pub fn from_arg(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("startup") => Self::Startup,
            _ => Self::Completion,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Completion => "等待完成",
            Self::Startup => "常驻启动观察",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandInterruptKind {
    SkipWait,
    SendCtrlC,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStepStatus {
    Running,
    AwaitingApproval,
    Completed,
    Rejected,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentDisplayItem {
    UserBubble {
        prompt: String,
        attached_screen: bool,
    },
    AssistantBubble {
        id: u64,
        reasoning: String,
        reasoning_expanded: bool,
        content: String,
        streaming: bool,
    },
    ToolStep {
        call_id: String,
        name: String,
        summary: String,
        status: ToolStepStatus,
        output_preview: Option<String>,
        expanded: bool,
    },
    SystemNotice {
        text: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone)]
pub struct ToolExecutionQueue {
    pub run_id: u64,
    pub auto_steps_used: usize,
    pub tools_downgraded: bool,
    pub pending_calls: VecDeque<ToolCall>,
    pub approved_current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneApprovalSnapshot {
    pub pane_id: PaneId,
    pub expected_cwd: Option<String>,
    pub expected_active_block_id: Option<BlockId>,
    pub require_idle: bool,
}

#[derive(Debug, Clone)]
pub enum ApprovalTarget {
    RunCommand {
        pane_id: PaneId,
        pane_label: String,
        command: String,
        wait_mode: CommandWaitMode,
        risk: RiskLevel,
        snapshot: Option<PaneApprovalSnapshot>,
    },
    ProcessControl {
        pane_id: PaneId,
        pane_label: String,
        action_label: String,
        command_preview: String,
        force: bool,
        block_id: Option<BlockId>,
        is_restart: bool,
        snapshot: PaneApprovalSnapshot,
        risk: RiskLevel,
    },
    ReadPath {
        resolved_path: PathBuf,
        reason: String,
        risk: RiskLevel,
    },
    WritePatch {
        patch: Box<PreparedFilePatch>,
        warning: Option<String>,
        risk: RiskLevel,
    },
    McpTool {
        server_name: String,
        tool_name: String,
        arguments_pretty: String,
        risk: RiskLevel,
    },
}

/// Fail-closed freshness validation run right before executing an approved side-effecting tool
/// so stale approvals cannot fire against a closed pane, drifted CWD, busy terminal, or replaced process.
pub fn validate_approval_freshness(
    target: &ApprovalTarget,
    ws_panes: &[PaneInfo],
    screens: &HashMap<PaneId, Arc<TerminalScreen>>,
    busy_panes: &HashSet<PaneId>,
) -> std::result::Result<(), String> {
    match target {
        ApprovalTarget::RunCommand {
            pane_id,
            snapshot: Some(snap),
            ..
        } => {
            let Some(pane) = ws_panes.iter().find(|p| p.id == *pane_id) else {
                return Err(format!(
                    "审批失效：目标分屏 #{} 在等待确认期间已关闭，已中止执行。",
                    pane_id.short()
                ));
            };
            if let Some(exp_cwd) = snap.expected_cwd.as_deref()
                && pane.cwd.as_deref() != Some(exp_cwd)
            {
                return Err(format!(
                    "审批失效：分屏 #{} 工作目录已从 `{exp_cwd}` 变更为 `{}`，请重新核对后执行。",
                    pane_id.short(),
                    pane.cwd.as_deref().unwrap_or("(未知)")
                ));
            }
            if snap.require_idle {
                let scr = screens.get(pane_id).map(|s| s.as_ref());
                if let Some(reason) = crate::ai_tools::detect_pane_busy_reason(
                    pane,
                    scr,
                    busy_panes.contains(pane_id),
                ) {
                    return Err(format!(
                        "审批失效：等待确认期间分屏已变为忙碌（{reason}），已拒绝向其注入命令。"
                    ));
                }
            }
            Ok(())
        }
        ApprovalTarget::ProcessControl {
            pane_id,
            is_restart,
            snapshot,
            ..
        } => {
            let Some(pane) = ws_panes.iter().find(|p| p.id == *pane_id) else {
                return Err(format!(
                    "审批失效：目标分屏 #{} 已关闭，无法操控进程。",
                    pane_id.short()
                ));
            };
            if !*is_restart {
                let cur_id = pane.active_block.as_ref().map(|b| b.id);
                if snapshot.expected_active_block_id.is_some()
                    && cur_id != snapshot.expected_active_block_id
                {
                    return Err(format!(
                        "审批失效：分屏 #{} 原运行进程已结束或已切换为其他命令，已取消停止以防误杀新进程。",
                        pane_id.short()
                    ));
                }
            }
            Ok(())
        }
        ApprovalTarget::WritePatch { patch, .. } => check_write_patch_freshness(patch),
        _ => Ok(()),
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum PendingAgentAction {
    Approval {
        call_id: String,
        target: ApprovalTarget,
        queue: ToolExecutionQueue,
    },
    PlanApproval {
        plan_markdown: String,
    },
}

pub enum ActiveRunPhase {
    StreamingLlm {
        step: usize,
        max_steps: usize,
        status_preview: Option<String>,
    },
    RunningTools {
        summary: String,
        step: usize,
        max_steps: usize,
    },
    WaitingCommand {
        pane_id: PaneId,
        is_direct: bool,
        command: String,
        wait_mode: CommandWaitMode,
        step: usize,
        max_steps: usize,
        interrupt_tx: Option<oneshot::Sender<CommandInterruptKind>>,
    },
}

/// Cloneable, UI-safe projection of `ActiveRunPhase` (omits the internal oneshot sender).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivePhaseSnapshot {
    StreamingLlm {
        run_id: u64,
        step: usize,
        max_steps: usize,
        status_preview: Option<String>,
    },
    RunningTools {
        run_id: u64,
        summary: String,
        step: usize,
        max_steps: usize,
    },
    WaitingCommand {
        run_id: u64,
        pane_id: PaneId,
        is_direct: bool,
        command: String,
        wait_mode: CommandWaitMode,
        step: usize,
        max_steps: usize,
    },
}

impl ActivePhaseSnapshot {
    pub fn from_active_run(run: &ActiveAgentRun) -> Self {
        match &run.phase {
            ActiveRunPhase::StreamingLlm {
                step,
                max_steps,
                status_preview,
            } => Self::StreamingLlm {
                run_id: run.run_id,
                step: *step,
                max_steps: *max_steps,
                status_preview: status_preview.clone(),
            },
            ActiveRunPhase::RunningTools {
                summary,
                step,
                max_steps,
            } => Self::RunningTools {
                run_id: run.run_id,
                summary: summary.clone(),
                step: *step,
                max_steps: *max_steps,
            },
            ActiveRunPhase::WaitingCommand {
                pane_id,
                is_direct,
                command,
                wait_mode,
                step,
                max_steps,
                ..
            } => Self::WaitingCommand {
                run_id: run.run_id,
                pane_id: *pane_id,
                is_direct: *is_direct,
                command: command.clone(),
                wait_mode: *wait_mode,
                step: *step,
                max_steps: *max_steps,
            },
        }
    }

    pub fn to_ui_active_run(&self) -> ActiveAgentRun {
        let (run_id, phase) = match self {
            Self::StreamingLlm {
                run_id,
                step,
                max_steps,
                status_preview,
            } => (
                *run_id,
                ActiveRunPhase::StreamingLlm {
                    step: *step,
                    max_steps: *max_steps,
                    status_preview: status_preview.clone(),
                },
            ),
            Self::RunningTools {
                run_id,
                summary,
                step,
                max_steps,
            } => (
                *run_id,
                ActiveRunPhase::RunningTools {
                    summary: summary.clone(),
                    step: *step,
                    max_steps: *max_steps,
                },
            ),
            Self::WaitingCommand {
                run_id,
                pane_id,
                is_direct,
                command,
                wait_mode,
                step,
                max_steps,
            } => (
                *run_id,
                ActiveRunPhase::WaitingCommand {
                    pane_id: *pane_id,
                    is_direct: *is_direct,
                    command: command.clone(),
                    wait_mode: *wait_mode,
                    step: *step,
                    max_steps: *max_steps,
                    interrupt_tx: None,
                },
            ),
        };
        ActiveAgentRun {
            run_id,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            phase,
        }
    }
}

pub struct ActiveAgentRun {
    pub run_id: u64,
    pub cancel_flag: Arc<AtomicBool>,
    pub phase: ActiveRunPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolLoopVerdict {
    Allow,
    WarnRepeat { count: usize },
    CircuitBreak { count: usize, reason: &'static str },
}

fn canonicalize_json_value(val: &serde_json::Value) -> serde_json::Value {
    match val {
        serde_json::Value::Object(map) => {
            let mut sorted: BTreeMap<String, serde_json::Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize_json_value(v));
            }
            let mut out = serde_json::Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(canonicalize_json_value).collect())
        }
        other => other.clone(),
    }
}

fn normalize_loop_path_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if cfg!(windows) {
        let unified = trimmed.replace('/', "\\");
        let stripped = if unified.len() > 3 {
            unified.trim_end_matches('\\')
        } else {
            unified.as_str()
        };
        stripped.to_ascii_lowercase()
    } else if trimmed.len() > 1 {
        trimmed.trim_end_matches('/').to_string()
    } else {
        trimmed.to_string()
    }
}

fn canonical_tool_signature(name: &str, arguments: &str) -> String {
    let norm_args = serde_json::from_str::<serde_json::Value>(arguments)
        .map(|mut v| {
            if matches!(
                name,
                "list_directory" | "read_file" | "search_files" | "git_inspect"
            ) && let Some(obj) = v.as_object_mut()
                && let Some(serde_json::Value::String(p)) = obj.get_mut("path")
            {
                *p = normalize_loop_path_str(p);
            }
            canonicalize_json_value(&v).to_string()
        })
        .unwrap_or_else(|_| arguments.trim().to_string());
    format!("{name}:{norm_args}")
}

/// Detects repeated identical tool invocations and consecutive tool failures within a single user turn
/// so the AI agent cannot get stuck looping indefinitely (e.g. repeatedly probing `.git/index.lock`).
#[derive(Debug, Default, Clone)]
pub struct TurnToolLoopGuard {
    call_counts: HashMap<String, usize>,
    call_sigs_by_id: HashMap<String, String>,
    warned_call_ids: HashSet<String>,
    consecutive_errors: usize,
    last_error_sig: Option<String>,
    same_error_streak: usize,
}

impl TurnToolLoopGuard {
    pub fn reset(&mut self) {
        self.call_counts.clear();
        self.call_sigs_by_id.clear();
        self.warned_call_ids.clear();
        self.consecutive_errors = 0;
        self.last_error_sig = None;
        self.same_error_streak = 0;
    }

    /// Resets transient error streaks when the user resumes past a step-limit pause while
    /// preserving read/call frequency history so the agent does not re-read the same files in a loop.
    pub fn continue_after_step_limit(&mut self) {
        self.consecutive_errors = 0;
        self.last_error_sig = None;
        self.same_error_streak = 0;
    }

    /// Clears cached read-only counts after a successful file mutation so verifying modified files
    /// is never falsely treated as a duplicate read loop.
    pub fn invalidate_readonly_counts(&mut self) {
        self.call_counts.retain(|sig, _| {
            !(sig.starts_with("read_file:")
                || sig.starts_with("list_directory:")
                || sig.starts_with("search_files:")
                || sig.starts_with("git_inspect:")
                || sig.starts_with("search_symbols:"))
        });
    }

    pub fn check_before_execute(
        &mut self,
        call_id: &str,
        name: &str,
        arguments: &str,
    ) -> ToolLoopVerdict {
        let sig = canonical_tool_signature(name, arguments);
        self.call_sigs_by_id.insert(call_id.to_string(), sig.clone());
        let count = self.call_counts.entry(sig).or_insert(0);
        *count += 1;
        if *count >= 3 {
            ToolLoopVerdict::CircuitBreak {
                count: *count,
                reason: "identical_call_loop",
            }
        } else if *count == 2 {
            self.warned_call_ids.insert(call_id.to_string());
            ToolLoopVerdict::WarnRepeat { count: *count }
        } else {
            ToolLoopVerdict::Allow
        }
    }

    pub fn take_repeat_warning(&mut self, call_id: &str) -> bool {
        self.warned_call_ids.remove(call_id)
    }

    /// Records the outcome of a tool step. Returns `true` when consecutive tool errors exceed
    /// the safety threshold and the agent should stop calling tools and summarize for the user.
    pub fn record_outcome(&mut self, call_id: &str, name: &str, is_error: bool) -> bool {
        let sig = self
            .call_sigs_by_id
            .remove(call_id)
            .unwrap_or_else(|| name.to_string());
        if !is_error {
            self.consecutive_errors = 0;
            self.last_error_sig = None;
            self.same_error_streak = 0;
            return false;
        }
        self.consecutive_errors += 1;
        if self.last_error_sig.as_deref() == Some(sig.as_str()) {
            self.same_error_streak += 1;
        } else {
            self.last_error_sig = Some(sig);
            self.same_error_streak = 1;
        }
        self.same_error_streak >= 3 || self.consecutive_errors >= 5
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentRunTrace {
    pub run_id: u64,
    pub started_at_ms: u64,
    pub ttft_ms: Option<u64>,
    pub total_ms: Option<u64>,
    pub llm_steps: usize,
    pub prompt_bytes_total: usize,
    pub model_used: String,
    pub agent_mode: AiAgentMode,
    pub compacted_messages: usize,
    pub tool_calls_total: usize,
    pub parallel_batches: usize,
    pub tool_errors: usize,
    pub loop_circuit_breaks: usize,
    pub approval_freshness_rejects: usize,
    pub outcome: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentSessionTarget {
    Workspace(WorkspaceId),
    Pane { ws_id: WorkspaceId, pane_id: PaneId },
}

impl AgentSessionTarget {
    pub fn ws_id(self) -> WorkspaceId {
        match self {
            Self::Workspace(ws_id) | Self::Pane { ws_id, .. } => ws_id,
        }
    }

    pub fn pane_id(self) -> Option<PaneId> {
        match self {
            Self::Workspace(_) => None,
            Self::Pane { pane_id, .. } => Some(pane_id),
        }
    }

    pub fn is_pane(self) -> bool {
        matches!(self, Self::Pane { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContextAttachment {
    Block {
        block_id: BlockId,
        command_preview: String,
        exit_code: Option<i32>,
    },
    File {
        path: PathBuf,
        #[serde(default)]
        line_range: Option<(usize, usize)>,
    },
    GitDiff {
        staged: bool,
    },
    PaneOutput {
        pane_id: PaneId,
        label: String,
    },
}

impl ContextAttachment {
    pub fn badge_label(&self) -> String {
        match self {
            Self::Block {
                block_id,
                command_preview,
                exit_code,
            } => {
                let short_cmd: String = command_preview.trim().chars().take(24).collect();
                let status = match exit_code {
                    Some(0) => " ✓",
                    Some(_) => " ✗",
                    None => "",
                };
                if short_cmd.is_empty() {
                    format!("@block #{block_id}{status}")
                } else {
                    format!("@block #{block_id} · {short_cmd}{status}")
                }
            }
            Self::File { path, line_range } => {
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| path.display().to_string());
                match line_range {
                    Some((s, e)) => format!("@file {name}:{s}-{e}"),
                    None => format!("@file {name}"),
                }
            }
            Self::GitDiff { staged: true } => "@git staged".to_string(),
            Self::GitDiff { staged: false } => "@git diff".to_string(),
            Self::PaneOutput { pane_id, label } => {
                if label.trim().is_empty() {
                    format!("@pane #{}", pane_id.short())
                } else {
                    format!("@pane #{} · {label}", pane_id.short())
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineTurnAnchor {
    pub turn_id: u64,
    pub after_terminal_block: Option<BlockId>,
    pub started_at_ms: u64,
    pub display_start: usize,
    /// Exclusive end index into `WorkspaceAgentSession::display_items`;
    /// `None` means this is the open/latest inline turn extending to `display_items.len()`.
    #[serde(default)]
    pub display_end: Option<usize>,
    #[serde(default)]
    pub attachments: Vec<ContextAttachment>,
    #[serde(default)]
    pub mode_label: Option<String>,
    #[serde(default)]
    pub linked_blocks: Vec<BlockId>,
    #[serde(default)]
    pub is_continuation: bool,
}

#[derive(Default)]
pub struct WorkspaceAgentSession {
    pub messages: Vec<ChatMessage>,
    pub display_items: Vec<AgentDisplayItem>,
    pub pending_action: Option<PendingAgentAction>,
    pub active_run: Option<ActiveAgentRun>,
    pub attach_screen: bool,
    pub next_item_id: u64,
    pub undo_stack: Vec<FileUndoEntry>,
    pub loop_guard: TurnToolLoopGuard,
    pub current_trace: Option<AgentRunTrace>,
    pub recent_traces: Vec<AgentRunTrace>,
    /// Optional pane explicitly targeted by a click action (`diagnose_pane_error` /
    /// `ask_ai_about_selection`) so async `FocusPane` IPC cannot race and run in an old pane's CWD.
    pub preferred_pane: Option<PaneId>,
    /// Ordered anchors mapping slices of `display_items` into a Pane's unified Block timeline.
    pub inline_turns: Vec<InlineTurnAnchor>,
    pub next_turn_id: u64,
    /// Dynamically activated MCP tool names (`namespaced_name`) loaded via `search_mcp_tools`.
    pub active_mcp_tools: HashSet<String>,
    /// Session-scoped agent mode override (`None` inherits global `AiConfig::agent_mode`).
    pub agent_mode: Option<AiAgentMode>,
}

const MAX_RECENT_TRACES: usize = 20;
const MAX_UNDO_ENTRIES: usize = 20;
const PERSISTED_SESSION_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedWorkspaceSession {
    pub version: u32,
    pub workspace_id: String,
    pub messages: Vec<ChatMessage>,
    pub display_items: Vec<AgentDisplayItem>,
    pub next_item_id: u64,
    #[serde(default)]
    pub inline_turns: Vec<InlineTurnAnchor>,
    #[serde(default)]
    pub next_turn_id: u64,
    #[serde(default)]
    pub agent_mode: Option<AiAgentMode>,
}

pub fn ai_sessions_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("wmux")
        .join("ai_sessions")
}

pub fn session_path_in_dir(dir: &Path, target: AgentSessionTarget) -> PathBuf {
    match target {
        AgentSessionTarget::Workspace(ws_id) => dir.join(format!("{ws_id}.json")),
        AgentSessionTarget::Pane { pane_id, .. } => dir.join(format!("pane-{pane_id}.json")),
    }
}

pub fn workspace_session_path(ws_id: WorkspaceId) -> PathBuf {
    ai_sessions_dir().join(format!("{ws_id}.json"))
}

pub fn pane_session_path(pane_id: PaneId) -> PathBuf {
    ai_sessions_dir().join(format!("pane-{pane_id}.json"))
}

pub fn delete_workspace_session_at(path: &Path) {
    let _ = std::fs::remove_file(path);
}

pub fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn repair_dangling_tool_calls(messages: &mut Vec<ChatMessage>, reason: &str) {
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
    let answered_ids: HashSet<String> = messages[last_assistant_idx + 1..]
        .iter()
        .filter_map(|m| m.tool_call_id.clone())
        .collect();
    for tc in expected_calls {
        if !answered_ids.contains(&tc.id) {
            messages.push(ChatMessage::tool(tc.id, tc.name, reason.to_string()));
        }
    }
}

impl WorkspaceAgentSession {
    pub fn save_to_path(&self, ws_id: WorkspaceId, path: &Path) -> Result<()> {
        self.save_to_path_with_secrets(ws_id, path, &[])
    }

    pub fn save_to_path_with_secrets(
        &self,
        ws_id: WorkspaceId,
        path: &Path,
        extra_secrets: &[String],
    ) -> Result<()> {
        let scrub = |raw: &str| -> String {
            let mut s = redact_sensitive_tokens(raw);
            for secret in extra_secrets {
                if !secret.trim().is_empty() {
                    s = redact_secret(&s, Some(secret));
                }
            }
            s
        };

        let mut clean_messages: Vec<ChatMessage> = self
            .messages
            .iter()
            .map(|m| ChatMessage {
                role: m.role,
                content: scrub(&m.content),
                // Do not persist raw provider chain-of-thought into replayable LLM history.
                reasoning: String::new(),
                tool_calls: m
                    .tool_calls
                    .iter()
                    .map(|tc| ToolCall {
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                        arguments: scrub(&tc.arguments),
                    })
                    .collect(),
                tool_call_id: m.tool_call_id.clone(),
                tool_name: m.tool_name.clone(),
            })
            .collect();

        // Ensure persisted history never ends with unanswered tool calls.
        repair_dangling_tool_calls(&mut clean_messages, "会话保存时未完成该工具调用");

        let clean_items: Vec<AgentDisplayItem> = self
            .display_items
            .iter()
            .map(|it| match it {
                AgentDisplayItem::UserBubble {
                    prompt,
                    attached_screen,
                } => AgentDisplayItem::UserBubble {
                    prompt: scrub(prompt),
                    attached_screen: *attached_screen,
                },
                AgentDisplayItem::AssistantBubble {
                    id,
                    reasoning,
                    reasoning_expanded,
                    content,
                    ..
                } => AgentDisplayItem::AssistantBubble {
                    id: *id,
                    reasoning: scrub(reasoning),
                    reasoning_expanded: *reasoning_expanded,
                    content: scrub(content),
                    streaming: false,
                },
                AgentDisplayItem::ToolStep {
                    call_id,
                    name,
                    summary,
                    status,
                    output_preview,
                    expanded,
                } => AgentDisplayItem::ToolStep {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    summary: scrub(summary),
                    status: match status {
                        ToolStepStatus::Running | ToolStepStatus::AwaitingApproval => {
                            ToolStepStatus::Rejected
                        }
                        other => *other,
                    },
                    output_preview: output_preview.as_deref().map(&scrub),
                    expanded: *expanded,
                },
                AgentDisplayItem::SystemNotice { text, is_error } => {
                    AgentDisplayItem::SystemNotice {
                        text: scrub(text),
                        is_error: *is_error,
                    }
                }
            })
            .collect();

        let snapshot = PersistedWorkspaceSession {
            version: PERSISTED_SESSION_VERSION,
            workspace_id: ws_id.to_string(),
            messages: clean_messages,
            display_items: clean_items,
            next_item_id: self.next_item_id,
            inline_turns: self.inline_turns.clone(),
            next_turn_id: self.next_turn_id,
            agent_mode: self.agent_mode,
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let payload = serde_json::to_vec_pretty(&snapshot)?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp_path = path.with_extension(format!("tmp.{}.{nonce}", std::process::id()));
        std::fs::write(&tmp_path, &payload)?;
        if std::fs::rename(&tmp_path, path).is_err() {
            std::fs::write(path, &payload)?;
            let _ = std::fs::remove_file(&tmp_path);
        }
        Ok(())
    }

    pub fn load_from_path(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let parsed: PersistedWorkspaceSession = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(
                    "ignoring corrupted AI session file {}: {err}",
                    path.display()
                );
                return None;
            }
        };
        if parsed.version != PERSISTED_SESSION_VERSION {
            return None;
        }
        let mut display_items = parsed.display_items;
        for item in &mut display_items {
            if let AgentDisplayItem::AssistantBubble { streaming, .. } = item {
                *streaming = false;
            }
        }
        Some(Self {
            messages: parsed.messages,
            display_items,
            pending_action: None,
            active_run: None,
            attach_screen: false,
            next_item_id: parsed.next_item_id,
            undo_stack: Vec::new(),
            loop_guard: TurnToolLoopGuard::default(),
            current_trace: None,
            recent_traces: Vec::new(),
            preferred_pane: None,
            inline_turns: parsed.inline_turns,
            next_turn_id: parsed.next_turn_id,
            active_mcp_tools: HashSet::new(),
            agent_mode: parsed.agent_mode,
        })
    }

    pub fn effective_agent_mode(&self, default_mode: AiAgentMode) -> AiAgentMode {
        self.agent_mode.unwrap_or(default_mode)
    }

    pub fn push_undo(&mut self, entry: FileUndoEntry) {
        if self.undo_stack.len() >= MAX_UNDO_ENTRIES {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(entry);
    }

    pub fn begin_trace(&mut self, run_id: u64, now_ms: u64) {
        self.current_trace = Some(AgentRunTrace {
            run_id,
            started_at_ms: now_ms,
            ..AgentRunTrace::default()
        });
    }

    pub fn note_ttft(&mut self, now_ms: u64) {
        if let Some(tr) = self.current_trace.as_mut()
            && tr.ttft_ms.is_none()
        {
            tr.ttft_ms = Some(now_ms.saturating_sub(tr.started_at_ms));
        }
    }

    pub fn finish_trace(&mut self, now_ms: u64, outcome: impl Into<String>) {
        if let Some(mut trace) = self.current_trace.take() {
            trace.total_ms = Some(now_ms.saturating_sub(trace.started_at_ms));
            trace.outcome = outcome.into();
            tracing::info!(
                run_id = trace.run_id,
                ttft_ms = ?trace.ttft_ms,
                total_ms = ?trace.total_ms,
                compacted = trace.compacted_messages,
                tools = trace.tool_calls_total,
                parallel_batches = trace.parallel_batches,
                tool_errors = trace.tool_errors,
                circuit_breaks = trace.loop_circuit_breaks,
                freshness_rejects = trace.approval_freshness_rejects,
                outcome = %trace.outcome,
                "wmux agent run trace finished"
            );
            self.recent_traces.push(trace);
            if self.recent_traces.len() > MAX_RECENT_TRACES {
                let drop_n = self.recent_traces.len() - MAX_RECENT_TRACES;
                self.recent_traces.drain(..drop_n);
            }
        }
    }

    pub fn alloc_item_id(&mut self) -> u64 {
        self.next_item_id = self.next_item_id.wrapping_add(1);
        self.next_item_id
    }

    pub fn is_running(&self) -> bool {
        self.active_run.is_some()
    }

    pub fn cancel_active_run(&mut self) -> bool {
        if let Some(mut run) = self.active_run.take() {
            run.cancel_flag.store(true, Ordering::Relaxed);
            if let ActiveRunPhase::WaitingCommand { interrupt_tx, .. } = &mut run.phase
                && let Some(tx) = interrupt_tx.take()
            {
                let _ = tx.send(CommandInterruptKind::SkipWait);
            }
            for item in self.display_items.iter_mut().rev() {
                match item {
                    AgentDisplayItem::AssistantBubble { streaming, .. } if *streaming => {
                        *streaming = false;
                    }
                    AgentDisplayItem::ToolStep { status, .. }
                        if *status == ToolStepStatus::Running =>
                    {
                        *status = ToolStepStatus::Rejected;
                    }
                    _ => {}
                }
            }
            return true;
        }
        false
    }

    pub fn reset_conversation(&mut self) {
        let _ = self.cancel_active_run();
        self.messages.clear();
        self.display_items.clear();
        self.inline_turns.clear();
        self.active_mcp_tools.clear();
        self.pending_action = None;
        self.preferred_pane = None;
        self.loop_guard.reset();
    }

    pub fn begin_inline_turn(
        &mut self,
        after_terminal_block: Option<BlockId>,
        started_at_ms: u64,
        attachments: Vec<ContextAttachment>,
        mode_label: Option<String>,
    ) -> u64 {
        let cur_len = self.display_items.len();
        if let Some(prev) = self.inline_turns.last_mut()
            && prev.display_end.is_none()
        {
            prev.display_end = Some(cur_len);
        }
        self.next_turn_id = self.next_turn_id.wrapping_add(1);
        let turn_id = self.next_turn_id;
        self.inline_turns.push(InlineTurnAnchor {
            turn_id,
            after_terminal_block,
            started_at_ms,
            display_start: cur_len,
            display_end: None,
            attachments,
            mode_label,
            linked_blocks: Vec::new(),
            is_continuation: false,
        });
        turn_id
    }

    /// Splits the currently open inline turn right after an agent-triggered terminal block
    /// completes so subsequent reasoning, tool calls, and diff approvals render chronologically
    /// below that terminal block.
    pub fn split_inline_turn_after_command(&mut self, block_id: BlockId, now_ms: u64) {
        let cur_len = self.display_items.len();
        let mode_label = if let Some(prev) = self.inline_turns.last_mut()
            && prev.display_end.is_none()
        {
            if !prev.linked_blocks.contains(&block_id) {
                prev.linked_blocks.push(block_id);
            }
            prev.display_end = Some(cur_len);
            prev.mode_label.clone()
        } else {
            return;
        };
        self.next_turn_id = self.next_turn_id.wrapping_add(1);
        let turn_id = self.next_turn_id;
        self.inline_turns.push(InlineTurnAnchor {
            turn_id,
            after_terminal_block: Some(block_id),
            started_at_ms: now_ms,
            display_start: cur_len,
            display_end: None,
            attachments: Vec::new(),
            mode_label,
            linked_blocks: Vec::new(),
            is_continuation: true,
        });
    }

    pub fn turn_display_slice(&self, turn: &InlineTurnAnchor) -> &[AgentDisplayItem] {
        let len = self.display_items.len();
        let start = turn.display_start.min(len);
        let end = turn.display_end.unwrap_or(len).clamp(start, len);
        &self.display_items[start..end]
    }

    pub fn update_tool_step(
        &mut self,
        call_id: &str,
        status: ToolStepStatus,
        output_preview: Option<String>,
    ) {
        for item in self.display_items.iter_mut().rev() {
            if let AgentDisplayItem::ToolStep {
                call_id: cid,
                status: st,
                output_preview: out,
                ..
            } = item
                && cid == call_id
            {
                *st = status;
                if output_preview.is_some() {
                    *out = output_preview;
                }
                return;
            }
        }
    }
}

/// Extracts only the newly printed terminal lines produced after `before` snapshot.
pub fn extract_incremental_pane_output(before: &str, after: &str) -> String {
    fn trim_trailing_empty(s: &str) -> Vec<&str> {
        let mut v: Vec<&str> = s.lines().map(str::trim_end).collect();
        while v.last().is_some_and(|l| l.is_empty()) {
            v.pop();
        }
        v
    }

    let b_lines = trim_trailing_empty(before);
    let a_lines = trim_trailing_empty(after);
    if a_lines.is_empty() {
        return "(无终端文本输出)".to_string();
    }
    if b_lines.is_empty() {
        return a_lines.join("\n");
    }

    // Ignore the final line of `before` because it was the idle prompt into which the command was typed!
    let anchor_source = if b_lines.len() > 1 {
        &b_lines[..b_lines.len() - 1]
    } else {
        &b_lines[..]
    };
    let anchor_len = anchor_source.len().min(6);
    if anchor_len > 0 {
        let anchor = &anchor_source[anchor_source.len() - anchor_len..];
        // Search from bottom of `a_lines` for the anchor slice.
        if a_lines.len() >= anchor_len {
            for pos in (0..=a_lines.len() - anchor_len).rev() {
                if &a_lines[pos..pos + anchor_len] == anchor {
                    let delta = &a_lines[pos + anchor_len..];
                    if !delta.is_empty() {
                        return delta.join("\n");
                    }
                    break;
                }
            }
        }
    }

    // Fallback: return tail lines of `after`.
    let start = a_lines.len().saturating_sub(40);
    a_lines[start..].join("\n")
}

/// Detects whether the terminal cursor currently sits at a multiline continuation prompt
/// (`>> `, `More?`, `dquote>`, etc.) so the AI runtime can warn the model cleanly.
pub(crate) fn detect_shell_continuation_prompt(screen: &TerminalScreen) -> Option<String> {
    if screen.alt_screen || screen.rows_data.is_empty() {
        return None;
    }
    let row_to_str = |r: usize| -> String {
        let mut s = String::new();
        for cell in &screen.rows_data[r] {
            if !cell.flags.wide_spacer {
                s.push(cell.ch);
            }
        }
        s.trim_end().to_string()
    };

    let cursor_row = (screen.cursor.row as usize).min(screen.rows_data.len().saturating_sub(1));
    let mut check_row = cursor_row;
    let mut line = row_to_str(check_row);
    if line.trim().is_empty() && check_row > 0 {
        check_row -= 1;
        line = row_to_str(check_row);
    }
    let trimmed = line.trim_start();
    let is_cont = trimmed == ">>"
        || trimmed.starts_with(">> ")
        || trimmed == "More?"
        || trimmed.starts_with("More? ")
        || trimmed == ">"
        || trimmed.starts_with("> ")
        || trimmed.starts_with("dquote>")
        || trimmed.starts_with("quote>")
        || trimmed.starts_with("bquote>")
        || trimmed.starts_with("heredoc>")
        || trimmed.starts_with("brace>")
        || trimmed.starts_with("cmdsubst>")
        || trimmed.starts_with("pipe>");
    if !is_cont {
        return None;
    }

    let start_r = check_row.saturating_sub(2);
    let mut preview_lines = Vec::new();
    for r in start_r..=check_row {
        let txt = row_to_str(r);
        if !txt.trim().is_empty() {
            preview_lines.push(txt);
        }
    }
    Some(preview_lines.join("  |  "))
}
