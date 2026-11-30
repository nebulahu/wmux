use crate::layout::SplitTree;
use crate::model::{PaneId, ShellProfile, TabId, WorkspaceId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const SNAPSHOT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum SnapshotError {
    #[error("unsupported snapshot schema version {0} (expected {SNAPSHOT_SCHEMA_VERSION})")]
    UnsupportedVersion(u32),
    #[error("snapshot JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneSnapshot {
    pub id: PaneId,
    pub title: String,
    pub cwd: Option<String>,
    pub shell: ShellProfile,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabSnapshot {
    pub id: TabId,
    pub title: String,
    pub active_pane: PaneId,
    pub layout: SplitTree,
    pub panes: Vec<PaneSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopTabSnapshot {
    pub id: TabId,
    pub title: String,
    pub active_workspace: Option<WorkspaceId>,
    pub workspace_ids: Vec<WorkspaceId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceRecordSnapshot {
    pub id: WorkspaceId,
    pub name: String,
    pub active_tab: TabId,
    pub tabs: Vec<TabSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    pub schema_version: u32,
    #[serde(default)]
    pub active_top_tab: Option<TabId>,
    #[serde(default)]
    pub top_tabs: Vec<TopTabSnapshot>,
    pub active_workspace: Option<WorkspaceId>,
    pub workspaces: Vec<WorkspaceRecordSnapshot>,
}

#[derive(Deserialize)]
struct VersionHeader {
    schema_version: u32,
}

impl WorkspaceSnapshot {
    pub fn to_json_pretty(&self) -> Result<String, SnapshotError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    pub fn from_json(input: &str) -> Result<Self, SnapshotError> {
        let header: VersionHeader = serde_json::from_str(input)?;
        if header.schema_version != SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion(header.schema_version));
        }
        Ok(serde_json::from_str(input)?)
    }
}
