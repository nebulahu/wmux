use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

macro_rules! define_id {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub Uuid);

        impl $name {
            pub fn new() -> Self {
                Self(Uuid::new_v4())
            }

            pub fn parse(s: &str) -> Result<Self, uuid::Error> {
                Ok(Self(Uuid::parse_str(s)?))
            }

            pub fn short(&self) -> String {
                self.0.to_string().chars().take(8).collect()
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

define_id!(WorkspaceId);
define_id!(TabId);
define_id!(PaneId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BlockId(pub u64);

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BlockState {
    Running,
    Completed { exit_code: Option<i32> },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessTelemetry {
    pub pid: u32,
    pub name: String,
    pub memory_bytes: u64,
    #[serde(default)]
    pub listening_ports: Vec<u16>,
    #[serde(default)]
    pub child_count: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockSpan {
    pub text: String,
    pub fg: Rgb,
    pub bg: Rgb,
    pub flags: CellFlags,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BlockLine {
    pub spans: Vec<BlockSpan>,
}

impl BlockLine {
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for span in &self.spans {
            out.push_str(&span.text);
        }
        out
    }

    /// Converts a grid row of `TerminalCell`s into compact run-length styled spans,
    /// stripping wide-char spacers and trailing default-background spaces.
    pub fn from_cells(cells: &[TerminalCell], default_bg: Rgb) -> Self {
        let mut last_meaningful = 0usize;
        for (idx, cell) in cells.iter().enumerate() {
            if cell.flags.wide_spacer {
                continue;
            }
            let has_visible_bg = cell.bg != default_bg || cell.flags.inverse;
            if cell.ch != ' ' || has_visible_bg || cell.flags.underline {
                last_meaningful = idx + 1;
            }
        }
        let mut spans: Vec<BlockSpan> = Vec::new();
        for cell in &cells[..last_meaningful] {
            if cell.flags.wide_spacer {
                continue;
            }
            if let Some(last) = spans.last_mut()
                && last.fg == cell.fg
                && last.bg == cell.bg
                && last.flags == cell.flags
            {
                last.text.push(cell.ch);
            } else {
                spans.push(BlockSpan {
                    text: cell.ch.to_string(),
                    fg: cell.fg,
                    bg: cell.bg,
                    flags: cell.flags,
                });
            }
        }
        Self { spans }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandBlockSummary {
    pub id: BlockId,
    pub pane_id: PaneId,
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub git_branch: Option<String>,
    pub state: BlockState,
    pub started_at_ms: u64,
    #[serde(default)]
    pub finished_at_ms: Option<u64>,
    #[serde(default)]
    pub total_lines: usize,
    #[serde(default)]
    pub truncated_head_lines: usize,
    #[serde(default)]
    pub alt_screen_used: bool,
    #[serde(default)]
    pub process: Option<ProcessTelemetry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandBlock {
    pub summary: CommandBlockSummary,
    #[serde(default)]
    pub lines: Vec<BlockLine>,
}

impl CommandBlock {
    pub fn plain_output(&self) -> String {
        let mut out = String::new();
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(&line.plain_text());
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneViewMode {
    #[default]
    Blocks,
    Classic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    #[default]
    Idle,
    Running,
    WaitingInput,
    Completed,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellProfile {
    pub id: String,
    pub name: String,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
}

impl ShellProfile {
    pub fn default_windows() -> Self {
        Self {
            id: "powershell".to_string(),
            name: "PowerShell".to_string(),
            program: "powershell.exe".to_string(),
            args: vec!["-NoLogo".to_string()],
            env: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct GitInfo {
    pub branch: String,
    pub dirty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneLifecycle {
    /// Restored from cross-reboot snapshot; ConPTY process not spawned until focused/written.
    Dormant,
    Running,
    Exited { code: Option<i32> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneInfo {
    pub id: PaneId,
    pub tab_id: TabId,
    pub workspace_id: WorkspaceId,
    pub title: String,
    pub cwd: Option<String>,
    pub shell: ShellProfile,
    pub lifecycle: PaneLifecycle,
    pub agent_status: AgentStatus,
    pub status_message: Option<String>,
    pub unread: bool,
    pub cols: u16,
    pub rows: u16,
    #[serde(default)]
    pub active_block: Option<CommandBlockSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopTabInfo {
    pub id: TabId,
    pub title: String,
    pub active_workspace: Option<WorkspaceId>,
    pub workspace_ids: Vec<WorkspaceId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabInfo {
    pub id: TabId,
    pub workspace_id: WorkspaceId,
    pub title: String,
    pub active_pane: PaneId,
    pub layout: crate::layout::SplitTree,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub id: WorkspaceId,
    pub name: String,
    pub active_tab: TabId,
    pub tabs: Vec<TabInfo>,
    pub cwd: Option<String>,
    pub git: Option<GitInfo>,
    pub agent_status: AgentStatus,
    pub status_message: Option<String>,
    pub unread_count: usize,
    pub dormant: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationRecord {
    pub workspace_id: WorkspaceId,
    pub tab_id: TabId,
    pub pane_id: PaneId,
    pub title: String,
    pub body: String,
    pub status: Option<AgentStatus>,
}

/// Compact RGB color for serialized terminal grid cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CellFlags {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
    pub dim: bool,
    pub wide: bool,
    pub wide_spacer: bool,
}

impl CellFlags {
    pub fn to_bits(self) -> u8 {
        let mut bits = 0u8;
        if self.bold {
            bits |= 1 << 0;
        }
        if self.italic {
            bits |= 1 << 1;
        }
        if self.underline {
            bits |= 1 << 2;
        }
        if self.inverse {
            bits |= 1 << 3;
        }
        if self.dim {
            bits |= 1 << 4;
        }
        if self.wide {
            bits |= 1 << 5;
        }
        if self.wide_spacer {
            bits |= 1 << 6;
        }
        bits
    }

    pub fn from_bits(bits: u8) -> Self {
        Self {
            bold: (bits & (1 << 0)) != 0,
            italic: (bits & (1 << 1)) != 0,
            underline: (bits & (1 << 2)) != 0,
            inverse: (bits & (1 << 3)) != 0,
            dim: (bits & (1 << 4)) != 0,
            wide: (bits & (1 << 5)) != 0,
            wide_spacer: (bits & (1 << 6)) != 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalCell {
    pub ch: char,
    pub fg: Rgb,
    pub bg: Rgb,
    pub flags: CellFlags,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorSnapshot {
    pub col: u16,
    pub row: u16,
    pub visible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSearchMatch {
    /// Grid line index (`-history_size .. screen_lines - 1`; `0` is top of live viewport when `display_offset == 0`).
    pub grid_line: i32,
    pub start_col: u16,
    pub end_col: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyRow {
    pub row: u16,
    pub cells: Vec<TerminalCell>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalScreenDelta {
    pub pane_id: PaneId,
    pub seq: u64,
    pub full: bool,
    pub cols: u16,
    pub rows: u16,
    pub display_offset: usize,
    pub history_size: usize,
    pub cursor: CursorSnapshot,
    pub title: String,
    pub bracketed_paste: bool,
    #[serde(default)]
    pub alt_screen: bool,
    #[serde(default)]
    pub active_start_row: Option<u16>,
    pub dirty_rows: Vec<DirtyRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalScreen {
    pub pane_id: PaneId,
    #[serde(default)]
    pub seq: u64,
    pub cols: u16,
    pub rows: u16,
    pub display_offset: usize,
    pub history_size: usize,
    pub cursor: CursorSnapshot,
    pub rows_data: Vec<Vec<TerminalCell>>,
    pub title: String,
    pub bracketed_paste: bool,
    #[serde(default)]
    pub alt_screen: bool,
    #[serde(default)]
    pub active_start_row: Option<u16>,
}

impl TerminalScreen {
    pub fn from_full_delta(delta: &TerminalScreenDelta) -> Option<Self> {
        if !delta.full || delta.dirty_rows.len() != delta.rows as usize {
            return None;
        }
        let mut rows_data = vec![Vec::new(); delta.rows as usize];
        for dr in &delta.dirty_rows {
            let r = dr.row as usize;
            if r >= rows_data.len() || dr.cells.len() != delta.cols as usize {
                return None;
            }
            rows_data[r] = dr.cells.clone();
        }
        if rows_data.iter().any(|r| r.len() != delta.cols as usize) {
            return None;
        }
        Some(Self {
            pane_id: delta.pane_id,
            seq: delta.seq,
            cols: delta.cols,
            rows: delta.rows,
            display_offset: delta.display_offset,
            history_size: delta.history_size,
            cursor: delta.cursor,
            rows_data,
            title: delta.title.clone(),
            bracketed_paste: delta.bracketed_paste,
            alt_screen: delta.alt_screen,
            active_start_row: delta.active_start_row,
        })
    }

    /// Applies an incremental or full `TerminalScreenDelta` in place.
    /// Returns `false` if sequence numbers or dimensions are out of sync so the caller can
    /// request a full baseline `GetScreen` snapshot.
    pub fn apply_delta(&mut self, delta: &TerminalScreenDelta) -> bool {
        if self.pane_id != delta.pane_id {
            return false;
        }
        if delta.full {
            if let Some(rebuilt) = Self::from_full_delta(delta) {
                *self = rebuilt;
                return true;
            }
            return false;
        }
        if self.cols != delta.cols
            || self.rows != delta.rows
            || self.rows_data.len() != delta.rows as usize
        {
            return false;
        }
        if self.seq != 0 && delta.seq == self.seq {
            // Already synced to this exact sequence (e.g. concurrent GetScreen/ScrollPane response).
            return true;
        }
        if self.seq != 0 && delta.seq != self.seq.wrapping_add(1) {
            return false;
        }
        for dr in &delta.dirty_rows {
            if (dr.row as usize) >= self.rows_data.len() || dr.cells.len() != delta.cols as usize {
                return false;
            }
        }
        for dr in &delta.dirty_rows {
            self.rows_data[dr.row as usize] = dr.cells.clone();
        }
        self.seq = delta.seq;
        self.display_offset = delta.display_offset;
        self.history_size = delta.history_size;
        self.cursor = delta.cursor;
        self.title = delta.title.clone();
        self.bracketed_paste = delta.bracketed_paste;
        self.alt_screen = delta.alt_screen;
        self.active_start_row = delta.active_start_row;
        true
    }
}
