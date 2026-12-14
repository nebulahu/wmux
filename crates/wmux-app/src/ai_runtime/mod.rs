//! Headless, GPUI-free AI Agent Runtime deep module.
//!
//! # Architecture
//! - **Driving seam**: `AgentRuntime` (non-blocking dispatch, wait-free `Arc<SessionSnapshot>`
//!   reads, `RuntimeEvent` stream, and async `wait_idle` / `shutdown`).
//! - **Driven seams (strictly 3 external ports)**:
//!   1. `TerminalHost` (remote-owned `wmux-daemon` IPC + mirrored state + `TerminalEvent` feed)
//!   2. `LlmProvider` (true-external OpenAI / Anthropic / Gemini streaming HTTP)
//!   3. `McpRegistry` (true-external MCP tool discovery and invocation)
//! - **Internal only (zero external ports)**:
//!   - In-process: compaction, prompt assembly, risk classification, `TurnToolLoopGuard`,
//!     `validate_approval_freshness`, slash parsing, diff computation.
//!   - Local-substitutable: local FS read/patch/undo, `repo_index`, `project_rules`,
//!     direct shell / `git`, session JSON persistence (configured via `RuntimeConfig::session_dir`,
//!     tested with `TempDir`).

pub mod ports;
pub mod session;

mod actor;
mod approval;
mod assists;
mod tool_exec;
mod tools;
mod turn;

pub use ports::{
    BoxFuture, HostError, LlmError, LlmProvider, LlmRequest, LlmStreamItem, McpDiscoveryReport,
    McpError, McpRegistry, StdioMcpRegistry, TerminalEvent, TerminalHost, WinHttpLlmProvider,
    WorkspaceTerminalState,
};
pub use session::{
    ActiveAgentRun, ActivePhaseSnapshot, ActiveRunPhase, AgentDisplayItem, AgentRunTrace,
    AgentSessionTarget, ApprovalTarget, CommandInterruptKind, CommandWaitMode, ContextAttachment,
    InlineTurnAnchor, PaneApprovalSnapshot, PendingAgentAction, PersistedWorkspaceSession,
    ToolExecutionQueue, ToolLoopVerdict, ToolStepStatus, TurnToolLoopGuard, WorkspaceAgentSession,
    ai_sessions_dir, delete_workspace_session_at, extract_incremental_pane_output, now_epoch_ms,
    pane_session_path, repair_dangling_tool_calls, session_path_in_dir,
    validate_approval_freshness, workspace_session_path,
};

pub use actor::AgentRuntime;

use crate::config::{AiAgentMode, AiConfig, AiPermissionMode};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use wmux_protocol::model::{BlockId, CommandBlock, PaneId};

/// Static configuration & local-substitutable paths for `AgentRuntime`.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub ai: AiConfig,
    /// Production: `ai_sessions_dir()`; headless tests: `TempDir`.
    pub session_dir: PathBuf,
    pub tuning: RuntimeTuning,
}

impl RuntimeConfig {
    pub fn production(ai: AiConfig) -> Self {
        Self {
            ai,
            session_dir: ai_sessions_dir(),
            tuning: RuntimeTuning::default(),
        }
    }

    pub fn for_tests(ai: AiConfig, session_dir: PathBuf) -> Self {
        Self {
            ai,
            session_dir,
            tuning: RuntimeTuning::fast_for_tests(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeTuning {
    pub ghost_debounce_typing: Duration,
    pub ghost_debounce_after_block: Duration,
    pub startup_observe_window: Duration,
    pub pane_command_timeout: Duration,
    pub pane_command_settle_delay: Duration,
    pub split_pane_settle_delay: Duration,
    pub direct_shell_timeout_ms: u64,
    pub max_parallel_readonly_tools: usize,
    pub stream_emit_interval: Duration,
}

impl Default for RuntimeTuning {
    fn default() -> Self {
        Self {
            ghost_debounce_typing: Duration::from_millis(350),
            ghost_debounce_after_block: Duration::from_millis(180),
            startup_observe_window: Duration::from_secs(4),
            pane_command_timeout: Duration::from_secs(30),
            pane_command_settle_delay: Duration::from_millis(90),
            split_pane_settle_delay: Duration::from_millis(300),
            direct_shell_timeout_ms: 30_000,
            max_parallel_readonly_tools: 8,
            stream_emit_interval: Duration::from_millis(25),
        }
    }
}

impl RuntimeTuning {
    pub fn fast_for_tests() -> Self {
        Self {
            ghost_debounce_typing: Duration::from_millis(0),
            ghost_debounce_after_block: Duration::from_millis(0),
            startup_observe_window: Duration::from_millis(120),
            pane_command_timeout: Duration::from_secs(5),
            pane_command_settle_delay: Duration::from_millis(0),
            split_pane_settle_delay: Duration::from_millis(0),
            direct_shell_timeout_ms: 15_000,
            max_parallel_readonly_tools: 8,
            stream_emit_interval: Duration::from_millis(0),
        }
    }
}

/// Strictly the 3 cross-seam ports injected into `AgentRuntime`.
#[derive(Clone)]
pub struct RuntimePorts {
    pub terminal: Arc<dyn TerminalHost>,
    pub llm: Arc<dyn LlmProvider>,
    pub mcp: Arc<dyn McpRegistry>,
}

/// User-initiated input for a conversational turn or slash command.
#[derive(Debug, Clone)]
pub struct UserInput {
    pub text: String,
    pub origin: InputOrigin,
    pub attachments: Vec<ContextAttachment>,
    pub forced_screen_snippet: Option<String>,
    pub preferred_pane: Option<PaneId>,
}

impl UserInput {
    pub fn sidebar(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            origin: InputOrigin::Sidebar,
            attachments: Vec::new(),
            forced_screen_snippet: None,
            preferred_pane: None,
        }
    }

    pub fn inline(
        pane_id: PaneId,
        text: impl Into<String>,
        attachments: Vec<ContextAttachment>,
    ) -> Self {
        Self {
            text: text.into(),
            origin: InputOrigin::Inline { pane_id },
            attachments,
            forced_screen_snippet: None,
            preferred_pane: Some(pane_id),
        }
    }

    pub fn universal(
        pane_id: PaneId,
        text: impl Into<String>,
        attachments: Vec<ContextAttachment>,
    ) -> Self {
        Self {
            text: text.into(),
            origin: InputOrigin::Universal { pane_id },
            attachments,
            forced_screen_snippet: None,
            preferred_pane: Some(pane_id),
        }
    }

    pub fn diagnose_pane(
        pane_id: PaneId,
        summary_line: impl Into<String>,
        snippet: impl Into<String>,
        inline: bool,
    ) -> Self {
        let summary = summary_line.into();
        let prompt = format!(
            "请直接根据下方终端现场诊断报错原因，给出简洁结论和一条可点击运行的修复命令（若现场已能看清原因请直接 0 步作答，勿做多余探测）：{summary}"
        );
        Self {
            text: prompt,
            origin: if inline {
                InputOrigin::Inline { pane_id }
            } else {
                InputOrigin::Sidebar
            },
            attachments: Vec::new(),
            forced_screen_snippet: Some(snippet.into()),
            preferred_pane: Some(pane_id),
        }
    }

    pub fn ask_selection(
        pane_id: PaneId,
        selected: impl Into<String>,
        screen_snippet: Option<String>,
        inline: bool,
    ) -> Self {
        let sel = selected.into();
        let prompt = format!(
            "请解释以下终端选中文本，若包含报错或操作意图请给出方案：\n```\n{sel}\n```"
        );
        Self {
            text: prompt,
            origin: if inline {
                InputOrigin::Inline { pane_id }
            } else {
                InputOrigin::Sidebar
            },
            attachments: Vec::new(),
            forced_screen_snippet: screen_snippet,
            preferred_pane: Some(pane_id),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputOrigin {
    Sidebar,
    Inline { pane_id: PaneId },
    Universal { pane_id: PaneId },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionDecision {
    Approve,
    Reject,
    /// Transfers a pending `RunCommand` approval into the terminal / Warp input box.
    FillToTerminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunControl {
    Stop,
    InterruptCommand(CommandInterruptKind),
    UndoLastPatch,
    ClearSession,
    ToggleAttachScreen,
    /// Pins `AiAgentMode` for a single session target without affecting other concurrent panes.
    SetAgentMode(AiAgentMode),
}

#[derive(Debug, Clone)]
pub enum OneShotAssist {
    Nl2Cmd {
        pane_id: PaneId,
        intent: String,
    },
    GhostSuggestion {
        pane_id: PaneId,
        prefix: String,
        after_block_finish: bool,
    },
    CancelGhost {
        pane_id: PaneId,
    },
    FailedBlockQuickFix {
        pane_id: PaneId,
        block: CommandBlock,
    },
}

#[derive(Debug, Clone)]
pub enum ConfigUpdate {
    ReplaceConfig(AiConfig),
    SwitchProfile(Option<String>),
    SetPermissionMode(AiPermissionMode),
    SetAgentMode(AiAgentMode),
    InvalidateMcpCache,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    Accepted,
    Ignored(IgnoreReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreReason {
    EmptyInput,
    RuntimeStopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Nl2CmdStatus {
    Busy { note: String },
    Generated { command: String, note: String },
    Failed { note: String },
}

/// Immutable, `Arc`-backed projection of a target's session safe for synchronous GPUI `render()`.
#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub target: AgentSessionTarget,
    pub revision: u64,
    pub agent_mode: AiAgentMode,
    pub display_items: Arc<[AgentDisplayItem]>,
    pub inline_turns: Arc<[InlineTurnAnchor]>,
    pub pending_action: Option<PendingAgentAction>,
    pub active_phase: Option<ActivePhaseSnapshot>,
    pub undo_top: Option<(String, usize)>,
    pub attach_screen: bool,
    pub last_trace: Option<AgentRunTrace>,
}

impl SessionSnapshot {
    pub fn is_running(&self) -> bool {
        self.active_phase.is_some()
    }
}

/// Ordered event stream emitted by `AgentRuntime` to wake GPUI or drive assertions.
#[derive(Debug, Clone)]
pub enum RuntimeEvent {
    SessionUpdated {
        target: AgentSessionTarget,
        revision: u64,
        scroll_to_bottom: bool,
    },
    SessionCleared {
        target: AgentSessionTarget,
    },
    AiNotConfigured {
        target: Option<AgentSessionTarget>,
        pane_id: Option<PaneId>,
    },
    WorkflowExpanded {
        pane_id: PaneId,
        workflow_name: String,
        command: String,
    },
    FillTerminalInput {
        pane_id: PaneId,
        command: String,
    },
    Nl2CmdUpdated {
        pane_id: PaneId,
        status: Nl2CmdStatus,
    },
    GhostSuggestionReady {
        pane_id: PaneId,
        prefix: String,
        suggestion: String,
    },
    QuickFixReady {
        pane_id: PaneId,
        block_id: BlockId,
        command: String,
    },
    ConfigChanged {
        config: AiConfig,
        toast: Option<String>,
    },
    Toast {
        message: String,
    },
}

/// Extracts a single executable shell command from a lightweight LLM reply (strips code fences & prefixes).
pub fn extract_single_shell_command(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let inner = if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or(rest);
        after_lang
            .split("```")
            .next()
            .unwrap_or(after_lang)
            .trim()
    } else {
        trimmed
    };
    let line = inner
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("```"))
        .unwrap_or("");
    line.trim_matches('`')
        .strip_prefix("$ ")
        .or_else(|| line.trim_matches('`').strip_prefix("PS> "))
        .unwrap_or(line.trim_matches('`'))
        .trim()
        .to_string()
}
