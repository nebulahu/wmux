//! External seam ports for the headless `ai_runtime` module.
//!
//! Strictly 3 external ports exist (zero ports for in-process or local-substitutable deps):
//! 1. `TerminalHost` (remote-owned `wmux-daemon` IPC + mirrored pane/block/screen state)
//! 2. `LlmProvider` (true-external OpenAI / Anthropic / Gemini streaming HTTP endpoints)
//! 3. `McpRegistry` (true-external MCP tool discovery and invocation)

use crate::ai::{
    AiStreamEvent, AssistantTurnOutput, ChatMessage, LlmChatOptions, stream_ai_chat_with_options,
};
use crate::config::{AiConfig, McpServerConfig};
use crate::mcp_client::{
    DEFAULT_MCP_TIMEOUT_MS, MCP_DISCOVERY_TIMEOUT_MS, McpToolSpec,
    call_server_tool_blocking_cancellable, discover_all_mcp_tools,
};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::{broadcast, mpsc};
use wmux_protocol::layout::SplitAxis;
use wmux_protocol::model::{
    BlockId, CommandBlock, CommandBlockSummary, PaneId, PaneInfo, TerminalScreen, WorkspaceId,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ---------------------------------------------------------------------------
// Port 1: TerminalHost (Remote-owned wmux-daemon seam)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct WorkspaceTerminalState {
    pub ws_id: WorkspaceId,
    pub workspace_cwd: Option<String>,
    pub panes: Vec<PaneInfo>,
    pub active_pane: Option<PaneId>,
    pub screens: HashMap<PaneId, Arc<TerminalScreen>>,
    pub blocks: HashMap<PaneId, Vec<CommandBlock>>,
    pub active_blocks: HashMap<PaneId, CommandBlockSummary>,
}

impl WorkspaceTerminalState {
    pub fn pane(&self, pane_id: PaneId) -> Option<&PaneInfo> {
        self.panes.iter().find(|p| p.id == pane_id)
    }

    pub fn active_block_for(&self, pane_id: PaneId) -> Option<&CommandBlockSummary> {
        self.active_blocks
            .get(&pane_id)
            .or_else(|| self.pane(pane_id).and_then(|p| p.active_block.as_ref()))
    }

    pub fn blocks_for(&self, pane_id: PaneId) -> &[CommandBlock] {
        self.blocks.get(&pane_id).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn latest_block_id(&self, pane_id: PaneId) -> Option<BlockId> {
        self.blocks_for(pane_id).last().map(|b| b.summary.id)
    }
}

#[derive(Debug, Clone)]
pub enum TerminalEvent {
    CommandFinished {
        pane_id: PaneId,
        exit_code: Option<i32>,
    },
    BlockUpserted {
        pane_id: PaneId,
        block_id: BlockId,
    },
    ScreenUpdated {
        pane_id: PaneId,
    },
    PaneClosed {
        pane_id: PaneId,
    },
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum HostError {
    #[error("workspace not found: {0}")]
    WorkspaceNotFound(WorkspaceId),
    #[error("pane not found: {0}")]
    PaneNotFound(PaneId),
    #[error("daemon disconnected: {0}")]
    Disconnected(String),
    #[error("daemon RPC timed out: {0}")]
    Timeout(String),
    #[error("daemon host error: {0}")]
    Other(String),
}

pub trait TerminalHost: Send + Sync {
    /// Point-in-time snapshot of a workspace's panes, active pane, screens, and blocks.
    fn workspace_snapshot(&self, ws_id: WorkspaceId) -> Result<WorkspaceTerminalState, HostError>;

    /// Resolves which workspace currently owns `pane_id` (used by pane-scoped assists).
    fn workspace_of_pane(&self, pane_id: PaneId) -> Option<WorkspaceId>;

    /// Captures scrollback + visible terminal text for `pane_id`.
    fn capture_pane<'a>(
        &'a self,
        pane_id: PaneId,
        lines: usize,
    ) -> BoxFuture<'a, Result<String, HostError>>;

    /// Splits `pane_id` along `axis` and returns the newly created `PaneInfo`.
    fn split_pane<'a>(
        &'a self,
        pane_id: PaneId,
        axis: SplitAxis,
        cwd: Option<String>,
    ) -> BoxFuture<'a, Result<PaneInfo, HostError>>;

    /// Sends raw bytes directly to `pane_id`'s PTY.
    fn send_input<'a>(
        &'a self,
        pane_id: PaneId,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, Result<(), HostError>>;

    /// Focuses `pane_id` in the daemon / UI.
    fn focus_pane<'a>(&'a self, pane_id: PaneId) -> BoxFuture<'a, Result<(), HostError>>;

    /// Stops the running process in `pane_id` (graceful Ctrl+C or force-kill child tree).
    fn stop_pane_process<'a>(
        &'a self,
        pane_id: PaneId,
        force: bool,
    ) -> BoxFuture<'a, Result<(), HostError>>;

    /// Restarts/reruns a command block in `pane_id`.
    fn restart_pane_block<'a>(
        &'a self,
        pane_id: PaneId,
        block_id: Option<BlockId>,
    ) -> BoxFuture<'a, Result<(), HostError>>;

    /// Reactive event stream for daemon-pushed terminal updates (eliminates 40ms polling).
    fn subscribe_events(&self) -> broadcast::Receiver<TerminalEvent>;
}

// ---------------------------------------------------------------------------
// Port 2: LlmProvider (True-external LLM streaming HTTP seam)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct LlmRequest {
    pub config: AiConfig,
    pub system_prompt: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<serde_json::Value>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
}

#[derive(Debug, Clone)]
pub enum LlmStreamItem {
    Delta(AiStreamEvent),
    Finished(AssistantTurnOutput),
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum LlmError {
    #[error("LLM request cancelled")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
}

pub trait LlmProvider: Send + Sync {
    fn stream_turn(
        &self,
        request: LlmRequest,
        cancel: Arc<AtomicBool>,
    ) -> mpsc::UnboundedReceiver<Result<LlmStreamItem, LlmError>>;
}

/// Production `LlmProvider` adapter wrapping `crate::ai::stream_ai_chat` on `tokio::task::spawn_blocking`.
#[derive(Debug, Default, Clone)]
pub struct WinHttpLlmProvider;

impl WinHttpLlmProvider {
    pub fn new() -> Self {
        Self
    }
}

impl LlmProvider for WinHttpLlmProvider {
    fn stream_turn(
        &self,
        request: LlmRequest,
        cancel: Arc<AtomicBool>,
    ) -> mpsc::UnboundedReceiver<Result<LlmStreamItem, LlmError>> {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::task::spawn_blocking(move || {
            let tx_stream = tx.clone();
            let options = LlmChatOptions {
                max_tokens: request.max_tokens,
                temperature: request.temperature,
            };
            let res = stream_ai_chat_with_options(
                &request.config,
                &request.system_prompt,
                &request.messages,
                &request.tools,
                options,
                &cancel,
                move |ev| {
                    let _ = tx_stream.send(Ok(LlmStreamItem::Delta(ev)));
                },
            );
            match res {
                Ok(out) => {
                    let _ = tx.send(Ok(LlmStreamItem::Finished(out)));
                }
                Err(err) => {
                    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        let _ = tx.send(Err(LlmError::Cancelled));
                    } else {
                        let _ = tx.send(Err(LlmError::Failed(format!("{err:#}"))));
                    }
                }
            }
        });
        rx
    }
}

// ---------------------------------------------------------------------------
// Port 3: McpRegistry (True-external MCP server discovery & invocation seam)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct McpDiscoveryReport {
    pub tools: Vec<McpToolSpec>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum McpError {
    #[error("{0}")]
    Failed(String),
}

pub trait McpRegistry: Send + Sync {
    fn discover_tools<'a>(
        &'a self,
        servers: &'a [McpServerConfig],
        cancel: Arc<AtomicBool>,
    ) -> BoxFuture<'a, McpDiscoveryReport>;

    fn call_tool<'a>(
        &'a self,
        server: &'a McpServerConfig,
        tool_name: &'a str,
        arguments: serde_json::Value,
        cancel: Arc<AtomicBool>,
    ) -> BoxFuture<'a, Result<String, McpError>>;
}

/// Production `McpRegistry` adapter wrapping `crate::mcp_client` on `tokio::task::spawn_blocking`.
/// Future persistent stdio/HTTP session pooling upgrades directly inside this adapter.
#[derive(Debug, Default, Clone)]
pub struct StdioMcpRegistry;

impl StdioMcpRegistry {
    pub fn new() -> Self {
        Self
    }
}

impl McpRegistry for StdioMcpRegistry {
    fn discover_tools<'a>(
        &'a self,
        servers: &'a [McpServerConfig],
        cancel: Arc<AtomicBool>,
    ) -> BoxFuture<'a, McpDiscoveryReport> {
        let servers_owned = servers.to_vec();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let (tools, warnings) =
                    discover_all_mcp_tools(&servers_owned, MCP_DISCOVERY_TIMEOUT_MS, &cancel);
                McpDiscoveryReport { tools, warnings }
            })
            .await
            .unwrap_or_default()
        })
    }

    fn call_tool<'a>(
        &'a self,
        server: &'a McpServerConfig,
        tool_name: &'a str,
        arguments: serde_json::Value,
        cancel: Arc<AtomicBool>,
    ) -> BoxFuture<'a, Result<String, McpError>> {
        let server_owned = server.clone();
        let tool_owned = tool_name.to_string();
        Box::pin(async move {
            match tokio::task::spawn_blocking(move || {
                call_server_tool_blocking_cancellable(
                    &server_owned,
                    &tool_owned,
                    &arguments,
                    DEFAULT_MCP_TIMEOUT_MS,
                    Some(&cancel),
                )
            })
            .await
            {
                Ok(Ok(reply)) => Ok(reply),
                Ok(Err(err)) => Err(McpError::Failed(format!("{err:#}"))),
                Err(err) => Err(McpError::Failed(format!("MCP worker panicked: {err}"))),
            }
        })
    }
}
