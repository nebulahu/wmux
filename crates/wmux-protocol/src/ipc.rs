use crate::layout::{Direction, SplitAxis, SplitBranch};
use crate::model::{
    AgentStatus, NotificationRecord, PaneId, PaneInfo, ShellProfile, TabId, TabInfo,
    TerminalScreen, TopTabInfo, WorkspaceId, WorkspaceInfo,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;

/// Default maximum IPC frame payload size (16 MiB) to guard against unbounded reads.
pub const DEFAULT_MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;

/// Wire protocol & behavioral version used to detect stale background `wmuxd` instances
/// after an in-place application upgrade.
pub const PROTOCOL_VERSION: u32 = 3;

pub fn default_pipe_name() -> String {
    let raw_user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "default".to_string());
    let sanitized: String = raw_user
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    format!(r"\\.\pipe\wmux-{sanitized}")
}

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("IPC frame size {size} exceeds maximum {max} bytes")]
    FrameTooLarge { size: usize, max: usize },
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientEnvelope {
    pub request_id: u64,
    pub request: ClientRequest,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ClientRequest {
    Hello {
        client_kind: ClientKind,
        subscribe_events: bool,
    },
    Ping,
    GetState,
    ListShellProfiles,
    CreateWorkspace {
        name: Option<String>,
        cwd: Option<String>,
        shell_profile_id: Option<String>,
    },
    RenameWorkspace {
        workspace_id: WorkspaceId,
        name: String,
    },
    FocusWorkspace {
        workspace_id: WorkspaceId,
    },
    CloseWorkspace {
        workspace_id: WorkspaceId,
    },
    CreateTab {
        #[serde(default)]
        workspace_id: Option<WorkspaceId>,
        title: Option<String>,
        cwd: Option<String>,
        shell_profile_id: Option<String>,
    },
    RenameTab {
        tab_id: TabId,
        title: String,
    },
    FocusTab {
        #[serde(default)]
        workspace_id: Option<WorkspaceId>,
        tab_id: TabId,
    },
    CloseTab {
        tab_id: TabId,
    },
    SplitPane {
        pane_id: PaneId,
        axis: SplitAxis,
        cwd: Option<String>,
        shell_profile_id: Option<String>,
    },
    ClosePane {
        pane_id: PaneId,
    },
    FocusPane {
        pane_id: PaneId,
    },
    FocusDirection {
        tab_id: TabId,
        direction: Direction,
    },
    ResizeSplit {
        tab_id: TabId,
        path: Vec<SplitBranch>,
        ratio: f32,
    },
    ToggleZoom {
        tab_id: TabId,
        pane_id: PaneId,
    },
    ResizePane {
        pane_id: PaneId,
        cols: u16,
        rows: u16,
    },
    SendInput {
        pane_id: PaneId,
        data: Vec<u8>,
    },
    ScrollPane {
        pane_id: PaneId,
        delta_lines: i32,
    },
    GetScreen {
        pane_id: PaneId,
    },
    CapturePane {
        pane_id: PaneId,
        lines: Option<usize>,
    },
    SetAgentStatus {
        pane_id: PaneId,
        status: AgentStatus,
        message: Option<String>,
    },
    Notify {
        pane_id: Option<PaneId>,
        title: String,
        body: String,
        status: Option<AgentStatus>,
    },
    SetWindowFocus {
        focused: bool,
    },
    OpenEditor {
        pane_id: Option<PaneId>,
        path: String,
        line: Option<usize>,
    },
    /// Opens `cwd` in a new independent top-level Tab + Workspace, merging into any
    /// already-open GUI window and bringing it to the foreground.
    OpenDirectory {
        cwd: String,
        #[serde(default)]
        shell_profile_id: Option<String>,
    },
    DaemonStatus,
    ShutdownDaemon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Gui,
    Cli,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonStateSnapshot {
    #[serde(default)]
    pub active_top_tab: Option<TabId>,
    #[serde(default)]
    pub top_tabs: Vec<TopTabInfo>,
    pub active_workspace: Option<WorkspaceId>,
    pub workspaces: Vec<WorkspaceInfo>,
    pub panes: Vec<PaneInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatusInfo {
    pub pid: u32,
    pub pipe_name: String,
    pub workspace_count: usize,
    pub running_pane_count: usize,
    pub dormant_pane_count: usize,
    pub connected_clients: usize,
    #[serde(default)]
    pub protocol_version: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ServerResponse {
    Ack,
    Pong,
    State(DaemonStateSnapshot),
    ShellProfiles {
        profiles: Vec<ShellProfile>,
    },
    WorkspaceCreated {
        workspace: WorkspaceInfo,
        pane: PaneInfo,
    },
    TabCreated {
        tab: TabInfo,
        pane: PaneInfo,
    },
    PaneCreated {
        pane: PaneInfo,
    },
    DirectoryOpened {
        tab: TabInfo,
        workspace: WorkspaceInfo,
        pane: PaneInfo,
        gui_already_open: bool,
    },
    Screen(TerminalScreen),
    CapturedText {
        pane_id: PaneId,
        text: String,
    },
    Status(DaemonStatusInfo),
    Error {
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ServerEvent {
    StateChanged(DaemonStateSnapshot),
    ScreenUpdated(TerminalScreen),
    Notification(NotificationRecord),
    ActivatePane {
        workspace_id: WorkspaceId,
        tab_id: TabId,
        pane_id: PaneId,
    },
    OpenEditor {
        pane_id: Option<PaneId>,
        path: String,
        line: Option<usize>,
    },
    PaneCommandFinished {
        pane_id: PaneId,
        exit_code: Option<i32>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ServerMessage {
    Response {
        request_id: u64,
        response: ServerResponse,
    },
    Event(ServerEvent),
}

pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, CodecError> {
    let payload = serde_json::to_vec(value)?;
    if payload.len() > DEFAULT_MAX_FRAME_SIZE {
        return Err(CodecError::FrameTooLarge {
            size: payload.len(),
            max: DEFAULT_MAX_FRAME_SIZE,
        });
    }
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    max_frame_size: usize,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            max_frame_size: DEFAULT_MAX_FRAME_SIZE,
        }
    }

    pub fn with_max_frame_size(max_frame_size: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_frame_size,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn try_decode<T: DeserializeOwned>(&mut self) -> Result<Option<T>, CodecError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if len > self.max_frame_size {
            self.buf.clear();
            return Err(CodecError::FrameTooLarge {
                size: len,
                max: self.max_frame_size,
            });
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let payload = &self.buf[4..4 + len];
        let parsed = serde_json::from_slice(payload)?;
        self.buf.drain(..4 + len);
        Ok(Some(parsed))
    }
}
