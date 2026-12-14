use crate::layout::{Direction, SplitAxis, SplitBranch};
use crate::model::{
    AgentStatus, BlockId, CellFlags, CommandBlock, CommandBlockSummary, CursorSnapshot, DirtyRow,
    NotificationRecord, PaneId, PaneInfo, ProcessTelemetry, Rgb, ShellProfile, TabId, TabInfo,
    TerminalCell, TerminalScreen, TerminalScreenDelta, TerminalSearchMatch, TopTabInfo,
    WorkspaceId, WorkspaceInfo,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;
use uuid::Uuid;

/// Default maximum IPC frame payload size (16 MiB) to guard against unbounded reads.
pub const DEFAULT_MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;

/// Wire protocol & behavioral version used to detect stale background `wmuxd` instances
/// after an in-place application upgrade.
pub const PROTOCOL_VERSION: u32 = 6;

/// Leading payload byte marking a compact binary `ServerEvent::ScreenDelta` frame.
/// JSON frames always start with `{` (0x7B) or ASCII whitespace, never 0x01.
const BINARY_SCREEN_DELTA_MAGIC: u8 = 0x01;
const RUN_ALL_SPACES_FLAG: u8 = 1 << 7;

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
    #[error("invalid binary screen delta frame: {0}")]
    InvalidBinaryFrame(&'static str),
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
    ReorderTopTab {
        tab_id: TabId,
        target_index: usize,
    },
    ReorderWorkspace {
        #[serde(default)]
        top_tab_id: Option<TabId>,
        workspace_id: WorkspaceId,
        target_index: usize,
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
    SetPaneTitle {
        pane_id: PaneId,
        title: String,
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
    SetScrollOffset {
        pane_id: PaneId,
        display_offset: usize,
    },
    SearchPane {
        pane_id: PaneId,
        query: String,
        case_sensitive: bool,
        use_regex: bool,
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
    GetPaneBlocks {
        pane_id: PaneId,
    },
    DeleteBlock {
        pane_id: PaneId,
        block_id: BlockId,
    },
    StopPaneProcess {
        pane_id: PaneId,
        #[serde(default)]
        force: bool,
    },
    RestartPaneBlock {
        pane_id: PaneId,
        #[serde(default)]
        block_id: Option<BlockId>,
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
    SearchResults {
        pane_id: PaneId,
        matches: Vec<TerminalSearchMatch>,
        truncated: bool,
        error: Option<String>,
    },
    PaneBlocks {
        pane_id: PaneId,
        blocks: Vec<CommandBlock>,
        #[serde(default)]
        active_block: Option<CommandBlockSummary>,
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
    ScreenDelta(TerminalScreenDelta),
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
    BlockUpserted {
        pane_id: PaneId,
        block: CommandBlock,
    },
    BlockDeleted {
        pane_id: PaneId,
        block_id: BlockId,
    },
    ProcessTelemetryUpdated {
        pane_id: PaneId,
        block_id: BlockId,
        telemetry: Option<ProcessTelemetry>,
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
    wrap_length_prefixed(&payload)
}

/// Encodes a `ServerMessage`, using compact run-length binary framing for high-frequency
/// `ServerEvent::ScreenDelta` frames and standard JSON for control messages.
pub fn encode_server_message(msg: &ServerMessage) -> Result<Vec<u8>, CodecError> {
    if let ServerMessage::Event(ServerEvent::ScreenDelta(delta)) = msg {
        let payload = encode_binary_screen_delta(delta)?;
        return wrap_length_prefixed(&payload);
    }
    encode_frame(msg)
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_encoded_len<T: Serialize>(value: &T) -> usize {
    let mut counter = ByteCounter(0);
    if serde_json::to_writer(&mut counter, value).is_ok() {
        counter.0
    } else {
        usize::MAX
    }
}

fn trim_block_lines_to_budget(mut block: CommandBlock, max_block_bytes: usize) -> CommandBlock {
    if json_encoded_len(&block) <= max_block_bytes {
        return block;
    }
    let original_lines = std::mem::take(&mut block.lines);
    let original_count = original_lines.len();
    // Reserve small headroom for `truncated_head_lines` digits growing when lines are dropped.
    let empty_len = json_encoded_len(&block).saturating_add(24);
    if empty_len >= max_block_bytes {
        block.summary.truncated_head_lines = block
            .summary
            .truncated_head_lines
            .saturating_add(original_count);
        return block;
    }

    let mut avail = max_block_bytes.saturating_sub(empty_len);
    let mut kept_rev = Vec::new();
    for line in original_lines.into_iter().rev() {
        let line_len = json_encoded_len(&line);
        let cost = if kept_rev.is_empty() {
            line_len
        } else {
            line_len.saturating_add(1)
        };
        if cost <= avail {
            avail = avail.saturating_sub(cost);
            kept_rev.push(line);
        } else if kept_rev.is_empty() {
            // Even the newest single line exceeds `avail`; shrink spans so the block still fits.
            let mut shrunk = line;
            while !shrunk.spans.is_empty() && json_encoded_len(&shrunk) > avail {
                let half = shrunk.spans.len() / 2;
                shrunk.spans.truncate(half);
            }
            if !shrunk.spans.is_empty() && json_encoded_len(&shrunk) <= avail {
                kept_rev.push(shrunk);
            }
            break;
        } else {
            break;
        }
    }

    kept_rev.reverse();
    let dropped = original_count.saturating_sub(kept_rev.len());
    block.summary.truncated_head_lines = block.summary.truncated_head_lines.saturating_add(dropped);
    block.lines = kept_rev;

    while !block.lines.is_empty() && json_encoded_len(&block) > max_block_bytes {
        let drop_n = (block.lines.len() / 4).max(1);
        block.lines.drain(..drop_n);
        block.summary.truncated_head_lines =
            block.summary.truncated_head_lines.saturating_add(drop_n);
    }
    block
}

/// Fits a `ServerResponse::PaneBlocks` payload within `max_frame_bytes` (e.g.
/// [`DEFAULT_MAX_FRAME_SIZE`]) by dropping the oldest blocks first, and if even the newest
/// block alone exceeds the budget, trimming its oldest lines while updating
/// `summary.truncated_head_lines`.
pub fn fit_pane_blocks_response_to_budget(
    pane_id: PaneId,
    blocks: Vec<CommandBlock>,
    mut active_block: Option<CommandBlockSummary>,
    max_frame_bytes: usize,
) -> ServerResponse {
    let probe = ServerMessage::Response {
        request_id: u64::MAX,
        response: ServerResponse::PaneBlocks {
            pane_id,
            blocks,
            active_block,
        },
    };
    if json_encoded_len(&probe) <= max_frame_bytes {
        let ServerMessage::Response { response, .. } = probe else {
            unreachable!();
        };
        return response;
    }

    let ServerMessage::Response {
        response:
            ServerResponse::PaneBlocks {
                blocks,
                active_block: extracted_active,
                ..
            },
        ..
    } = probe
    else {
        unreachable!();
    };
    active_block = extracted_active;

    let mut base_overhead = json_encoded_len(&ServerMessage::Response {
        request_id: u64::MAX,
        response: ServerResponse::PaneBlocks {
            pane_id,
            blocks: Vec::new(),
            active_block: active_block.clone(),
        },
    });
    if base_overhead > max_frame_bytes {
        active_block = None;
        base_overhead = json_encoded_len(&ServerMessage::Response {
            request_id: u64::MAX,
            response: ServerResponse::PaneBlocks {
                pane_id,
                blocks: Vec::new(),
                active_block: None,
            },
        });
    }

    let mut remaining = max_frame_bytes.saturating_sub(base_overhead);
    let mut kept_rev: Vec<CommandBlock> = Vec::new();
    for block in blocks.into_iter().rev() {
        let block_len = json_encoded_len(&block);
        let cost = if kept_rev.is_empty() {
            block_len
        } else {
            block_len.saturating_add(1)
        };
        if cost <= remaining {
            remaining = remaining.saturating_sub(cost);
            kept_rev.push(block);
        } else if kept_rev.is_empty() {
            let trimmed = trim_block_lines_to_budget(block, remaining);
            let trimmed_len = json_encoded_len(&trimmed);
            if trimmed_len <= remaining {
                kept_rev.push(trimmed);
            }
            break;
        } else {
            break;
        }
    }
    kept_rev.reverse();

    let mut msg = ServerMessage::Response {
        request_id: u64::MAX,
        response: ServerResponse::PaneBlocks {
            pane_id,
            blocks: kept_rev,
            active_block,
        },
    };
    while json_encoded_len(&msg) > max_frame_bytes {
        let ServerMessage::Response {
            response: ServerResponse::PaneBlocks { blocks, .. },
            ..
        } = &mut msg
        else {
            break;
        };
        if blocks.len() > 1 {
            blocks.remove(0);
        } else if let Some(only) = blocks.first_mut()
            && !only.lines.is_empty()
        {
            let drop_n = (only.lines.len() / 2).max(1);
            only.lines.drain(..drop_n);
            only.summary.truncated_head_lines =
                only.summary.truncated_head_lines.saturating_add(drop_n);
        } else {
            blocks.clear();
            break;
        }
    }

    let ServerMessage::Response { response, .. } = msg else {
        unreachable!();
    };
    response
}

/// Ensures a `ServerEvent::BlockUpserted` event fits within `max_frame_bytes` by trimming
/// oldest lines of the block if a single block's styled spans would exceed the IPC frame limit.
pub fn fit_block_upserted_event_to_budget(
    pane_id: PaneId,
    block: CommandBlock,
    max_frame_bytes: usize,
) -> ServerEvent {
    let probe = ServerMessage::Event(ServerEvent::BlockUpserted { pane_id, block });
    if json_encoded_len(&probe) <= max_frame_bytes {
        let ServerMessage::Event(ev) = probe else {
            unreachable!();
        };
        return ev;
    }
    let ServerMessage::Event(ServerEvent::BlockUpserted { mut block, .. }) = probe else {
        unreachable!();
    };
    let empty_block = CommandBlock {
        summary: block.summary.clone(),
        lines: Vec::new(),
    };
    let overhead = json_encoded_len(&ServerMessage::Event(ServerEvent::BlockUpserted {
        pane_id,
        block: empty_block,
    }))
    .saturating_sub(json_encoded_len(&CommandBlock {
        summary: block.summary.clone(),
        lines: Vec::new(),
    }));
    let block_budget = max_frame_bytes.saturating_sub(overhead);
    block = trim_block_lines_to_budget(block, block_budget);
    ServerEvent::BlockUpserted { pane_id, block }
}

fn wrap_length_prefixed(payload: &[u8]) -> Result<Vec<u8>, CodecError> {
    if payload.len() > DEFAULT_MAX_FRAME_SIZE {
        return Err(CodecError::FrameTooLarge {
            size: payload.len(),
            max: DEFAULT_MAX_FRAME_SIZE,
        });
    }
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

fn encode_binary_screen_delta(delta: &TerminalScreenDelta) -> Result<Vec<u8>, CodecError> {
    let title_bytes = delta.title.as_bytes();
    if title_bytes.len() > u16::MAX as usize || delta.dirty_rows.len() > u16::MAX as usize {
        return Err(CodecError::InvalidBinaryFrame("header field overflow"));
    }

    let mut out = Vec::with_capacity(64 + delta.dirty_rows.len() * 48);
    out.push(BINARY_SCREEN_DELTA_MAGIC);
    out.extend_from_slice(delta.pane_id.0.as_bytes());
    out.extend_from_slice(&delta.seq.to_le_bytes());

    let mut hdr_flags = 0u8;
    if delta.full {
        hdr_flags |= 1 << 0;
    }
    if delta.cursor.visible {
        hdr_flags |= 1 << 1;
    }
    if delta.bracketed_paste {
        hdr_flags |= 1 << 2;
    }
    if delta.alt_screen {
        hdr_flags |= 1 << 3;
    }
    if delta.active_start_row.is_some() {
        hdr_flags |= 1 << 4;
    }
    out.push(hdr_flags);

    out.extend_from_slice(&delta.cols.to_le_bytes());
    out.extend_from_slice(&delta.rows.to_le_bytes());
    out.extend_from_slice(&delta.cursor.col.to_le_bytes());
    out.extend_from_slice(&delta.cursor.row.to_le_bytes());
    out.extend_from_slice(&(delta.display_offset.min(u32::MAX as usize) as u32).to_le_bytes());
    out.extend_from_slice(&(delta.history_size.min(u32::MAX as usize) as u32).to_le_bytes());
    if let Some(active_row) = delta.active_start_row {
        out.extend_from_slice(&active_row.to_le_bytes());
    }

    out.extend_from_slice(&(title_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(title_bytes);

    out.extend_from_slice(&(delta.dirty_rows.len() as u16).to_le_bytes());
    let mut run_text = String::new();

    for dr in &delta.dirty_rows {
        out.extend_from_slice(&dr.row.to_le_bytes());
        // Count runs of identical (fg, bg, flags).
        let mut runs_pos = out.len();
        out.extend_from_slice(&0u16.to_le_bytes());
        let mut run_count = 0u16;

        let mut idx = 0usize;
        while idx < dr.cells.len() {
            let first = &dr.cells[idx];
            let style_bits = first.flags.to_bits();
            run_text.clear();
            run_text.push(first.ch);
            let all_spaces = first.ch == ' ';
            let mut cell_count = 1u16;
            idx += 1;

            while idx < dr.cells.len() && cell_count < u16::MAX {
                let c = &dr.cells[idx];
                if c.fg != first.fg || c.bg != first.bg || c.flags != first.flags {
                    break;
                }
                if run_text.len() + c.ch.len_utf8() > u16::MAX as usize {
                    break;
                }
                if all_spaces && c.ch != ' ' {
                    break;
                }
                if !all_spaces
                    && c.ch == ' '
                    && idx + 11 < dr.cells.len()
                    && dr.cells[idx..idx + 12].iter().all(|s| {
                        s.ch == ' ' && s.fg == first.fg && s.bg == first.bg && s.flags == first.flags
                    })
                {
                    break;
                }
                run_text.push(c.ch);
                cell_count += 1;
                idx += 1;
            }

            run_count = run_count
                .checked_add(1)
                .ok_or(CodecError::InvalidBinaryFrame("too many cell runs"))?;
            out.extend_from_slice(&[first.fg.r, first.fg.g, first.fg.b]);
            out.extend_from_slice(&[first.bg.r, first.bg.g, first.bg.b]);
            let encoded_flags = if all_spaces {
                style_bits | RUN_ALL_SPACES_FLAG
            } else {
                style_bits
            };
            out.push(encoded_flags);
            out.extend_from_slice(&cell_count.to_le_bytes());
            if !all_spaces {
                let bytes = run_text.as_bytes();
                out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
                out.extend_from_slice(bytes);
            }
        }

        let rc_bytes = run_count.to_le_bytes();
        out[runs_pos] = rc_bytes[0];
        out[runs_pos + 1] = rc_bytes[1];
        let _ = &mut runs_pos;
    }

    Ok(out)
}

fn decode_binary_screen_delta(payload: &[u8]) -> Result<TerminalScreenDelta, CodecError> {
    struct Cursor<'a> {
        buf: &'a [u8],
        pos: usize,
    }
    impl<'a> Cursor<'a> {
        fn take(&mut self, n: usize) -> Result<&'a [u8], CodecError> {
            let end = self
                .pos
                .checked_add(n)
                .ok_or(CodecError::InvalidBinaryFrame("offset overflow"))?;
            if end > self.buf.len() {
                return Err(CodecError::InvalidBinaryFrame("unexpected EOF"));
            }
            let slice = &self.buf[self.pos..end];
            self.pos = end;
            Ok(slice)
        }
        fn u8(&mut self) -> Result<u8, CodecError> {
            Ok(self.take(1)?[0])
        }
        fn u16(&mut self) -> Result<u16, CodecError> {
            let b = self.take(2)?;
            Ok(u16::from_le_bytes([b[0], b[1]]))
        }
        fn u32(&mut self) -> Result<u32, CodecError> {
            let b = self.take(4)?;
            Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        }
        fn u64(&mut self) -> Result<u64, CodecError> {
            let b = self.take(8)?;
            Ok(u64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ]))
        }
    }

    let mut cur = Cursor {
        buf: payload,
        pos: 0,
    };
    if cur.u8()? != BINARY_SCREEN_DELTA_MAGIC {
        return Err(CodecError::InvalidBinaryFrame("bad magic"));
    }
    let uuid_bytes: [u8; 16] = cur
        .take(16)?
        .try_into()
        .map_err(|_| CodecError::InvalidBinaryFrame("bad pane uuid"))?;
    let pane_id = PaneId(Uuid::from_bytes(uuid_bytes));
    let seq = cur.u64()?;
    let hdr_flags = cur.u8()?;
    let full = (hdr_flags & (1 << 0)) != 0;
    let cursor_visible = (hdr_flags & (1 << 1)) != 0;
    let bracketed_paste = (hdr_flags & (1 << 2)) != 0;
    let alt_screen = (hdr_flags & (1 << 3)) != 0;
    let has_active_start_row = (hdr_flags & (1 << 4)) != 0;

    let cols = cur.u16()?;
    let rows = cur.u16()?;
    const MAX_GRID_COLS: u16 = 1024;
    const MAX_GRID_ROWS: u16 = 512;
    const MAX_DECODED_CELLS: usize = 524_288;
    if cols == 0 || rows == 0 || cols > MAX_GRID_COLS || rows > MAX_GRID_ROWS {
        return Err(CodecError::InvalidBinaryFrame("grid dimensions out of bounds"));
    }
    let cursor_col = cur.u16()?;
    let cursor_row = cur.u16()?;
    let display_offset = cur.u32()? as usize;
    let history_size = cur.u32()? as usize;
    let active_start_row = if has_active_start_row {
        Some(cur.u16()?)
    } else {
        None
    };

    let title_len = cur.u16()? as usize;
    let title = std::str::from_utf8(cur.take(title_len)?)
        .map_err(|_| CodecError::InvalidBinaryFrame("invalid utf8 in title"))?
        .to_string();

    let dirty_count = cur.u16()? as usize;
    if dirty_count > rows as usize {
        return Err(CodecError::InvalidBinaryFrame("dirty_count exceeds rows"));
    }
    if dirty_count.saturating_mul(cols as usize) > MAX_DECODED_CELLS {
        return Err(CodecError::InvalidBinaryFrame("decoded cell budget exceeded"));
    }
    let mut dirty_rows = Vec::with_capacity(dirty_count);

    for _ in 0..dirty_count {
        let row_idx = cur.u16()?;
        if row_idx >= rows {
            return Err(CodecError::InvalidBinaryFrame("dirty row index out of bounds"));
        }
        let run_count = cur.u16()? as usize;
        if run_count > cols as usize {
            return Err(CodecError::InvalidBinaryFrame("run_count exceeds cols"));
        }
        let mut cells = Vec::with_capacity(cols as usize);

        for _ in 0..run_count {
            let fg_b = cur.take(3)?;
            let bg_b = cur.take(3)?;
            let fg = Rgb::new(fg_b[0], fg_b[1], fg_b[2]);
            let bg = Rgb::new(bg_b[0], bg_b[1], bg_b[2]);
            let raw_flags = cur.u8()?;
            let all_spaces = (raw_flags & RUN_ALL_SPACES_FLAG) != 0;
            let flags = CellFlags::from_bits(raw_flags & !RUN_ALL_SPACES_FLAG);
            let cell_count = cur.u16()? as usize;

            if cells.len().saturating_add(cell_count) > cols as usize {
                return Err(CodecError::InvalidBinaryFrame("row cell count overflow"));
            }

            if all_spaces {
                for _ in 0..cell_count {
                    cells.push(TerminalCell {
                        ch: ' ',
                        fg,
                        bg,
                        flags,
                    });
                }
            } else {
                let text_len = cur.u16()? as usize;
                let text = std::str::from_utf8(cur.take(text_len)?)
                    .map_err(|_| CodecError::InvalidBinaryFrame("invalid utf8 in row run"))?;
                if text.chars().count() != cell_count {
                    return Err(CodecError::InvalidBinaryFrame("run char count mismatch"));
                }
                for ch in text.chars() {
                    cells.push(TerminalCell { ch, fg, bg, flags });
                }
            }
        }

        if cells.len() != cols as usize {
            return Err(CodecError::InvalidBinaryFrame("row width mismatch"));
        }
        dirty_rows.push(DirtyRow {
            row: row_idx,
            cells,
        });
    }

    if cur.pos != payload.len() {
        return Err(CodecError::InvalidBinaryFrame("trailing bytes in frame"));
    }

    Ok(TerminalScreenDelta {
        pane_id,
        seq,
        full,
        cols,
        rows,
        display_offset,
        history_size,
        cursor: CursorSnapshot {
            col: cursor_col,
            row: cursor_row,
            visible: cursor_visible,
        },
        title,
        bracketed_paste,
        alt_screen,
        active_start_row,
        dirty_rows,
    })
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

    fn take_frame_payload(&mut self) -> Result<Option<Vec<u8>>, CodecError> {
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
        let payload = self.buf[4..4 + len].to_vec();
        self.buf.drain(..4 + len);
        Ok(Some(payload))
    }

    pub fn try_decode<T: DeserializeOwned>(&mut self) -> Result<Option<T>, CodecError> {
        let Some(payload) = self.take_frame_payload()? else {
            return Ok(None);
        };
        let parsed = serde_json::from_slice(&payload)?;
        Ok(Some(parsed))
    }

    pub fn try_decode_server_message(&mut self) -> Result<Option<ServerMessage>, CodecError> {
        let Some(payload) = self.take_frame_payload()? else {
            return Ok(None);
        };
        let result = if payload.first() == Some(&BINARY_SCREEN_DELTA_MAGIC) {
            decode_binary_screen_delta(&payload)
                .map(|delta| ServerMessage::Event(ServerEvent::ScreenDelta(delta)))
        } else {
            serde_json::from_slice(&payload).map_err(CodecError::Json)
        };
        result.map(Some)
    }
}
